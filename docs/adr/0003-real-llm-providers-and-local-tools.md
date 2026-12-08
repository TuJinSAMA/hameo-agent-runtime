# ADR-0003: Real LLM Protocol Adapters and Local Host Tool Execution

- **Status**: Accepted
- **Date**: 2026-11-29

## Context

`hameo-agent-runtime` established its Core/Host separation in ADR-0001 and its synchronous `TurnMachine` + async `AgentRuntime` loop in ADR-0002. All core state transitions, tool pipelines, verification gates, and replay checks were validated offline against scripted mocks.

To connect the runtime to live model endpoints and execute real workspace operations without weakening any P0/P1 invariants, we must address:

1. **Preemptive In-Flight Cancellation**: `CancellationToken` previously offered only synchronous polling (`is_cancelled()`), which cannot interrupt blocked HTTP response headers/streams or running child processes.
2. **Core/Host Async & Network Isolation**: `crates/core/*` must remain strictly zero-IO and zero-network (no `reqwest`, no `tokio` IO/process/net/time features). Only `crates/host/*` may host HTTP clients, async timers, and subprocesses.
3. **Wire-Protocol Correctness & Offline Testability**: Real adapters for OpenAI Responses, OpenAI Chat Completions, and Anthropic Messages require accurate multi-turn tool call wire encoding and incremental SSE parsing, while remaining 100% testable in offline sandboxes.
4. **Local Capability Hardening & Future OS Sandbox Swappability**: Local filesystem operations must prevent nested parent symlink escapes; subprocess execution must enforce bounded output, timeout/cancellation kills, and credential scrubbing; and the tool layer must isolate process execution behind a clean async seam so an OS-level sandbox runner can replace the host process backend in a later phase.

## Decisions

1. **Pure-`std` `CancellationToken::cancelled()` in `hameo-protocol`**
   - Replace the simple boolean inside `CancellationToken` with an `Arc<CancelState>` combining an `AtomicBool`, a `Mutex<BTreeMap<u64, Waker>>` waker registry, and a `Mutex<Vec<Weak<CancelState>>>` child list.
   - Parent cancellation iteratively wakes registered waiters and cascades to live child tokens without holding any `Mutex` across `.wake()` calls.
   - `CancellationFuture` implements `Future<Output = ()> + Send + Unpin` and removes its waker registration on `Drop`, keeping `crates/core/*` 100% pure `std`.
   - `LlmError` gains `AuthenticationFailed(String)` and `HttpStatus { status, message, retryable }` variants for structured HTTP status classification.

2. **Host-Only `reqwest` (`rustls-tls`) + Injectable `HttpTransport` & Shared `SseDecoder`**
   - Add `reqwest` (`default-features = false`, `rustls-tls`, `json`, `stream`), `bytes`, and `tokio` runtime/time/sync/process/io features exclusively to `crates/host/*` crates.
   - Define `HttpTransport` / `HttpByteStream` traits in `hameo-llm-providers`, with `ReqwestTransport` as the production implementation and full header secret redaction in `Debug`.
   - Implement a deterministic, UTF-8- and CRLF-safe incremental `SseDecoder` with a bounded frame cap (4 MiB) driving an `SseEventParser` trait per protocol family:
     - **OpenAI Responses**: top-level `function_call` / `function_call_output` items, `output_text` for assistant history, `item_id -> call_id` tracking across streaming delta events.
     - **OpenAI Chat Completions**: `assistant.tool_calls` and per-call `role: "tool"` messages; buffers `choices[0].finish_reason` until trailing `usage` chunks arrive and emits `StreamChunk::Done` at `[DONE]`/EOF so `StreamAccumulator` never rejects late usage frames.
     - **Anthropic Messages**: extracts `system` blocks, merges consecutive `Role::Tool` / `Role::User` messages into a single `"user"` message array to uphold alternating-role rules, sends `x-api-key` and `anthropic-version`, and emits merged `Usage` before `Done` on `message_stop`.

3. **Symlink-Safe Local Filesystem, Async Preemptible `AsyncProcessExecutor`, and 6 Built-in Tools**
   - **`LocalEnvRequest::resolve() -> Result<LocalEnvSpec, CapabilityError>`**: explicit boundary validation for `workspace_root`, `sandbox_mode`, read/output limits, command timeout bounds, and redacted secret tokens.
   - **`LocalFileSystem`**: closes the nested-new-file symlink bypass by walking `ancestors()` to the deepest existing directory before `canonicalize`; adds bounded reads, atomic temp-file-plus-rename writes, deterministic directory listings, and bounded text search.
   - **`AsyncProcessExecutor` & `LocalProcessRunner`**: isolates subprocess spawning behind `AsyncProcessExecutor` so an OS-sandboxed backend can be plugged in later without touching `RunCommandTool`. Enforces confined `cwd`, bounded stdout/stderr draining to prevent pipe deadlocks, `tokio::select!` preemption on `cancel.cancelled()` and `timeout_ms` (`child.kill()`), and scrubbing of credential-like environment variables plus configured secret values.
   - **Built-in Tools & Default Pipeline**:
     - `read_file`, `list_dir`, `search_files` (`EffectClass::ReadOnly`);
     - `write_file`, `edit_file` (`EffectClass::IdempotentWrite`, `requires_idempotency_key: true`);
     - `run_command` (`EffectClass::NonIdempotentExternal`, `requires_idempotency_key: true`, structured `program` + `args`, no shell string parsing; timeouts map to `CapabilityError::Timeout` -> `UnknownOutcome` and cancellations map to `ToolError::Cancelled` -> `UnknownOutcome`).
     - Wire `MutatingToolApprovalHook`, `SandboxMonotonicGuard`, `SecretRedactionPostHook`, and `OutputTruncationPostHook` as the default admission/normalization pipeline.

## Consequences

- `xtask verify` continues to guarantee zero network, filesystem, or `tokio` IO leakage into `crates/core/*`.
- Every host protocol adapter and local tool pipeline stage is fully verified offline via `MockHttpTransport` and temporary workspaces, while `crates/host/server/examples/live_agent.rs` provides immediate live-model smoke testing.
- Replacing `LocalProcessRunner` with an OS-level sandboxed process backend later requires only implementing `AsyncProcessExecutor` and updating `LocalEnvSpec` wiring.
