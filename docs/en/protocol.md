# Hameo Stdio JSON-RPC Protocol v1 Specification

[中文版本](../zh/protocol.md)

- **Protocol Version**: `1.0` (`protocol_version = "1.0"`)
- **Contract Scope**: v0.1.0 and all `0.1.x` patch releases
- **Schemas**: [`schemas/v1/`](../../schemas/v1/)
- **Source Crate**: [`hameo-protocol`](../../crates/core/protocol/src/wire/v1/mod.rs) (`hameo_protocol::wire::v1`)

---

## 1. Overview and Versioning

Hameo separates its in-process runtime (`hameo-core` and host crates) from user-facing clients (`hameo-cli`, third-party frontends, and future SDKs) across a strict **Stdio JSON-RPC 2.0** wire boundary.

- **Version Format**: `protocol_version` is a strict `<major>.<minor>` unsigned integer pair (currently `"1.0"`).
- **Major Negotiation**: Different major versions are incompatible. If the client sends a `protocol_version` with `major != 1`, the server rejects `runtime/initialize` with `-32003` (`unsupported_protocol_version`).
- **Minor Negotiation**: Within major version `1`, higher minor versions are strictly additive. When `major == 1`, the server responds with `protocol_version = "1.<min(client_minor, server_minor)>"` (currently `"1.0"`).
- **Additive-Only Compatibility Guarantee (`0.1.x`)**:
  - Throughout `0.1.x`, protocol v1 only adds optional fields, new methods, new `session/event` payload types, new `delta_kind`s, or new notification `kind`s. Existing required fields, method semantics, and error codes do not break.
  - **Client Forward Compatibility Requirement**: Clients **must** ignore unknown JSON object fields, unknown `session/event` notification `kind`s, unknown `stream_delta` `delta_kind`s, and unknown `session/event` persisted payload `type`s without failing.

---

## 2. Transport and Framing

### 2.1 NDJSON over Stdio

- **Encoding**: UTF-8 Newline-Delimited JSON (NDJSON). Every JSON-RPC message is serialized as a single-line JSON object terminated by `\n`.
- **Stream Separation (P8)**:
  - **`stdout` (Server → Client)**: Strictly reserved for JSON-RPC 2.0 protocol frames. Every non-empty line emitted on `stdout` must parse as a valid JSON-RPC 2.0 request, response, or notification.
  - **`stderr` (Server → Host/Logs)**: Strictly reserved for diagnostics, tracing, and startup errors, even when running at `trace` log level. Clients must never parse server `stderr` as protocol frames.

### 2.2 Bidirectional Communication & Concurrency

- Both peers may initiate requests, notifications, and responses concurrently over the same stdio channel:
  - Client → Server requests: `runtime/*`, `session/*`, `turn/*`, `effect/*`
  - Server → Client notifications: `session/event`
  - Server → Client requests: `approval/request`, `input/request`
- The server processes incoming requests concurrently. An active `turn/start` or `turn/resume` returns immediately with `{ session_id, turn_id }`, and in-flight execution never blocks `turn/interrupt` or `turn/steer`.

### 2.3 Strict JSON-RPC 2.0 Framing Rules

- **Version Marker**: Every frame must contain `"jsonrpc": "2.0"`.
- **Request IDs**: `id` on a request must be a JSON string or 64-bit signed integer (`RpcId`). Requests carrying `"id": null` are rejected with `-32600` (Invalid Request) and `"id": null` in the error response.
- **Explicit `"id": null` on Indeterminate Errors**: On error responses where the request `id` cannot be determined (syntax error `-32700`, batch arrays, or malformed/missing `id`), the server **must** emit `"id": null` explicitly (never `0` or omitted).
- **No Batch Requests**: JSON array payloads (`[...]`) are not supported in v1 and are rejected with `-32600` and `"id": null`.
- **Object Results**: Every v1 successful response returns a JSON object `{ ... }` in `result` (never bare `null`).

---

## 3. Connection Lifecycle

```mermaid
sequenceDiagram
  participant C as Client (CLI / SDK)
  participant S as hameo-server
  C->>S: runtime/initialize (protocol_version: "1.0")
  S-->>C: InitializeResult (capabilities)
  C->>S: session/create or session/load
  S-->>C: SessionCreateResult / SessionLoadResult
  C->>S: turn/start
  S-->>C: TurnStartResult { session_id, turn_id }
  S-->>C: session/event (persisted / stream_delta / ...)
  S->>C: approval/request
  C-->>S: WireApprovalDecision
  S-->>C: session/event (persisted: turn_ended)
```

### 3.1 Mandatory Handshake (`runtime/initialize`)

- `runtime/initialize` **must** be the first method called on a connection.
- Calling **any** other method before `runtime/initialize` succeeds (including `runtime/ping`) returns `-32002` (`not_initialized`).
- Calling `runtime/initialize` a second time on an already initialized connection returns `-32005` (`conflict`).

### 3.2 Disconnect and Stdin EOF Semantics (P9)

When the client closes `stdin` (EOF) or disconnects unexpectedly:

1. Every pending `approval/request` is immediately resolved as **denied** (fail-closed) and audited to the session log.
2. Every pending `input/request` is resolved as **cancelled**.
3. Every running turn is cancelled and converges to `Interrupted` (or records `UnknownOutcome` if an external effect had already been dispatched and did not settle in time).
4. All in-flight effect ledger transitions and terminal turn events are flushed to durable storage.
5. The server exits with exit code `0` within **5 seconds**.

---

## 4. Client → Server Methods

### 4.1 `runtime/initialize`

Negotiates protocol version and exchanges client/server capabilities.

- **Params**:
  - `client`: `{ name: string, version: string }` (required)
  - `protocol_version`: `string` (required, e.g., `"1.0"`)
  - `capabilities`: optional `{ supports_approval_requests?: bool, supports_input_requests?: bool, supports_stream_deltas?: bool }`
- **Result**:
  - `server`: `{ name: string, version: string }`
  - `protocol_version`: `string` (negotiated version, e.g., `"1.0"`)
  - `capabilities`: `{ protocol_families: string[], transports: string[], supports_approval_modes: ApprovalMode[], supports_steer: bool, supports_reconcile: bool, supports_resume: bool, supports_session_replay: bool, verification_first: bool, effect_first: bool }`
- **Errors**: `-32602` (invalid params), `-32001` (`invalid_input`), `-32003` (`unsupported_protocol_version`), `-32005` (`conflict` on duplicate call).

Example:

```json
{"jsonrpc":"2.0","id":1,"method":"runtime/initialize","params":{"client":{"name":"hameo-cli","version":"0.1.0"},"protocol_version":"1.0","capabilities":{"supports_approval_requests":true,"supports_input_requests":true,"supports_stream_deltas":true}}}
{"jsonrpc":"2.0","id":1,"result":{"server":{"name":"hameo-server","version":"0.1.0"},"protocol_version":"1.0","capabilities":{"protocol_families":["openai_responses","openai_chat_completions","anthropic_messages"],"transports":["stdio"],"supports_approval_modes":["read_only","ask","auto_edit","full_auto"],"supports_steer":true,"supports_reconcile":true,"supports_resume":true,"supports_session_replay":true,"verification_first":true,"effect_first":true}}}
```

### 4.2 `runtime/ping`

Verifies server liveness after initialization.

- **Params**: `{}` (optional fields ignored)
- **Result**: `{ status: "ok", protocol_version: string, server_version: string }`
- **Errors**: `-32002` (`not_initialized` if called before `runtime/initialize`).

Example:

```json
{"jsonrpc":"2.0","id":2,"method":"runtime/ping","params":{}}
{"jsonrpc":"2.0","id":2,"result":{"status":"ok","protocol_version":"1.0","server_version":"0.1.0"}}
```

### 4.3 `session/create`

Creates and persists a new durable session.

- **Params**: `{ session_id?: SessionId, title?: string, approval_mode?: ApprovalMode }`
- **Result**: `{ session_id: SessionId, created_at_ms: uint64, approval_mode: ApprovalMode }`
- **Errors**: `-32002` (`not_initialized`), `-32001` (`invalid_input`), `-32005` (`conflict` if explicit `session_id` already exists), `-32014` (`storage_failure`).

Example:

```json
{"jsonrpc":"2.0","id":3,"method":"session/create","params":{"title":"Fix flaky test","approval_mode":"ask"}}
{"jsonrpc":"2.0","id":3,"result":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","created_at_ms":1765180800000,"approval_mode":"ask"}}
```

### 4.4 `session/list`

Lists persisted sessions and their aggregated token usage.

- **Params**: `{ limit?: uint32 }`
- **Result**: `{ sessions: WireSessionSummary[] }`, where each summary contains `{ session_id, title?, created_at_ms, updated_at_ms, event_count, turn_count, last_turn_state?, usage: { input_tokens, output_tokens, cached_input_tokens? } }`.
- **Errors**: `-32002` (`not_initialized`), `-32014` (`storage_failure`).

Example:

```json
{"jsonrpc":"2.0","id":4,"method":"session/list","params":{"limit":20}}
{"jsonrpc":"2.0","id":4,"result":{"sessions":[{"session_id":"01939e1f-9a10-7b20-8100-000000000001","title":"Fix flaky test","created_at_ms":1765180800000,"updated_at_ms":1765180815000,"event_count":14,"turn_count":1,"last_turn_state":"verified_complete","usage":{"input_tokens":420,"output_tokens":130,"cached_input_tokens":64}}]}}
```

### 4.5 `session/load`

Loads an existing session from durable storage (used after restart or `/resume`).

- **Params**: `{ session_id: SessionId, from_seq?: EventSeq }`
  - When `from_seq` is present, the server **first** emits persisted `session/event` (`kind: "persisted"`) notifications in strictly ascending `seq` order for all events with `seq >= from_seq` before returning the `session/load` result.
- **Result**: `{ session: WireSessionSummary, head_seq?: EventSeq, replayed_count: uint64, active_turn_id?: TurnId, unsettled_effects?: WireUnsettledEffectSummary[] }`
  - Each `WireUnsettledEffectSummary` contains `{ turn_id, effect_id, call_id, tool_name, state, declaration }`.
- **Errors**: `-32002` (`not_initialized`), `-32004` (`not_found`), `-32006` (`session_locked` if locked by another server process), `-32014` (`storage_failure`).
- **Crash recovery**: if the previous server process stopped while this session's latest turn was still `Idle`, `Running`, or `Verifying` (or `VerificationFailed` without a `turn_ended`), `session/load` first closes that stranded turn before answering. Nothing is executed during recovery: effects still `Prepared` never ran and become `Cancelled`, and tool calls of the interrupted step that have no result and no dispatched effect receive an error result stating they were not executed. The turn then converges to `AwaitingReconcile` when `Dispatched` or `UnknownOutcome` effects remain, to `Failed` when it stopped during a verification repair, or to `Interrupted` otherwise, persisting the `turn_state_changed` and `turn_ended` events like any normal transition (a `from_seq` replay therefore includes them). Stranded `Dispatched` effects are **never re-executed**; they remain for `turn/reconcile`. The same recovery runs implicitly before `turn/start`, `turn/reconcile`, `effect/resolve`, and `turn/resume`, so clients can always follow the workflow in §5 after a crash.

Example:

```json
{"jsonrpc":"2.0","id":5,"method":"session/load","params":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","from_seq":0}}
{"jsonrpc":"2.0","id":5,"result":{"session":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","created_at_ms":1765180800000,"updated_at_ms":1765180815000,"event_count":14,"turn_count":1,"last_turn_state":"verified_complete","usage":{"input_tokens":420,"output_tokens":130}},"head_seq":13,"replayed_count":14}}
```

### 4.6 `turn/start`

Starts a new turn on `session_id` and returns immediately; execution progress and completion arrive via `session/event`.

- **Params**: `{ session_id: SessionId, turn_id?: TurnId, input: WireContentPart[], approval_mode?: ApprovalMode, model_override?: { provider_id?, model?, reasoning_effort? } }`
- **Result**: `{ session_id: SessionId, turn_id: TurnId }`
- **Errors**: `-32002` (`not_initialized`), `-32001` (`invalid_input`), `-32004` (`not_found`), `-32005` (`conflict` if another turn is already active), `-32006` (`session_locked`), `-32010` (`unknown_effect_outcome` if prior turn left unsettled effects blocking execution).

Example:

```json
{"jsonrpc":"2.0","id":6,"method":"turn/start","params":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","input":[{"kind":"text","text":"Read README.md and summarize it."}]}}
{"jsonrpc":"2.0","id":6,"result":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","turn_id":"01939e1f-9b00-7000-8000-000000000002"}}
```

### 4.7 `turn/interrupt`

Requests cancellation of an in-flight turn. Must never be blocked by `turn/start`.

- **Params**: `{ session_id: SessionId, turn_id: TurnId, reason?: string }`
- **Result**: `{ session_id: SessionId, turn_id: TurnId, accepted: bool }`
- **Errors**: `-32002` (`not_initialized`), `-32004` (`not_found`).

Example:

```json
{"jsonrpc":"2.0","id":7,"method":"turn/interrupt","params":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","turn_id":"01939e1f-9b00-7000-8000-000000000002","reason":"sigint"}}
{"jsonrpc":"2.0","id":7,"result":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","turn_id":"01939e1f-9b00-7000-8000-000000000002","accepted":true}}
```

### 4.8 `turn/steer`

Queues a user steering message to be injected at the next step boundary of a running turn (persisted as `user_input` with `source: "steer"`).

- **Params**: `{ session_id: SessionId, turn_id: TurnId, input: WireContentPart[] }`
- **Result**: `{ session_id: SessionId, turn_id: TurnId, accepted: bool }`
- **Errors**: `-32002` (`not_initialized`), `-32001` (`invalid_input`), `-32004` (`not_found`), `-32009` (`invalid_state_transition` if turn is not `Running`).

Example:

```json
{"jsonrpc":"2.0","id":8,"method":"turn/steer","params":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","turn_id":"01939e1f-9b00-7000-8000-000000000002","input":[{"kind":"text","text":"Also check unit tests."}]}}
{"jsonrpc":"2.0","id":8,"result":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","turn_id":"01939e1f-9b00-7000-8000-000000000002","accepted":true}}
```

### 4.9 `turn/reconcile`

Probes unsettled (`Dispatched` / `UnknownOutcome`) effects of a paused (`AwaitingReconcile` or `Interrupted`) turn without re-executing tools.

- **Params**: `{ session_id: SessionId, turn_id: TurnId }`
- **Result**: `{ session_id: SessionId, turn_id: TurnId, items: WireReconcileItem[], all_settled: bool }`, where `WireReconcileItem` has `{ effect_id, call_id, outcome: ReconcileOutcome, resulting_state: EffectState }`.
- **Errors**: `-32002` (`not_initialized`), `-32004` (`not_found`), `-32009` (`invalid_state_transition`).

Example:

```json
{"jsonrpc":"2.0","id":9,"method":"turn/reconcile","params":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","turn_id":"01939e1f-9b00-7000-8000-000000000002"}}
{"jsonrpc":"2.0","id":9,"result":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","turn_id":"01939e1f-9b00-7000-8000-000000000002","items":[{"effect_id":"eff-1","call_id":"call-1","outcome":{"kind":"requires_manual_review","evidence":"server crashed while dispatched"},"resulting_state":"unknown_outcome"}],"all_settled":false}}
```

### 4.10 `effect/resolve`

Records an explicit operator decision for an unsettled effect (`confirmed_succeeded`, `confirmed_not_applied`, or `requires_manual_review`). Idempotent when the target effect is already settled.

- **Params**: `{ session_id: SessionId, turn_id: TurnId, effect_id: EffectId, outcome: { kind: "confirmed_succeeded", summary } | { kind: "confirmed_not_applied", reason } | { kind: "requires_manual_review", evidence } }`
- **Result**: `{ session_id: SessionId, turn_id: TurnId, effect_id: EffectId, resulting_state: EffectState, all_settled: bool }`
- **Errors**: `-32002` (`not_initialized`), `-32004` (`not_found`), `-32009` (`invalid_state_transition`).

Example:

```json
{"jsonrpc":"2.0","id":10,"method":"effect/resolve","params":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","turn_id":"01939e1f-9b00-7000-8000-000000000002","effect_id":"eff-1","outcome":{"kind":"confirmed_succeeded","summary":"webhook delivered once"}}}
{"jsonrpc":"2.0","id":10,"result":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","turn_id":"01939e1f-9b00-7000-8000-000000000002","effect_id":"eff-1","resulting_state":"succeeded","all_settled":true}}
```

### 4.11 `turn/resume`

Resumes a paused `AwaitingReconcile` turn after all unsettled effects have settled. Maps 1:1 to `resume_turn`.

- **Params**: `{ session_id: SessionId, turn_id: TurnId, approval_mode?: ApprovalMode, model_override?: WireModelOverride }`
- **Result**: `{ session_id: SessionId, turn_id: TurnId }` (immediate acknowledgment; remaining steps and final `turn_ended` arrive via `session/event`)
- **Errors**: `-32002` (`not_initialized`), `-32004` (`not_found`), `-32009` (`invalid_state_transition` if turn is not `AwaitingReconcile`), `-32010` (`unknown_effect_outcome` if any effect remains unsettled).

Example:

```json
{"jsonrpc":"2.0","id":11,"method":"turn/resume","params":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","turn_id":"01939e1f-9b00-7000-8000-000000000002"}}
{"jsonrpc":"2.0","id":11,"result":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","turn_id":"01939e1f-9b00-7000-8000-000000000002"}}
```

---

## 5. Reconcile & Resume Workflow (P0 Effect-First)

A `NonIdempotentExternal` effect in `Dispatched` or `UnknownOutcome` is **never automatically replayed**. After a timeout, interrupt, or server crash:

1. Call `session/load` to inspect `active_turn_id` and `unsettled_effects` (and replay history if needed).
2. Call `turn/reconcile` for the paused `turn_id` to probe read-only reconciliation hooks (`all_settled` may become `true` if all effects resolved automatically).
3. For every remaining item in `unknown_outcome`, display the evidence to the operator and call `effect/resolve` with `confirmed_succeeded` or `confirmed_not_applied`.
4. Once `all_settled == true`, explicitly call `turn/resume` to transition `AwaitingReconcile -> Running` and drive the turn to `VerifiedComplete` through `VerificationGate`.

---

## 6. Server → Client Notification: `session/event`

All turn progress, replayed log records, and streaming updates flow through `session/event`, discriminated by `"kind"`:

### 6.1 Variants of `session/event`

| `kind` | Persisted? | Fields | Purpose |
|---|---|---|---|
| `persisted` | Yes | `session_id`, `event: WireSessionEvent` | Exact 1:1 mirror of an appended JSONL event (`seq` monotonically increasing without gaps) |
| `stream_delta` | No | `session_id`, `turn_id`, `step_id`, `delta: WireStreamDelta` | Ephemeral streaming token/reasoning/tool-call delta (`delta_kind`: `text`, `reasoning`, `refusal`, `tool_call`) |
| `stream_invalidated` | No | `session_id`, `turn_id`, `step_id`, `attempt`, `reason` | Sent before a provider retry so clients discard unpersisted deltas for that `step_id` |

### 6.2 `WireSessionEvent` Envelope

```json
{
  "seq": 4,
  "timestamp_ms": 1765180800123,
  "schema_version": 1,
  "visibility": "model_eligible",
  "ignorable": false,
  "payload": { "type": "turn_started", "turn_id": "turn-1" }
}
```

- `visibility`: `"model_eligible"` | `"audit_only"` | `"redacted_evidence"`.
- Clients rendering persisted logs **must** accept unrecognized `payload.type` values (and unrecognized `kind` / `delta_kind` values) without erroring.

### 6.3 Persisted Payload Catalog (23 Standard `type` Values)

| `type` | Key Fields |
|---|---|
| `session_created` | `session_id` |
| `turn_started` | `turn_id` |
| `turn_state_changed` | `turn_id`, `from`, `to`, `reason` |
| `turn_ended` | `turn_id`, `final_state`, `reason`, `terminal?`, `steps_executed?`, `verification_attempts?`, `usage?` |
| `step_started` | `turn_id`, `step_id`, `step_index` |
| `step_ended` | `turn_id`, `step_id`, `step_index` |
| `user_input` | `message`, `turn_id?`, `source?` (`"initial"` \| `"steer"`) |
| `model_request_dispatched` | `turn_id`, `step_id`, `provider_id`, `model`, `message_count`, `tool_names` |
| `assistant_output` | `turn_id`, `step_id`, `message`, `reasoning?`, `refusal?`, `provider_response_id?`, `usage?`, `finish_reason` |
| `reasoning_effort_changed` | `turn_id?`, `previous?`, `effort?` |
| `tool_called` | `turn_id`, `step_id`, `call_id`, `name`, `arguments_json` |
| `tool_settled` | `turn_id`, `step_id`, `call_id`, `content`, `parts?`, `is_error` |
| `effect_prepared` | `turn_id`, `step_id`, `effect_id`, `call_id`, `declaration`, `idempotency_key?` |
| `effect_transitioned` | `turn_id`, `effect_id`, `call_id`, `state`, `evidence_note?` |
| `verification_recorded` | `turn_id`, `verdict`, `summary` |
| `verification_feedback` | `turn_id`, `message` |
| `tools_activated` | `turn_id`, `step_id`, `tool_names`, `query?` |
| `audit_note` | `category`, `detail` |
| `instruction_loaded` | `source_kind` (`"system_prompt"` \| `"project_file"` \| `"environment"`), `source_locator`, `digest`, `content`, `order_index` |
| `approval_requested` | `turn_id`, `step_id`, `call_id`, `tool_name`, `summary`, `effect`, `approval_mode` |
| `approval_decided` | `turn_id`, `step_id`, `call_id`, `tool_name`, `decision`, `source` |
| `context_compacted` | `turn_id?`, `replaced_from_seq`, `replaced_to_seq`, `summary_source`, `summary_text`, `estimated_tokens_before?`, `estimated_tokens_after?` |
| `provider_retry` | `turn_id`, `step_id`, `attempt`, `max_attempts`, `delay_ms`, `retry_after_ms?`, `status_code?`, `reason`, `invalidated_stream` |

### 6.4 `WireTurnTerminal` and Reference CLI Exit Codes

| `terminal.kind` | Key Fields | Exit Code |
|---|---|---|
| `verified_complete` | `message?` | `0` |
| `failed` | `reason`, `error?` | `1` |
| `verification_failed` | `summary`, `findings?` | `3` |
| `awaiting_reconcile` | `unsettled_effect_ids` | `4` |
| `max_steps_reached` | `steps_executed` | `5` |
| `interrupted` | `reason` | `130` |

---

## 7. Server → Client Requests

### 7.1 `approval/request`

Issued when a tool call requires interactive approval under the active approval mode:

| Mode | `read_only` | `idempotent_write` | `non_idempotent_external` |
|---|---|---|---|
| `read_only` | Allow | Deny (no prompt) | Deny (no prompt) |
| `ask` | Allow | Prompt | Prompt |
| `auto_edit` | Allow | Allow within workspace | Prompt |
| `full_auto` | Allow | Allow | Allow |

No approval mode (`full_auto` included) or granted decision can ever bypass Monotonic Guards or OS process sandboxing. Session-scoped and scope-scoped grants exist in server memory only and are **not** restored after a server restart.

- **Params**: `{ session_id, turn_id, step_id, call_id, tool_name, summary, effect: EffectDeclaration, suggested_scope?: WireApprovalScope, timeout_ms?: uint64 }`
  - `WireApprovalScope`: `{ tool_name, path_prefix?, command_prefix? }`
- **Result** (`WireApprovalDecision`):
  - `{ "decision": "allow_once" }`
  - `{ "decision": "allow_session" }`
  - `{ "decision": "allow_scope", "scope": { "tool_name": "...", "path_prefix"?: "...", "command_prefix"?: "..." } }`
  - `{ "decision": "deny", "reason"?: "..." }`
- **Fail-Closed Rule**: Missing response, malformed JSON, JSON-RPC error response, timeout, or client disconnect **always** resolves as `deny`.

Example:

```json
{"jsonrpc":"2.0","id":"srv-1","method":"approval/request","params":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","turn_id":"01939e1f-9b00-7000-8000-000000000002","step_id":"step-1","call_id":"call-1","tool_name":"write_file","summary":"Write src/lib.rs","effect":{"effect_class":"idempotent_write","resource_scope":"workspace://src/lib.rs","requires_idempotency_key":false},"suggested_scope":{"tool_name":"write_file","path_prefix":"src/"},"timeout_ms":30000}}
{"jsonrpc":"2.0","id":"srv-1","result":{"decision":"allow_scope","scope":{"tool_name":"write_file","path_prefix":"src/"}}}
```

### 7.2 `input/request`

Requests supplementary user/host input during a turn.

- **Params**: `{ session_id, turn_id, step_id?, request_id, prompt, choices?, sensitive?, timeout_ms? }`
- **Result**: `{ "status": "submitted", "value": "..." }` or `{ "status": "cancelled", "reason"?: "..." }`
- **Fail-Closed Rule**: Timeout, malformed response, JSON-RPC error, or disconnect resolves as `cancelled`.

---

## 8. Error Code Mapping

### 8.1 Standard JSON-RPC 2.0 Protocol Errors

| JSON-RPC `code` | Meaning | `id` |
|---|---|---|
| `-32700` | Parse error (invalid JSON syntax) | `null` |
| `-32600` | Invalid Request (batch array, missing/bad `jsonrpc`, invalid/null request `id`, non-object frame) | Extracted `id` if valid, else `null` |
| `-32601` | Method not found | Request `id` |
| `-32602` | Invalid params | Request `id` |
| `-32603` | Internal JSON-RPC transport/serialization error | Request `id` (or `null`) |

### 8.2 Application Errors (`-32000..-32015`)

Every application error includes `error.data`:

```json
{
  "code": "not_initialized",
  "kind": "invalid_input",
  "details": { "method": "session/create" }
}
```

| JSON-RPC `code` | `error.data.code` (`ErrorCode`) | Typical Trigger |
|---|---|---|
| `-32000` | `internal` | Unclassified internal runtime error |
| `-32001` | `invalid_input` | Config/input validation failure, malformed version, invalid path |
| `-32002` | `not_initialized` | Any method (including `runtime/ping`) invoked before `runtime/initialize` |
| `-32003` | `unsupported_protocol_version` | Handshake `protocol_version` major version != `1` |
| `-32004` | `not_found` | Missing `session_id`, `turn_id`, or `effect_id` |
| `-32005` | `conflict` | Duplicate `runtime/initialize`, duplicate active turn, or idempotency conflict |
| `-32006` | `session_locked` | Exclusive cross-process session write lock held by another server |
| `-32007` | `policy_denied` | Denied by Monotonic Guard, OS sandbox, `read_only` mode, or SSRF guard |
| `-32008` | `approval_required` | Interactive approval denied or fail-closed |
| `-32009` | `invalid_state_transition` | Illegal `TurnState` / `EffectState` transition |
| `-32010` | `unknown_effect_outcome` | Unsettled or `UnknownOutcome` effects blocking `turn/resume` or `VerifiedComplete` |
| `-32011` | `verification_failed` | `VerificationGate` rejected completion |
| `-32012` | `timeout` | Tool, command, approval, or HTTP request timed out |
| `-32013` | `cancelled` | Turn or operation interrupted/cancelled |
| `-32014` | `storage_failure` | Append-only JSONL read/write/lock IO error |
| `-32015` | `provider_failure` | Upstream LLM HTTP/SSE failure after retries |

---

## 9. JSON Schemas

Machine-readable JSON Schemas (Draft 2020-12) are generated from `hameo_protocol` (`--features schema`) into [`schemas/v1/`](../../schemas/v1/):

- `schemas/v1/rpc-frame.schema.json` — `RpcMessage` (`RpcRequest`, `RpcResponse`, `RpcNotification`, `RpcId`, `RpcErrorObject`)
- `schemas/v1/error-data.schema.json` — `WireErrorData` (`ErrorCode`, `FailureKind`)
- `schemas/v1/session-event.schema.json` — `WireSessionEventNotification`, `WireSessionEvent`, `WireSessionEventPayload`
- `schemas/v1/methods.schema.json` — Complete catalog of all 14 protocol v1 method/notification/server-request payloads

Regenerate or verify synchronization with:

```sh
cargo run -p xtask -- schemas --generate
cargo run -p xtask -- schemas --check
```
