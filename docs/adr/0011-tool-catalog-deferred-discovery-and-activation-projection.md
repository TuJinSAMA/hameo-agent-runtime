# ADR-0011: Namespace-Aware `ToolCatalog`, Deferred `tool_search`, and Event-Sourced Activation Projection

- **Status**: Accepted
- **Date**: 2026-12-04

## Context

In Phases 1–4 ([ADR-0007](./0007-tool-subsystem-v2-architecture.md)–[ADR-0010](./0010-macos-and-linux-os-process-sandbox.md)), `AgentRuntime` resolved every step's model tool declarations from a flat `ToolRegistry` whose `specs()` serialized all registered tools into every `ModelRequest`. As runtimes integrate multiple tool providers (local workspace tools, MCP integrations, domain-specific skills, and external connectors), sending dozens or hundreds of tool schemas upfront wastes context tokens and degrades constrained selection accuracy.

Simply toggling a flat tool list ad hoc would break two core runtime guarantees:
1. **Prompt-Cache Prefix Stability**: Provider prompt caches depend on leading system messages and tool definitions remaining byte-for-byte stable across steps. Re-sorting active tool definitions alphabetically whenever a new tool is discovered invalidates previously cached prefixes.
2. **Deterministic Offline Replay**: `DeterministicReplayChecker` reconstructs `ModelRequest` inputs purely from the append-only session log without invoking live tools or host state. Dynamic tool exposure must therefore be derived solely from durable session events.

## Decisions

### 1. Namespace Metadata Separated from Wire Tool Names (`hameo-tools`)

- `ToolCatalog` stores optional `namespace: Option<String>`, `exposure: ToolExposure` (`AlwaysLoaded` | `Deferred`), and `tags: Vec<String>` alongside each registered `ToolHandler`.
- Provider-safe wire names (`ToolSpec.name`) remain untouched so existing `^[a-zA-Z0-9_-]{1,64}` constraints hold across OpenAI and Anthropic endpoints without rewriting call identifiers on the wire.
- Existing `ToolRegistry` callers continue working seamlessly via `From<ToolRegistry> for ToolCatalog` (converting every tool to `AlwaysLoaded`) and `AgentRuntimeBuilder::with_tools(ToolRegistry)`.

### 2. Tiered Exposure & Automatic Built-in `tool_search` (`TOOL_SEARCH_NAME`)

- Tools default to `ToolExposure::AlwaysLoaded`. Tools registered with `ToolExposure::Deferred` are excluded from the initial prompt payload and cannot be invoked until activated.
- When and only when a `ToolCatalog` contains at least one `Deferred` tool, `ToolCatalog` automatically synthesizes built-in `tool_search` (`EffectClass::ReadOnly`, strict-schema compatible, capped query limit `MAX_TOOL_SEARCH_LIMIT = 20`, default `DEFAULT_TOOL_SEARCH_LIMIT = 5`).
- When zero `Deferred` tools are registered, `ToolCatalog::plan_for_step` emits the exact sorted `AlwaysLoaded` list and omits `tool_search`, leaving flat-registry behavior 100% unchanged.
- Names starting/ending with whitespace or colliding with reserved `tool_search` are rejected deterministically at registration time; `ToolCatalog::register_registry` validates inputs atomically before mutating state.

### 3. Prompt-Cache-Stable `StepToolPlan` Ordering

`ToolCatalog::plan_for_step(&activated_in_order)` builds a deterministic, prefix-preserving `StepToolPlan` ordered as follows:
1. All `AlwaysLoaded` tools sorted deterministically by `name`.
2. Built-in `tool_search` (if the catalog has any `Deferred` tool), whose static description enumerates sorted `deferred_namespaces` so the schema prefix remains immutable across every step in the turn.
3. Registered `Deferred` tools present in `activated_in_order`, strictly in **first-activation append-only order** (never re-sorting previously activated tools when additional tools are discovered later).

### 4. Pre-WAL Enforcement Against Unactivated Deferred Tools (`hameo-core`)

- Calling a registered `Deferred` tool that is not active in the current `StepToolPlan` is rejected strictly pre-WAL inside `ToolBatchExecutor`:
  - Marked ineligible for concurrent read-only waves (`is_concurrent_eligible` returns `false`).
  - Persists `SessionEventPayload::AuditNote` (`category: "tool_not_activated"`) and settles `ToolSettled { is_error: true }` with actionable guidance directing the model to invoke `tool_search`.
  - Records **zero** `EffectPrepared` or `EffectTransitioned` entries in the side-effect WAL ledger.

### 5. Event-Sourced Activation Ledger & Offline Replay (`hameo-session`, `hameo-tools`, `hameo-eval`)

- Add `SessionEventPayload::ToolsActivated { turn_id, step_id, tool_names, query }` (`VisibilityScope::AuditOnly`, `#[serde(default, skip_serializing_if = "Option::is_none")]` on `query`), preserving 100% backward compatibility with `session.v1.jsonl` logs.
- Introduce `ActivatedToolsProjection` implementing `SessionProjection<Output = Vec<String>>`, folding `ToolsActivated` events in sequence order while deduplicating via a `BTreeSet<String>` and preserving first-activation order.
- Extend `DeterministicReplayChecker` with `verify_requests_with_catalog(events, assembler, curator, catalog)` so offline verification checks both assembled messages AND exact per-step `ModelRequestDispatched.tool_names` ordering against `catalog.plan_for_step(&projected_activated).tool_names()`.

### 6. Secret-Redaction Ordering on `tool_search` Discovery

Built-in `tool_search` executes through the full `ToolPipeline` (including `SecretRedactionPostHook` and post-execution hooks). Activation metadata (`activated_tool_names`, `query`) is extracted from `final_output` *after* `run_post_hooks(...)` completes, and only genuine `Deferred` tool names not already active in the session are persisted into `SessionEventPayload::ToolsActivated` (`VisibilityScope::AuditOnly`). Already-active tools produce no duplicate activation events, preserving idempotency and prompt-cache prefix stability.

## Consequences

- **Positive**: Large multi-namespace toolsets remain concise at turn startup, `tool_search` requires zero live provider logic to replay deterministically from session logs, and append-only `StepToolPlan` ordering preserves LLM prompt-cache hits across multi-step tool discovery.
- **Positive**: Unactivated deferred tools cannot bypass admission or pollute the Effect-First ledger, while existing `ToolRegistry` / `AgentRuntimeBuilder::with_tools` integrations require zero source changes.
- **Negative / Trade-off**: Model requests that need deferred tools incur one discovery round-trip (`tool_search`) before invoking those tools; operators should keep core high-frequency tools `AlwaysLoaded`.
