# ADR-0007: Tool Subsystem v2 Architecture — Contract Cleanup, Pre-WAL Validation, and Schema Governance

- **Status**: Accepted
- **Date**: 2026-12-03

## Context

`hameo-agent-runtime` established its Effect-First ledger, monotonic guard pipeline, Core/Host dependency isolation, and local workspace tools across [ADR-0001](./0001-core-host-separation-and-foundations.md), [ADR-0002](./0002-turn-state-machine-and-async-agent-loop.md), and [ADR-0003](./0003-real-llm-providers-and-local-tools.md). While those foundations uphold all P0 correctness and safety invariants, the v0.1 tool subsystem accumulated early MVP scaffolding and several structural gaps:

1. **Unused and Redundant Early Abstractions**:
   - `hameo-tools::capabilities` exposed synchronous `FileSystem` and `ProcessRunner` / `ProcessOutput` traits that built-in host tools bypassed in favor of `LocalFileSystem` and `AsyncProcessExecutor`.
   - `hameo-tools::pipeline` maintained both borrowed `PipelineEvaluator<'a>` and owned `ToolPipeline` types performing identical admission evaluation.
   - `hameo-host-local::policy` defined `WorkspaceWriteGuard`, whose path-escape checks were already superseded by `SandboxMonotonicGuard` and `LocalFileSystem`.
2. **Validation Timing vs. WAL Ledger Purity**:
   - In v0.1, typed argument deserialization and semantic bounds checks (for example, `timeout_ms == 0` or blank fields) occurred inside `ToolHandler::execute()`, *after* `EffectPrepared`, interactive approval, and `EffectTransitioned(Dispatched)` had already been recorded to the session log. Invalid arguments therefore polluted the durable effect ledger and could trigger unnecessary approval prompts.
3. **Missing Invocation Context & Async Pre-Execution Policy**:
   - `PreExecuteHook`, `MonotonicGuard`, `PostExecuteHook`, and `ToolHandler::execute` did not receive a structured `ToolCallContext` (`session_id`, `turn_id`, `step_id`, `call_id`, `idempotency_key`), and `PreExecuteHook::before_execute` was synchronous, limiting policy lookups or asynchronous classifiers.
4. **Un-governed Tool Parameter Schemas**:
   - Tool parameter schemas passed directly to `ModelProvider` without normalization, compaction for oversized schemas, or `strict` constrained-decoding wiring — even though [ADR-0006](./0006-structured-output-dynamic-effort-and-thread-continuation.md) already introduced `normalize_strict_json_schema` in `hameo-llm`.
5. **Planned Incremental Evolution (Phases 2–5)**:
   - Beyond Phase 1's contract cleanup and schema governance, the v2 roadmap tracks four subsequent self-contained milestones:
     - **Phase 2**: Multimodal `ToolOutput` decoupling model-visible parts from audit summaries, paired with secret-redacted spill-to-disk producing addressable `EvidenceRef` artifacts.
     - **Phase 3**: Independent wave-based concurrent tool execution (pure-`std` bounded concurrency restricted strictly to `EffectClass::ReadOnly` calls with deterministic WAL ordering) and a `FinishReason::Length` truncation gate.
     - **Phase 4**: Native OS-level process sandboxing backends for macOS and Linux behind a unified host process executor seam.
     - **Phase 5**: Namespace-aware `ToolCatalog`, deferred `tool_search` discovery, and prompt-cache-stable `StepToolPlan` event projection.

## Decisions

### 1. Direct Removal of Early v0.1 Scaffolding (Phase 1)

Because the repository is at `0.1.0`, unused or duplicated scaffolding is removed cleanly without deprecated compatibility shims:

- Remove `FileSystem`, `ProcessOutput`, and `ProcessRunner` from `hameo-tools::capabilities` (leaving `CapabilityError`, `ProcessSpec`, `SandboxMode`, `SandboxPolicy`, `ApprovalRequest`, `ApprovalDecision`, and `ApprovalProvider`). `LocalFileSystem::exists` becomes an inherent method on `LocalFileSystem`, and `LocalProcessRunner` focuses exclusively on `AsyncProcessExecutor`.
- Remove `PipelineEvaluator<'a>` from `hameo-tools::pipeline`, consolidating admission evaluation directly onto `ToolPipeline`.
- Remove `WorkspaceWriteGuard` from `hameo-host-local::policy`, relying on `SandboxMonotonicGuard` and `LocalFileSystem` confinement.

### 2. Invocation Context, Concurrency Eligibility, Async Hooks, and Pre-WAL Validation

1. **`ToolCallContext` and `ConcurrencyMode` (`hameo-tools`)**:
   - Introduce `ToolCallContext` carrying immutable `session_id`, `turn_id`, `step_id`, `call_id`, and `idempotency_key` across `PreExecuteHook`, `MonotonicGuard`, `PostExecuteHook`, and `ToolHandler::execute`.
   - Upgrade `PreExecuteHook::before_execute` to return `BoxFuture<'a, Result<PreExecuteDecision, ToolError>>`, preserving the fixed, non-bypassable admission sequence: `pre-execute -> approval (fail-closed) -> monotonic guards`.
   - Introduce `ConcurrencyMode` (`Concurrent`, `Exclusive`) and `ToolHandler::concurrency_mode(&self, request)` alongside a monotonic clamp helper `effective_concurrency_mode(handler, request)`: mutating tools (`!spec.effect.is_concurrency_safe()`) are always clamped to `Exclusive`, while `ReadOnly` tools default to `Concurrent` and may opt into `Exclusive` per request.
2. **Pre-WAL `ToolHandler::validate_arguments` (`hameo-tools`, `hameo-core`, `hameo-host-local`)**:
   - Add `ToolHandler::validate_arguments(&self, arguments: &Value) -> Result<(), ToolError>` (defaulting to `Ok(())`).
   - In `AgentRuntime`'s tool batch loop, invoke `handler.validate_arguments(&arguments)` immediately after JSON parsing and strictly **before** `EffectRecord::prepare`, `EffectPrepared`, `ToolPipeline::evaluate_admission`, and `EffectTransitioned(Dispatched)`.
   - All built-in local workspace tools (`read_file`, `list_dir`, `search_files`, `write_file`, `edit_file`, `run_command`) validate typed arguments and semantic bounds in `validate_arguments()` and tolerate explicit `null` values for optional defaulted fields so strict-mode schemas work ergonomically.

### 3. Tool Schema Governance & Provider `strict` Lowering

1. **Core Schema Types (`hameo-llm`, `hameo-tools`)**:
   - Add `strict: Option<bool>` to `hameo_llm::ToolSchema` and `hameo_tools::ToolSpec` (`#[serde(default, skip_serializing_if = "Option::is_none")]`).
   - Add `hameo-llm` as a dependency of `hameo-tools` (preserving the strict Core/Host acyclic DAG).
   - Introduce `crates/core/tools/src/schema.rs` with `DEFAULT_MAX_TOOL_SCHEMA_BYTES` (`5_000`), `ToolSchemaPolicy { sanitize, max_schema_bytes, prefer_strict }`, and `prepare_tool_schema(spec, policy) -> Result<ToolSchema, ToolError>`:
     1. **Sanitize** (when enabled): coerce JSON Schema booleans to `{"type": "string"}`, fold `const` into single-element `enum`, infer missing primitive `type` hints, recurse cleanly across nested properties/items/compositions/definition tables, and prune unreachable local `$defs`/`definitions`.
     2. **Progressive Compaction** (when `max_schema_bytes` is set and UTF-8 compact JSON exceeds budget): iteratively apply deterministic passes until within budget: strip `description` fields, inline-drop local definition tables (`$defs`/`definitions`) replacing local `$ref`s with `{}`, collapse deep objects at depth `>= 3` to `{}`, and prune composition keywords (`anyOf`/`oneOf`/`allOf`).
     3. **Strict Normalization**: when `spec.strict == Some(true)`, apply `hameo_llm::normalize_strict_json_schema` and fail fast on incompatibility (`ToolError::InvalidArguments`); when `spec.strict == Some(false)`, preserve `Some(false)`; when `spec.strict.is_none()` and `policy.prefer_strict` is `true`, apply best-effort normalization and fall back to `strict: None` if the schema uses constructs unsupported by strict constrained decoding.
2. **Engine Wiring & Replay (`hameo-core`)**:
   - `AgentRuntimeBuilder` carries `ToolSchemaPolicy` (defaulting to sanitize + 5 KB compaction budget, `prefer_strict: false`) and freezes prepared `ToolSchema` definitions inside `StepSnapshot::capture` before model dispatch.
3. **Host Wire Lowering (`hameo-llm-providers`)**:
   - `OpenAiResponsesProvider` emits top-level `"strict"` on function tools when present.
   - `OpenAiChatCompletionsProvider` gates `"strict"` via `OpenAiChatCompatSpec::supports_strict_tools` (`true` for `OpenAi` and `OpenAiCompatible`, `false` for `DeepSeek`).
   - `AnthropicMessagesProvider` gates `"strict"` via `AnthropicCompatSpec::supports_strict_tools` (conservative default `false`, opt-in `Some(true)`).
   - Under `UnsupportedOptionPolicy::Strict`, endpoints with `supports_strict_tools == false` reject requests containing any tool with `strict == Some(true)`; under `Ignore`, they omit the wire `"strict"` field cleanly.

### 4. Planned Follow-On Phases (2–5)

- **Phase 2 — Multimodal `ToolOutput` & Spill-to-Disk**: Separate model-facing content parts (text, inline media, `EvidenceRef`) from audit summaries, and replace destructive truncation with secret-redacted spill-to-disk artifacts.
- **Phase 3 — Wave Concurrency & Truncation Guard**: Extract `ToolBatchExecutor` from `loop_driver.rs`, guard against `FinishReason::Length` truncated tool calls, and execute consecutive `Concurrent` (`ReadOnly`) calls in bounded pure-`std` waves while persisting WAL and `ToolSettled` events in deterministic call order.
- **Phase 4 — Native OS Sandbox Executors**: Unify process execution behind a host sandbox specification supporting macOS and Linux OS confinement with fail-closed enforcement policies.
- **Phase 5 — `ToolCatalog` & Deferred Discovery**: Introduce namespaced tool identities, exposure tiers, built-in `tool_search`, and event-sourced `ToolsActivated` projections that preserve prompt-cache stability and deterministic offline replay.

## Consequences

- **Positive**: Removes dead v0.1 traits and duplicate pipeline evaluators; keeps invalid tool arguments out of the Effect-First WAL ledger and approval UI; protects model context against oversized external schemas while enabling strict constrained decoding safely across heterogeneous providers.
- **Positive**: Preserves `crates/core/*` zero-IO isolation, `unsafe_code = "deny"`, and full backward compatibility with existing `session.v1.jsonl` logs and default provider behavior.
- **Negative / Trade-off**: Signature updates to `ToolHandler`, `PreExecuteHook`, `MonotonicGuard`, `PostExecuteHook`, `ToolSpec`, and `ToolSchema` are breaking changes for internal workspace callers at `0.1.0`, updated atomically in this milestone.
