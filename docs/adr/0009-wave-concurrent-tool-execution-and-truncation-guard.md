# ADR-0009: Wave Concurrent Tool Execution (`ToolBatchExecutor`) and `FinishReason::Length` Truncation Guard

- **Status**: Accepted
- **Date**: 2026-12-03

## Context

Phase 1 and Phase 2 refactored tool contracts (`ConcurrencyMode`, `ToolCallContext`, pre-WAL argument validation) and decoupled multimodal outputs (`ToolExecutionOutput` and spill-to-disk `EvidenceRef`). Two structural gaps remained in the core execution engine:

1. **Monolithic Sequential Tool Dispatch in `loop_driver.rs`**:
   - All tool calls in an assistant step executed strictly one-by-one inside a ~550-line helper inside `loop_driver.rs`, preventing independent `EffectClass::ReadOnly` calls (such as reading multiple workspace files) from overlapping while awaiting asynchronous capabilities.
2. **Un-guarded Execution and Completion on Output Token Truncation (`FinishReason::Length`)**:
   - When a model hit `max_output_tokens` mid-stream (`FinishReason::Length`):
     - If partial/truncated tool calls were present in the assistant message, the engine dispatched them blindly into `EffectPrepared`, interactive approval, and side-effect execution.
     - If no tool calls were present, `VerificationGate::with_default_invariants()` could pass and mark a truncated incomplete answer `VerifiedComplete`.

## Decisions

### 1. Explicit Concurrency Bound (`RuntimeConfigSpec::max_concurrent_read_only_tools`)

- Add `DEFAULT_MAX_CONCURRENT_READ_ONLY_TOOLS: usize = 8` and explicit `max_concurrent_read_only_tools: Option<usize>` / `usize` configuration fields to `RuntimeConfigRequest` / `RuntimeConfigSpec` (`hameo-core`).
- `Some(0)` is rejected at `RuntimeConfigRequest::resolve()` (`EngineError::InvalidConfig`). Setting `Some(1)` deterministically enforces strictly sequential execution.

### 2. Extracted `ToolBatchExecutor` & Pure-`std` Three-Stage Wave Execution (`crates/core/engine/src/tool_batch.rs`)

- Extract all tool batch settlement and dispatch logic from `loop_driver.rs` into a dedicated `ToolBatchExecutor`.
- Partition each batch lazily into waves strictly bounded by `max_concurrent_read_only_tools` and `effective_concurrency_mode(handler, request)`:
  - Only contiguous calls that resolve to a valid handler, pass pre-WAL `validate_arguments`, and return `ConcurrencyMode::Concurrent` (which already monotonically clamps any non-`ReadOnly` effect to `Exclusive`) join a concurrent wave.
  - Any `Exclusive` tool (all mutating tools or opt-in exclusive `ReadOnly` tools), unknown tool, invalid JSON/argument call, or post-cancellation skip acts as a wave barrier and runs sequentially at its exact position.
- Every concurrent wave executes in three strict stages:
  1. **Stage 1 (Sequential, deterministic assistant call order)**: `TurnMachine::register_tool_call`, `ToolCalled` log entry, pre-WAL `validate_arguments`, `EffectRecord::prepare` + `EffectPrepared` WAL append, sequential admission (`pre-execute -> approval -> monotonic guards`), and `EffectTransitioned(Dispatched)` WAL append.
  2. **Stage 2 (Concurrent, pure-`std` `JoinAllBoxed`)**: Poll up to `max_concurrent_read_only_tools` dispatched `ReadOnly` futures concurrently using a self-contained, zero-`unsafe`, pure-`std` `JoinAllBoxed<'a, T>` combinator (keeping `crates/core/*` completely free of `tokio`), collecting `Result<ToolExecutionOutput, ToolError>` in exact input call order.
  3. **Stage 3 (Sequential, deterministic assistant call order)**: Run async `PostExecuteHook`s, persist `EffectTransitioned` (`AuditOnly`), and emit `ToolSettled` in the exact original assistant call index order regardless of which read-only call completed first.

### 3. Dual `FinishReason::Length` Truncation Guard

1. **Tool Calls Truncated (`finish_reason == FinishReason::Length && message.has_tool_calls()`)**:
   - Before any `EffectRecord` preparation or approval request, `ToolBatchExecutor::settle_truncated_tool_calls` appends an `AuditOnly` `AuditNote` (`category: "truncated_tool_calls_blocked"`), logs `ToolCalled`, and settles each truncated call directly via `ToolSettled { is_error: true, .. }` instructing the model to retry with smaller or incremental calls. This preserves wire `tool_use`/`tool_result` pairing without executing partial arguments or creating `EffectRecord`s.
2. **Text Response Truncated (`finish_reason == FinishReason::Length && !message.has_tool_calls()`)**:
   - Add `ResponseNotTruncatedVerifier` (`crates/core/verify/src/gate.rs`) to `VerificationGate::with_default_invariants()`. Whenever the turn's latest `AssistantOutput` ended with `FinishReason::Length`, verification returns `VerificationVerdict::Failed`, injecting `VerificationFeedback` for self-repair instead of permitting `VerifiedComplete`.

## Consequences

- **Positive**: Independent `ReadOnly` tool batches achieve bounded concurrent I/O overlap while preserving byte-for-byte deterministic WAL ordering (`ToolCalled`, `EffectPrepared`, `EffectTransitioned`, `ToolSettled`) and clean offline replay; mutating tools never overlap with any other call; truncated model outputs fail safe on both tool-call and completion paths.
- **Positive**: `crates/core/*` retains zero external async runtime dependencies and zero `unsafe_code`.
- **Negative / Trade-off**: Because Stage 1 and Stage 3 run sequentially around Stage 2, approval prompts within a wave (if a `ReadOnly` pre-hook explicitly returns `Ask`) stay ordered and unambiguous; callers constructing `RuntimeConfigRequest` literals directly without `..Default::default()` specify `max_concurrent_read_only_tools`.
