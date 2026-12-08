# ADR-0002: Turn State Machine, Typed Session Projections, and Async Core Agent Loop

- **Status**: Accepted
- **Date**: 2026-11-29

## Context

`hameo-agent-runtime` established its workspace crate boundaries, `EffectRecord` lifecycle, `PipelineEvaluator`, `VerificationGate`, and `TurnState` enum in ADR-0001. To implement the core agent execution loop without coupling `crates/core/*` to any concrete async runtime or host IO, we need explicit contracts for:

1. Separating deterministic state transitions from async IO-bound capability seams.
2. Defining dyn-safe async trait boundaries across `hameo-llm`, `hameo-session`, `hameo-tools`, and `hameo-core` with zero new external runtime dependencies in `crates/core/*`.
3. Replacing loosely typed event fields in `SessionEventPayload` with shared domain value types so projections can reconstruct exact turn and effect state after crashes or pauses.
4. Enforcing WAL-ordered side-effect persistence, orphan tool call settlement, concurrency-safe tool classification, and bounded verification self-repair.

## Decisions

1. **Pure Synchronous `TurnMachine` + Async `AgentRuntime` Driver**
   - `TurnMachine` in `hameo-core` owns deterministic turn lifecycle state (`TurnState`, executed step count, verification attempt count, and terminal/continuation semantics) with zero locks and zero async dependencies.
   - `AgentRuntime` drives the async execution loop (`ContextAssembler` -> `ModelProvider::stream_call` -> guarded `ToolPipeline` / `ToolHandler` -> `VerificationGate`) and records every transition into `SessionStore`.

2. **Pure-`std` `BoxFuture` Async Seams & Interior-Synchronized `&self` `SessionStore`**
   - Define `pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>` together with `CancellationToken` and `Clock` (`SystemClock`, `MonotonicClock`) in `hameo-protocol`.
   - Core capability traits (`ModelProvider`, `ModelStream`, `SessionStore`, `ToolHandler`, `ApprovalProvider`) use `BoxFuture` so they remain object-safe (`dyn Trait` / `Arc<dyn Trait>`) without proc-macro dependencies or `tokio` IO features inside `crates/core/*`.
   - `SessionStore` methods take `&self` rather than `&mut self`; store implementations (`InMemorySessionStore`, `JsonlSessionStore`) use internal synchronization and drop lock guards before returning futures (satisfies `clippy::await_holding_lock`).

3. **Shared Value Types in `hameo-protocol` & Strongly-Typed Session Projections**
   - Place `EffectClass`, `EffectDeclaration`, `EffectState`, `ReconcileOutcome`, `TurnState`, `TurnTransitionError`, and `VerificationVerdict` in `hameo-protocol` (re-exported by `hameo-tools`, `hameo-verify`, and `hameo-core`) so `hameo-session` events stay strongly typed without introducing circular crate dependencies.
   - Replace stringly-typed `EffectRecorded`, `TurnEnded`, and `VerificationRecorded` fields in `SessionEventPayload` with `TurnStateChanged`, `TurnEnded`, `EffectPrepared`, `EffectTransitioned`, `VerificationRecorded`, and `VerificationFeedback`.
   - Implement `EffectLedgerProjection` (`hameo-tools`) and `TurnProjection` (`hameo-core`) as pure folds over committed session events.

4. **Loop Safety & Recovery Contracts**
   - **Step Snapshot**: Each step captures an immutable `StepSnapshot` freezing `ModelCallSpec` and advertised `ToolSpec`/`ToolSchema` definitions across the model call and its resulting tool batch.
   - **WAL Side-Effect Ordering**: `EffectPrepared` and `EffectTransitioned(Dispatched)` are persisted to `SessionStore` *before* `ToolHandler::execute` is invoked.
   - **Orphan Tool Call Settlement**: Cancelled, denied, or skipped tool calls after a pause/abort always emit a paired `ToolSettled(is_error: true)` event so conversation history never contains dangling tool calls.
   - **Concurrency Classification**: `EffectDeclaration::is_concurrency_safe()` aligns with `EffectClass::ReadOnly`; v0.1 executes tool batches sequentially for deterministic event ordering while preserving the concurrency-safety contract for future read/write batching.
   - **Verification Gate & Self-Repair**: Model transport/API errors skip `VerificationGate` to prevent error-retry spirals. When `VerificationGate` returns `Failed`, `VerificationFeedback` (`VisibilityScope::ModelEligible`) is appended and the turn re-enters `Running` up to `max_verification_attempts`. `Blocked` or any `UnknownOutcome` effect pauses the turn in `TurnState::AwaitingReconcile` without auto-retry; `Inconclusive` terminates in `TurnState::VerificationFailed`.

## Consequences

- All core state transitions, effect recovery rules, and verification loops are 100% testable offline using `InMemorySessionStore`, `MonotonicClock`, and scripted mock providers.
- Host crates (`hameo-storage`, `hameo-llm-providers`, `hameo-host-local`) implement the async `&self` seams without changing core domain logic.
- `SessionEventPayload` schema v1 evolves cleanly prior to production rollout with full type safety across replay and recovery.
