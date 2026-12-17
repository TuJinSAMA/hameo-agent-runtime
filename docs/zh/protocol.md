# Hameo Stdio JSON-RPC 协议 v1 规范

[English Version](../en/protocol.md)

- **协议版本**：`1.0`（`protocol_version = "1.0"`）
- **契约范围**：v0.1.0 及所有 `0.1.x` 补丁版本
- **JSON Schema**：[`schemas/v1/`](../../schemas/v1/)
- **定义源码**：[`hameo-protocol`](../../crates/core/protocol/src/wire/v1/mod.rs)（`hameo_protocol::wire::v1`）

---

## 1. 概述与版本协商

Hameo 通过严格的 **Stdio JSON-RPC 2.0** 线缆边界，把进程内运行时（`hameo-core` 与各宿主 crate）与上层客户端（`hameo-cli`、第三方前端与未来多语言 SDK）完全解耦。

- **版本格式**：`protocol_version` 采用严格的 `<major>.<minor>` 无符号整数字符串（当前为 `"1.0"`）。
- **主版本协商**：不同主版本号不兼容。若客户端传入的 `protocol_version` 主版本号不等于 `1`，服务端拒绝 `runtime/initialize` 并返回 `-32003`（`unsupported_protocol_version`）。
- **次版本协商**：主版本号为 `1` 时，次版本增量向后兼容。服务端返回协商结果 `protocol_version = "1.<min(client_minor, server_minor)>"`（当前为 `"1.0"`）。
- **0.1.x 只增不破承诺**：
  - 在整个 `0.1.x` 周期内，协议 v1 只允许新增可选字段、新方法、新 `session/event` payload 类型、新 `delta_kind` 或新通知 `kind`；既有必填字段、方法语义与错误码保持稳定。
  - **客户端前向兼容要求**：客户端**必须**忽略 JSON 对象中的未知字段，以及未知的 `session/event` 通知 `kind`、未知的 `stream_delta` `delta_kind` 和未知的持久化事件 `payload.type`，绝不能因此报错退出。

---

## 2. 传输与帧格式

### 2.1 基于 Stdio 的 NDJSON

- **编码格式**：UTF-8 换行分隔 JSON（NDJSON）。每条 JSON-RPC 消息必须序列化为单行 JSON 对象，以 `\n` 结尾。
- **标准流严格隔离（P8）**：
  - **`stdout`（服务端 → 客户端）**：**只允许**输出 JSON-RPC 2.0 协议帧。即使开启 `trace` 级别日志，`stdout` 上的每一行非空输出也必须能解析为合法的 JSON-RPC 2.0 请求、响应或通知。
  - **`stderr`（服务端 → 宿主/日志）**：专用于输出运行日志、诊断追踪与启动报错。客户端不得把 `stderr` 当作协议帧解析。

### 2.2 双向通信与并发处理

- 通信双方可在同一条 stdio 通道上并发收发请求、响应和通知：
  - 客户端 → 服务端请求：`runtime/*`、`session/*`、`turn/*`、`effect/*`
  - 服务端 → 客户端通知：`session/event`
  - 服务端 → 客户端请求：`approval/request`、`input/request`
- 服务端并发处理入站请求：`turn/start` 与 `turn/resume` 收到后立即返回 `{ session_id, turn_id }`，运行中的 turn 绝不能阻塞 `turn/interrupt` 或 `turn/steer`。

### 2.3 JSON-RPC 2.0 严格帧校验

- **协议标记**：每帧必须包含 `"jsonrpc": "2.0"`。
- **请求 ID**：请求帧的 `id` 必须为 JSON 字符串或 64 位有符号整数（`RpcId`）。若客户端请求携带 `"id": null`，服务端视为非法请求并返回 `-32600` 与 `"id": null`。
- **无法确定 `id` 时显式返回 `"id": null`**：当出现 JSON 语法错误（`-32700`）、批量数组或无法提取合法 `id` 的非法请求（`-32600`）时，响应帧**必须**显式包含 `"id": null`（严禁填 `0` 或省略）。
- **不支持批量请求**：收到 JSON 数组（`[...]`）时一律以 `-32600` 和 `"id": null` 拒绝。
- **成功响应均为 JSON 对象**：v1 中所有成功响应的 `result` 统一返回 JSON 对象 `{ ... }`，不使用裸 `null`。

---

## 3. 连接生命周期

```mermaid
sequenceDiagram
  participant C as 客户端 (CLI / SDK)
  participant S as hameo-server
  C->>S: runtime/initialize (protocol_version: "1.0")
  S-->>C: InitializeResult (capabilities)
  C->>S: session/create 或 session/load
  S-->>C: SessionCreateResult / SessionLoadResult
  C->>S: turn/start
  S-->>C: TurnStartResult { session_id, turn_id }
  S-->>C: session/event (persisted / stream_delta / ...)
  S->>C: approval/request
  C-->>S: WireApprovalDecision
  S-->>C: session/event (persisted: turn_ended)
```

### 3.1 强制握手（`runtime/initialize`）

- `runtime/initialize` **必须**是连接建立后的第一个请求。
- 在 `runtime/initialize` 成功完成前调用**任何**其他方法（包含 `runtime/ping`），一律返回 `-32002`（`not_initialized`）。
- 已初始化的连接上重复调用 `runtime/initialize` 返回 `-32005`（`conflict`）。

### 3.2 断开连接与 Stdin EOF 语义（P9）

当客户端关闭 `stdin`（读到 EOF）或异常断开时：

1. 所有挂起的 `approval/request` 一律按**拒绝**（fail-closed）处理，并写入审计日志。
2. 所有挂起的 `input/request` 一律按**取消**处理。
3. 所有运行中的 turn 被取消并收敛至 `Interrupted`（若外部 Effect 已发出且未能及时收敛，则记录为 `UnknownOutcome`）。
4. 所有运行中 Effect 与 turn 终态事件保证落盘完成。
5. 服务端在 **5 秒内**以退出码 `0` 退出。

---

## 4. 客户端 → 服务端方法

### 4.1 `runtime/initialize`

完成握手、协议版本协商与双方能力交换。

- **参数**：
  - `client`：`{ name: string, version: string }`（必填）
  - `protocol_version`：`string`（必填，如 `"1.0"`）
  - `capabilities`：可选 `{ supports_approval_requests?: bool, supports_input_requests?: bool, supports_stream_deltas?: bool }`
- **结果**：
  - `server`：`{ name: string, version: string }`
  - `protocol_version`：`string`（协商版本，如 `"1.0"`）
  - `capabilities`：`{ protocol_families: string[], transports: string[], supports_approval_modes: ApprovalMode[], supports_steer: bool, supports_reconcile: bool, supports_resume: bool, supports_session_replay: bool, verification_first: bool, effect_first: bool }`
- **错误**：`-32602`（参数格式非法）、`-32001`（`invalid_input`）、`-32003`（`unsupported_protocol_version`）、`-32005`（重复初始化 `conflict`）。

示例：

```json
{"jsonrpc":"2.0","id":1,"method":"runtime/initialize","params":{"client":{"name":"hameo-cli","version":"0.1.0"},"protocol_version":"1.0","capabilities":{"supports_approval_requests":true,"supports_input_requests":true,"supports_stream_deltas":true}}}
{"jsonrpc":"2.0","id":1,"result":{"server":{"name":"hameo-server","version":"0.1.0"},"protocol_version":"1.0","capabilities":{"protocol_families":["openai_responses","openai_chat_completions","anthropic_messages"],"transports":["stdio"],"supports_approval_modes":["read_only","ask","auto_edit","full_auto"],"supports_steer":true,"supports_reconcile":true,"supports_resume":true,"supports_session_replay":true,"verification_first":true,"effect_first":true}}}
```

### 4.2 `runtime/ping`

初始化完成后的存活性探活。

- **参数**：`{}`（未知可选字段会被忽略）
- **结果**：`{ status: "ok", protocol_version: string, server_version: string }`
- **错误**：未初始化时调用返回 `-32002`（`not_initialized`）。

示例：

```json
{"jsonrpc":"2.0","id":2,"method":"runtime/ping","params":{}}
{"jsonrpc":"2.0","id":2,"result":{"status":"ok","protocol_version":"1.0","server_version":"0.1.0"}}
```

### 4.3 `session/create`

创建并持久化一个新会话。

- **参数**：`{ session_id?: SessionId, title?: string, approval_mode?: ApprovalMode }`
- **结果**：`{ session_id: SessionId, created_at_ms: uint64, approval_mode: ApprovalMode }`
- **错误**：`-32002`（`not_initialized`）、`-32001`（`invalid_input`）、`-32005`（显式指定的 `session_id` 已存在 `conflict`）、`-32014`（`storage_failure`）。

示例：

```json
{"jsonrpc":"2.0","id":3,"method":"session/create","params":{"title":"修复不稳定测试","approval_mode":"ask"}}
{"jsonrpc":"2.0","id":3,"result":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","created_at_ms":1765180800000,"approval_mode":"ask"}}
```

### 4.4 `session/list`

列举持久化会话摘要及其累计 token 用量。

- **参数**：`{ limit?: uint32 }`
- **结果**：`{ sessions: WireSessionSummary[] }`，其中每条摘要含 `{ session_id, title?, created_at_ms, updated_at_ms, event_count, turn_count, last_turn_state?, usage: { input_tokens, output_tokens, cached_input_tokens? } }`。
- **错误**：`-32002`（`not_initialized`）、`-32014`（`storage_failure`）。

示例：

```json
{"jsonrpc":"2.0","id":4,"method":"session/list","params":{"limit":20}}
{"jsonrpc":"2.0","id":4,"result":{"sessions":[{"session_id":"01939e1f-9a10-7b20-8100-000000000001","title":"修复不稳定测试","created_at_ms":1765180800000,"updated_at_ms":1765180815000,"event_count":14,"turn_count":1,"last_turn_state":"verified_complete","usage":{"input_tokens":420,"output_tokens":130,"cached_input_tokens":64}}]}}
```

### 4.5 `session/load`

从持久化存储恢复既有会话（用于服务端重启恢复或交互模式 `/resume`）。

- **参数**：`{ session_id: SessionId, from_seq?: EventSeq }`
  - 当传入 `from_seq` 时，服务端在返回响应结果**之前**，先按 `seq` 严格递增补发 `seq >= from_seq` 区间内的持久化 `session/event`（`kind: "persisted"`）通知。
- **结果**：`{ session: WireSessionSummary, head_seq?: EventSeq, replayed_count: uint64, active_turn_id?: TurnId, unsettled_effects?: WireUnsettledEffectSummary[] }`
  - `WireUnsettledEffectSummary` 包含 `{ turn_id, effect_id, call_id, tool_name, state, declaration }`。
- **错误**：`-32002`（`not_initialized`）、`-32004`（`not_found`）、`-32006`（被其他 server 进程持锁 `session_locked`）、`-32014`（`storage_failure`）。
- **崩溃恢复**：若上一个 server 进程停止时会话最近的 turn 仍处于 `Idle`、`Running` 或 `Verifying`（或处于 `VerificationFailed` 且没有 `turn_ended`），`session/load` 会在应答前先行关闭该搁浅的 turn。恢复过程不执行任何操作：仍处于 `Prepared` 的 Effect 从未执行，转为 `Cancelled`；中断 step 中既没有结果、也没有已派发 Effect 的工具调用，会补一条说明"未执行"的错误结果。随后，若仍有 `Dispatched` 或 `UnknownOutcome` 的 Effect，turn 收敛为 `AwaitingReconcile`；若停在验证修复途中，收敛为 `Failed`；否则收敛为 `Interrupted`。这些恢复都会像正常流转一样持久化 `turn_state_changed` 与 `turn_ended` 事件（因此 `from_seq` 补发会包含这些恢复事件）。处于 `Dispatched` 的搁浅 Effect **不会被重新执行**，留待 `turn/reconcile` 处理。`turn/start`、`turn/reconcile`、`effect/resolve` 与 `turn/resume` 在执行前也会隐式执行同样的恢复，因此崩溃后客户端始终可以按照 §5 的流程继续。

示例：

```json
{"jsonrpc":"2.0","id":5,"method":"session/load","params":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","from_seq":0}}
{"jsonrpc":"2.0","id":5,"result":{"session":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","created_at_ms":1765180800000,"updated_at_ms":1765180815000,"event_count":14,"turn_count":1,"last_turn_state":"verified_complete","usage":{"input_tokens":420,"output_tokens":130}},"head_seq":13,"replayed_count":14}}
```

### 4.6 `turn/start`

在指定会话上启动新一轮 turn 并立即返回；执行进展与终态通过 `session/event` 通知推送。

- **参数**：`{ session_id: SessionId, turn_id?: TurnId, input: WireContentPart[], approval_mode?: ApprovalMode, model_override?: { provider_id?, model?, reasoning_effort? } }`
- **结果**：`{ session_id: SessionId, turn_id: TurnId }`
- **错误**：`-32002`（`not_initialized`）、`-32001`（`invalid_input`）、`-32004`（`not_found`）、`-32005`（同会话已有运行中 turn `conflict`）、`-32006`（`session_locked`）、`-32010`（存在未收敛 Effect 阻断启动 `unknown_effect_outcome`）。

示例：

```json
{"jsonrpc":"2.0","id":6,"method":"turn/start","params":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","input":[{"kind":"text","text":"读取 README.md 并总结。"}]}}
{"jsonrpc":"2.0","id":6,"result":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","turn_id":"01939e1f-9b00-7000-8000-000000000002"}}
```

### 4.7 `turn/interrupt`

请求取消运行中的 turn。不得被正在执行的 `turn/start` 阻塞。

- **参数**：`{ session_id: SessionId, turn_id: TurnId, reason?: string }`
- **结果**：`{ session_id: SessionId, turn_id: TurnId, accepted: bool }`
- **错误**：`-32002`（`not_initialized`）、`-32004`（`not_found`）。

示例：

```json
{"jsonrpc":"2.0","id":7,"method":"turn/interrupt","params":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","turn_id":"01939e1f-9b00-7000-8000-000000000002","reason":"sigint"}}
{"jsonrpc":"2.0","id":7,"result":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","turn_id":"01939e1f-9b00-7000-8000-000000000002","accepted":true}}
```

### 4.8 `turn/steer`

向运行中的 turn 提交插话消息，在下一个 step 边界注入模型上下文（以 `user_input` 且 `source: "steer"` 落盘）。

- **参数**：`{ session_id: SessionId, turn_id: TurnId, input: WireContentPart[] }`
- **结果**：`{ session_id: SessionId, turn_id: TurnId, accepted: bool }`
- **错误**：`-32002`（`not_initialized`）、`-32001`（`invalid_input`）、`-32004`（`not_found`）、`-32009`（turn 非 `Running` 状态 `invalid_state_transition`）。

示例：

```json
{"jsonrpc":"2.0","id":8,"method":"turn/steer","params":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","turn_id":"01939e1f-9b00-7000-8000-000000000002","input":[{"kind":"text","text":"请顺便检查单元测试。"}]}}
{"jsonrpc":"2.0","id":8,"result":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","turn_id":"01939e1f-9b00-7000-8000-000000000002","accepted":true}}
```

### 4.9 `turn/reconcile`

对处于 `AwaitingReconcile` 或 `Interrupted` 状态的 turn 执行只读状态对账（绝不重新执行工具本身）。

- **参数**：`{ session_id: SessionId, turn_id: TurnId }`
- **结果**：`{ session_id: SessionId, turn_id: TurnId, items: WireReconcileItem[], all_settled: bool }`，其中 `WireReconcileItem` 包含 `{ effect_id, call_id, outcome: ReconcileOutcome, resulting_state: EffectState }`。
- **错误**：`-32002`（`not_initialized`）、`-32004`（`not_found`）、`-32009`（`invalid_state_transition`）。

示例：

```json
{"jsonrpc":"2.0","id":9,"method":"turn/reconcile","params":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","turn_id":"01939e1f-9b00-7000-8000-000000000002"}}
{"jsonrpc":"2.0","id":9,"result":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","turn_id":"01939e1f-9b00-7000-8000-000000000002","items":[{"effect_id":"eff-1","call_id":"call-1","outcome":{"kind":"requires_manual_review","evidence":"server crashed while dispatched"},"resulting_state":"unknown_outcome"}],"all_settled":false}}
```

### 4.10 `effect/resolve`

为对账后仍未收敛的 Effect 提交人工裁决（`confirmed_succeeded`、`confirmed_not_applied` 或 `requires_manual_review`）。若目标 Effect 已收敛则保持幂等。

- **参数**：`{ session_id: SessionId, turn_id: TurnId, effect_id: EffectId, outcome: { kind: "confirmed_succeeded", summary } | { kind: "confirmed_not_applied", reason } | { kind: "requires_manual_review", evidence } }`
- **结果**：`{ session_id: SessionId, turn_id: TurnId, effect_id: EffectId, resulting_state: EffectState, all_settled: bool }`
- **错误**：`-32002`（`not_initialized`）、`-32004`（`not_found`）、`-32009`（`invalid_state_transition`）。

示例：

```json
{"jsonrpc":"2.0","id":10,"method":"effect/resolve","params":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","turn_id":"01939e1f-9b00-7000-8000-000000000002","effect_id":"eff-1","outcome":{"kind":"confirmed_succeeded","summary":"外部 webhook 已确认送达"}}}
{"jsonrpc":"2.0","id":10,"result":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","turn_id":"01939e1f-9b00-7000-8000-000000000002","effect_id":"eff-1","resulting_state":"succeeded","all_settled":true}}
```

### 4.11 `turn/resume`

在全部未结 Effect 均已收敛后，显式恢复处于 `AwaitingReconcile` 状态的 turn（与核心 `resume_turn` 一一对应）。

- **参数**：`{ session_id: SessionId, turn_id: TurnId, approval_mode?: ApprovalMode, model_override?: WireModelOverride }`
- **结果**：`{ session_id: SessionId, turn_id: TurnId }`（立即返回；后续步进与 `turn_ended` 通过 `session/event` 推送）
- **错误**：`-32002`（`not_initialized`）、`-32004`（`not_found`）、`-32009`（turn 非 `AwaitingReconcile` 状态 `invalid_state_transition`）、`-32010`（仍有未收敛 Effect 阻断恢复 `unknown_effect_outcome`）。

示例：

```json
{"jsonrpc":"2.0","id":11,"method":"turn/resume","params":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","turn_id":"01939e1f-9b00-7000-8000-000000000002"}}
{"jsonrpc":"2.0","id":11,"result":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","turn_id":"01939e1f-9b00-7000-8000-000000000002"}}
```

---

## 5. 对账与续跑流程（P0 Effect-First）

处于 `Dispatched` 或 `UnknownOutcome` 状态的 `NonIdempotentExternal` Effect **严禁自动重放**。发生超时、中断或进程崩溃重启后，按以下固定顺序恢复：

1. 调用 `session/load` 加载历史并获取 `active_turn_id` 与 `unsettled_effects`（必要时通过 `from_seq` 补发事件）。
2. 对暂停的 `turn_id` 调用 `turn/reconcile` 探测只读对账状态（若所有 Effect 自动收敛，返回 `all_settled: true`）。
3. 若仍有处于 `unknown_outcome` 的 Effect，向用户展示证据并调用 `effect/resolve` 提交 `confirmed_succeeded` 或 `confirmed_not_applied`。
4. 确认 `all_settled == true` 后，显式调用 `turn/resume` 从 `AwaitingReconcile -> Running` 继续执行并经由 `VerificationGate` 收敛至 `VerifiedComplete`。

---

## 6. 服务端 → 客户端通知：`session/event`

所有 turn 进展、历史补发事件与流式输出增量均通过 `session/event` 推送，由 `"kind"` 字段区分：

### 6.1 `session/event` 三种载荷类型

| `kind` | 是否落盘 | 字段 | 用途 |
|---|---|---|---|
| `persisted` | 是 | `session_id`, `event: WireSessionEvent` | 与 JSONL 日志 1:1 对应的持久化事件，`seq` 严格递增无间隔 |
| `stream_delta` | 否 | `session_id`, `turn_id`, `step_id`, `delta: WireStreamDelta` | 临时流式增量（`delta_kind`: `text`、`reasoning`、`refusal`、`tool_call`） |
| `stream_invalidated` | 否 | `session_id`, `turn_id`, `step_id`, `attempt`, `reason` | 重试前作废信号，通知客户端丢弃当前 `step_id` 尚未落盘的增量 |

### 6.2 `WireSessionEvent` 包络格式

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

- `visibility` 取值：`"model_eligible"` | `"audit_only"` | `"redacted_evidence"`。
- 客户端消费持久化事件时，遇到未知的 `payload.type`（以及未知的 `kind` / `delta_kind`）**必须**忽略而不报错。

### 6.3 持久化事件载荷目录（23 种标准 `type`）

| `type` | 关键字段 |
|---|---|
| `session_created` | `session_id` |
| `turn_started` | `turn_id` |
| `turn_state_changed` | `turn_id`, `from`, `to`, `reason` |
| `turn_ended` | `turn_id`, `final_state`, `reason`, `terminal?`, `steps_executed?`, `verification_attempts?`, `usage?` |
| `step_started` | `turn_id`, `step_id`, `step_index` |
| `step_ended` | `turn_id`, `step_id`, `step_index` |
| `user_input` | `message`, `turn_id?`, `source?`（`"initial"` \| `"steer"`） |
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
| `instruction_loaded` | `source_kind`（`"system_prompt"` \| `"project_file"` \| `"environment"`）, `source_locator`, `digest`, `content`, `order_index` |
| `approval_requested` | `turn_id`, `step_id`, `call_id`, `tool_name`, `summary`, `effect`, `approval_mode` |
| `approval_decided` | `turn_id`, `step_id`, `call_id`, `tool_name`, `decision`, `source` |
| `context_compacted` | `turn_id?`, `replaced_from_seq`, `replaced_to_seq`, `summary_source`, `summary_text`, `estimated_tokens_before?`, `estimated_tokens_after?` |
| `provider_retry` | `turn_id`, `step_id`, `attempt`, `max_attempts`, `delay_ms`, `retry_after_ms?`, `status_code?`, `reason`, `invalidated_stream` |

### 6.4 `WireTurnTerminal` 与参考 CLI 退出码对照

| `terminal.kind` | 关键字段 | 退出码 |
|---|---|---|
| `verified_complete` | `message?` | `0` |
| `failed` | `reason`, `error?` | `1` |
| `verification_failed` | `summary`, `findings?` | `3` |
| `awaiting_reconcile` | `unsettled_effect_ids` | `4` |
| `max_steps_reached` | `steps_executed` | `5` |
| `interrupted` | `reason` | `130` |

---

## 7. 服务端 → 客户端请求

### 7.1 `approval/request`

当工具调用在当前审批模式下需要人工裁决时由服务端发起：

| 模式 | `read_only` | `idempotent_write` | `non_idempotent_external` |
|---|---|---|---|
| `read_only` | 允许 | 拒绝（不询问） | 拒绝（不询问） |
| `ask` | 允许 | 询问 | 询问 |
| `auto_edit` | 允许 | 工作区内允许 | 询问 |
| `full_auto` | 允许 | 允许 | 允许 |

任何模式（含 `full_auto`）与任何已授予权限都**绝不能**绕过 Monotonic Guards 和 OS 沙箱。“本会话允许”与“按范围允许”仅保存在服务端内存中，server 重启后**不恢复**。

- **参数**：`{ session_id, turn_id, step_id, call_id, tool_name, summary, effect: EffectDeclaration, suggested_scope?: WireApprovalScope, timeout_ms?: uint64 }`
  - `WireApprovalScope`：`{ tool_name, path_prefix?, command_prefix? }`
- **结果**（`WireApprovalDecision`）：
  - `{ "decision": "allow_once" }`
  - `{ "decision": "allow_session" }`
  - `{ "decision": "allow_scope", "scope": { "tool_name": "...", "path_prefix"?: "...", "command_prefix"?: "..." } }`
  - `{ "decision": "deny", "reason"?: "..." }`
- **Fail-Closed 原则**：无应答、畸形响应、JSON-RPC 错误响应、超时或客户端断开连接，一律视为 `deny`。

示例：

```json
{"jsonrpc":"2.0","id":"srv-1","method":"approval/request","params":{"session_id":"01939e1f-9a10-7b20-8100-000000000001","turn_id":"01939e1f-9b00-7000-8000-000000000002","step_id":"step-1","call_id":"call-1","tool_name":"write_file","summary":"写入 src/lib.rs","effect":{"effect_class":"idempotent_write","resource_scope":"workspace://src/lib.rs","requires_idempotency_key":false},"suggested_scope":{"tool_name":"write_file","path_prefix":"src/"},"timeout_ms":30000}}
{"jsonrpc":"2.0","id":"srv-1","result":{"decision":"allow_scope","scope":{"tool_name":"write_file","path_prefix":"src/"}}}
```

### 7.2 `input/request`

在 turn 执行期间向客户端请求补充用户输入。

- **参数**：`{ session_id, turn_id, step_id?, request_id, prompt, choices?, sensitive?, timeout_ms? }`
- **结果**：`{ "status": "submitted", "value": "..." }` 或 `{ "status": "cancelled", "reason"?: "..." }`
- **Fail-Closed 原则**：超时、畸形响应、JSON-RPC 错误或断连一律视为 `cancelled`。

---

## 8. 错误码映射表

### 8.1 JSON-RPC 2.0 标准协议错误码

| JSON-RPC `code` | 含义 | `id` |
|---|---|---|
| `-32700` | 解析错误（非法 JSON 语法） | `null` |
| `-32600` | 非法请求（批量数组、缺失或错误的 `jsonrpc`、非法或 `null` 请求 `id`、非对象帧） | 提取到合法 `id` 则保留，否则 `null` |
| `-32601` | 方法不存在 | 请求 `id` |
| `-32602` | 参数无效 | 请求 `id` |
| `-32603` | JSON-RPC 传输或序列化内部错误 | 请求 `id`（或 `null`） |

### 8.2 应用层错误码（`-32000..-32015`）

所有应用层错误均在 `error.data` 中携带结构化信息：

```json
{
  "code": "not_initialized",
  "kind": "invalid_input",
  "details": { "method": "session/create" }
}
```

| JSON-RPC `code` | `error.data.code`（`ErrorCode`） | 典型触发场景 |
|---|---|---|
| `-32000` | `internal` | 未分类运行时内部错误 |
| `-32001` | `invalid_input` | 配置/入参校验失败、版本格式非法、路径越界 |
| `-32002` | `not_initialized` | 在 `runtime/initialize` 成功前调用任何方法（含 `runtime/ping`） |
| `-32003` | `unsupported_protocol_version` | 握手 `protocol_version` 主版本不为 `1` |
| `-32004` | `not_found` | `session_id`、`turn_id` 或 `effect_id` 不存在 |
| `-32005` | `conflict` | 重复初始化、会话已有运行中 turn 或幂等键冲突 |
| `-32006` | `session_locked` | 跨进程排他写锁已被另一 server 进程持有 |
| `-32007` | `policy_denied` | 被 Monotonic Guard、OS 沙箱、`read_only` 模式或 SSRF 防护拒绝 |
| `-32008` | `approval_required` | 人工审批拒绝或 fail-closed 拒绝 |
| `-32009` | `invalid_state_transition` | 非法 `TurnState` 或 `EffectState` 状态转换 |
| `-32010` | `unknown_effect_outcome` | 存在未收敛或 `UnknownOutcome` Effect 阻断恢复或完成 |
| `-32011` | `verification_failed` | `VerificationGate` 验证未通过 |
| `-32012` | `timeout` | 工具、命令、审批或网络请求超时 |
| `-32013` | `cancelled` | turn 或操作被取消/中断 |
| `-32014` | `storage_failure` | Append-only JSONL 读写或加锁 IO 失败 |
| `-32015` | `provider_failure` | 模型 Provider 请求或流式读取在重试后仍失败 |

---

## 9. JSON Schema

机器可读的 JSON Schema（Draft 2020-12）由 `hameo-protocol`（`--features schema`）生成于 [`schemas/v1/`](../../schemas/v1/)：

- `schemas/v1/rpc-frame.schema.json` —— `RpcMessage`（`RpcRequest`、`RpcResponse`、`RpcNotification`、`RpcId`、`RpcErrorObject`）
- `schemas/v1/error-data.schema.json` —— `WireErrorData`（`ErrorCode`、`FailureKind`）
- `schemas/v1/session-event.schema.json` —— `WireSessionEventNotification`、`WireSessionEvent`、`WireSessionEventPayload`
- `schemas/v1/methods.schema.json` —— 全部 14 个协议 v1 方法/通知/服务端请求的载荷总览

重新生成与一致性检查命令：

```sh
cargo run -p xtask -- schemas --generate
cargo run -p xtask -- schemas --check
```
