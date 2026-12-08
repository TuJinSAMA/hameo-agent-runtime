# v0.1.0 · M1 协议 v1 契约与测试框架执行清单

> 本清单是 [v0.1.0 发布标准](release-standard.md) 中 **里程碑 M1（协议 v1：DTO、Schema、协议文档、一致性测试框架）** 的执行明细，覆盖门禁 **P1–P6 的设计与文档、P5 Schema 生成与同步检查、P7 一致性测试框架**，以及 [ADR-0015](../../adr/0015-in-repo-reference-cli-over-stdio-json-rpc.md) 决定 4、6、7 的机械化边界。
>
> **阶段验收边界说明**：
> - **M1 结束（本清单完成）**：完成**阶段性契约与脚手架验收**——`M1-01`～`M1-09` 全部勾选、§5 全部命令与双平台 CI 全绿，P5（Schema 生成与同步检查）、P6（双语协议文档定稿）及 P7 框架自测达成。
> - **M2 结束（正式门禁验收）**：在 M2 完成 B1–B9 Runtime 能力与 `hameo-server` 异步双向协议实现后，跑通真实 `hameo-server` 进程的 `conformance` 套件，届时对 **B1–B9 与 P1–P9 一起做正式门禁验收**并填写 `acceptance-record.md`。
>
> 相关决策：[ADR-0001](../../adr/0001-core-host-separation-and-foundations.md)、[ADR-0015](../../adr/0015-in-repo-reference-cli-over-stdio-json-rpc.md)、[M0 编译与工程健康修复清单](todo-build-fixes.md)。

## 0. 使用方法

- 每个条目（`M1-01`～`M1-09`）均明确列出 **位置**、**设计要点**、**实施内容** 与 **验收**。
- 实施过程中若需改动「位置」以外的文件，须先更新本清单或新增条目再改代码；条目编号固定、不复用，新发现的问题从 `M1-10` 起顺序递增。
- 勾选复选框表示「已实现且验收命令已通过」，并同步在 §6 验收记录表中填写日期、提交号和输出摘要。
- 标注 `TODO: verify` 的外部假设（如 `schemars` 的精确版本、MSRV 1.89 兼容性与无被撤回传递依赖）尚未实测，实施到对应条目时必须先通过命令验证。
- **文档注解约束**：`hameo-protocol` 中所有新增公开类型、枚举、函数和模块必须附带规范 rustdoc 注释（注意 D3 豁免结构体字段和枚举变体，但公开模块/结构体/枚举/Trait/函数/方法不可遗漏），确保 A3（`RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps`）与 D3 检查持续保持零警告。

## 1. 基线与核心设计决策

### 基线现状（2026-12-08，M0 完成后：`13c77a2` / `66103cc`）

M0（BF-01～BF-17）已在 macOS arm64、Ubuntu x86_64 与 MSRV 1.89 上全绿通过。与 M1 相关的代码现状如下：

1. **JSON-RPC 基础帧类型不完整**：`crates/core/protocol/src/rpc.rs:51-58` 中 `RpcResponse.id` 为非空 `RpcId`，无法表达 JSON-RPC 2.0 要求的 `id: null` 错误响应；同时缺少表示双向通信联合帧的 `RpcMessage` 与严格的 NDJSON 行解析（拒绝批量请求、校验 `jsonrpc: "2.0"` 等）。
2. **错误码缺少协议握手与会话锁映射**：`crates/core/protocol/src/error.rs:9-23` 中的 `ErrorCode` 目前只有 13 个变体，尚未定义握手/版本协商/会话写锁错误码，也未建立应用错误码 `-32000..-32099` 的统一映射表。
3. **线缆 DTO 与内部类型未分层**：`hameo-protocol` 尚未建立 `wire::v1` 版本化模块（ADR-0015 决定 4），`hameo-server`（`crates/host/server/src/router.rs:42`、`:49`）仅路由 `runtime/ping` 与 `runtime/capabilities`，`StdioTransport`（`crates/host/server/src/transport/stdio.rs:26-59`）为同步一问一答并在错误响应时以 `RpcId::Number(0)` 代替 `null`。
4. **Schema、文档与测试脚手架缺失**：`schemas/` 目录只有占位 `schemas/README.md`；`crates/apps/` 尚未建立；`docs/en/protocol.md` 与 `docs/zh/protocol.md` 尚未撰写；`xtask/src/main.rs` 尚未校验 `crates/apps/` 边界规则与 Schema 同步。

### 核心设计决策（实施前冻结）

#### D-M1-1：P1 帧格式、双向联合体与 `id: null` 语义

- **ID 规则**：`RpcId` 保持 `String(String) | Number(i64)`，请求帧（`RpcRequest`）必须提供非空 `id`（若客户端发来 `id: null` 作为请求，视为非法请求并回传 `-32600`）。
- **响应 `id` 必现且可为 `null`**：将 `RpcResponse.id` 改为 `Option<RpcId>`，且**禁止**使用 `skip_serializing_if`——当 `id` 为 `None` 时必须显式序列化为 `"id":null`，严格遵守 JSON-RPC 2.0 规范。
- **双向帧联合体与 `result` 规范**：新增 `RpcMessage` 枚举（`Request(RpcRequest)` / `Response(RpcResponse)` / `Notification(RpcNotification)`）和 `parse_ndjson_line(line: &str)` 严格解析器：
  - 非法 JSON → `-32700`（Parse error），`id: null`；
  - 顶层为 JSON 数组（批量请求）、非对象、缺少/错误的 `"jsonrpc": "2.0"`、或 `id` 类型非法 → `-32600`（Invalid Request）；若能从原始 JSON 对象提取合法 `id`（字符串或整数）则原样回填，否则 `id: null`。
  - v1 所有方法成功响应的 `result` 一律采用 JSON 对象 `{ ... }`（不返回裸 `null`），避免 `Option<Value>` 在序列化层面混淆“成功且无返回值”与错误响应。

#### D-M1-2：P2 握手、版本协商与初始化前置约束

- **版本格式**：`protocol_version` 采用 `"<major>.<minor>"` 字符串，v1 初版为 `"1.0"`。
- **版本协商规则**：客户端发送 `runtime/initialize { client: { name, version }, protocol_version }`。若解析出的 `major != 1`，服务端拒绝握手并返回 `-32003`（`unsupported_protocol_version`）；若 `major == 1`，服务端接受连接并在结果中返回 `protocol_version = "1.<min(client_minor, server_minor)>"`（0.1.x 期间服务器为 `"1.0"`）与服务端 `server`、`capabilities`。
- **严格初始化前置约束**：严格按 [release-standard.md](release-standard.md) P2“在它之前调用其他方法一律返回约定的错误码”执行——在 `runtime/initialize` 成功前收到**任何**其他方法（含 `runtime/ping`）一律返回 `-32002`（`not_initialized`）；已初始化后重复调用 `runtime/initialize` 返回 `-32005`（`conflict`）。

#### D-M1-3：P3 最小方法集、统一事件载荷与对账续跑（`turn/resume`）

- **客户端 → 服务端请求（11 个）**：
  1. `runtime/initialize`：握手、版本协商与能力声明（P2）。
  2. `runtime/ping`：探活与契约版本回显。
  3. `session/create`：创建新会话，可选传入会话配置覆盖（审批模式、工作目录、模型/指令配置引用等），返回 `{ session_id, created_at_ms }`。
  4. `session/list`：列举持久化会话摘要，含 `session_id`、标题/状态、最近更新时间、`event_count` 与**会话汇总 token 用量 `usage`**（支撑 B5）。
  5. `session/load`：加载既有会话历史；可选 `from_seq`（包含该 `seq` 起补发）：服务端先按 `seq` 严格递增发送对应区间内的持久化 `session/event` 通知，再返回会话元数据、`head_seq`、`replayed_count`、当前未结 Effect 与累计 `usage`（支撑 B2、B6、C4 `/resume`）。
  6. `turn/start`：启动新 turn（传入 `session_id`、用户消息 `input`、可选 `turn_id` 与覆盖参数），**立即返回** `{ session_id, turn_id }`，后续进展与终态通过 `session/event` 通知推送。
  7. `turn/interrupt`：请求取消指定运行中的 turn，返回 `{ session_id, turn_id, accepted }`。
  8. `turn/steer`：向运行中的 turn 在下一个 step 边界注入插话内容（`B6`、`S11`），返回 `{ session_id, turn_id, accepted }`。
  9. `turn/reconcile`：对 `AwaitingReconcile` 或 `Interrupted` 状态的 turn 触发自动对账（对应 `crates/core/engine/src/loop_driver.rs:369` `reconcile_turn`），返回每个待对账 Effect 的状态与 `all_settled`。
  10. `effect/resolve`：对账后仍需人工裁决的 Effect 显式提交裁决（对应 `loop_driver.rs:477` `resolve_effect_manually`，`confirmed_succeeded` / `confirmed_not_applied` / `requires_manual_review`），返回 `{ effect_id, state }`。
  11. **`turn/resume`**：显式对应 `AgentRuntime::resume_turn`（`loop_driver.rs:577`）。当 `turn/reconcile` 与 `effect/resolve` 使目标 turn 的全部 Effect 收敛后，由客户端显式调用 `turn/resume` 恢复执行：若仍有未收敛 Effect 返回 `-32010`（`unknown_effect_outcome`）；若全部收敛则立即返回 `{ session_id, turn_id }` 并继续通过 `session/event` 推送事件直至终态 `TurnEnded`。不隐式在 `effect/resolve` 最后一个 Effect 时自动恢复，从而让客户端完全掌控多 Effect 裁决批次与 UI 提示节奏。
- **服务端 → 客户端通知（1 个：`session/event`）**：
  - 参数 `WireSessionEventNotification` 采用 `#[serde(tag = "kind", rename_all = "snake_case")]` 三分支联合体：
    - `persisted { session_id, event: WireSessionEvent }`：与持久化 JSONL 严格一致的事件包络（`seq`、`timestamp_ms`、`schema_version`、`visibility`、`ignorable`、`payload`），保证客户端与日志重放同源、按 `seq` 递增无间隔（B2）。
    - `stream_delta { session_id, turn_id, step_id, delta }`：临时流式增量（不落盘），显式标明 `turn_id` 与 `step_id`，`delta` 支持 `text`、`reasoning`、`refusal`、`tool_call`（B2）。
    - `stream_invalidated { session_id, turn_id, step_id, attempt, reason }`：临时流作废通知（不落盘），在 Provider 重试前发出，通知客户端丢弃当前 `step_id` 已渲染的未落盘增量（B5）。
- **服务端 → 客户端请求（2 个）**：
  - `approval/request`：携带 `session_id`、`turn_id`、`step_id`、`call_id`、`tool_name`、`summary`、`effect`、可选 `suggested_scope` 与 `timeout_ms`；响应为 `WireApprovalDecision` 4 选 1：`allow_once`、`allow_session`、`allow_scope { scope: { tool_name, path_prefix?, command_prefix? } }`、`deny { reason? }`（B3、C4）。超时、断连、无应答、错误响应或畸形响应均 fail-closed 视为 `deny`。
  - `input/request`：携带 `session_id`、`turn_id`、可选 `step_id`、`request_id`、`prompt`、可选 `choices`/`sensitive`/`timeout_ms`；响应为 `submitted { value }` 或 `cancelled { reason? }`（异常或断连一律视为 `cancelled`）。
- **`TurnEnded` 线缆载荷对齐**：
  - 内部 `TurnState` 不区分 `Failed` 与 `MaxStepsReached`（`crates/core/engine/src/turn.rs:33-40` 中的 `TurnTerminal` 才区分 6 种终态），而 `hameo-cli` 仅依赖 `hameo-protocol` 且 C3 必须把 6 种终态精确映射到退出码 `0 / 1 / 3 / 4 / 5 / 130`。
  - 因此 `WireSessionEventPayload::TurnEnded` 必须携带 `terminal: WireTurnTerminal`（6 种终态：`verified_complete`、`awaiting_reconcile`、`verification_failed`、`interrupted`、`failed`、`max_steps_reached`）、`steps_executed`、`verification_attempts`，以及可选的 turn 汇总 `usage: Option<WireTokenUsage>`（同时满足 B5 用量汇总与 C3 退出码契约）。

#### D-M1-4：P4 标准 JSON-RPC 错误码与 `-32000..-32015` 应用映射表

- **协议层标准错误码**：
  - `-32700`：Parse error（非法 JSON 帧，`id: null`）
  - `-32600`：Invalid Request（批量请求数组、非对象、非法 `jsonrpc` 或字段结构非法）
  - `-32601`：Method not found（未知方法名）
  - `-32602`：Invalid params（已知方法的 `params` 缺失或类型/语义反序列化失败）
  - `-32603`：Internal error（传输或序列化层不可恢复异常）
- **应用层错误码（`-32000`～`-32099`）**：
  在 `crates/core/protocol/src/error.rs`（`ErrorCode` 已有 `#[non_exhaustive]`）中新增 `NotInitialized`、`UnsupportedProtocolVersion`、`SessionLocked`（分别服务于 P2 握手拒绝与 B7 会话排他写锁），并在 `wire::v1` 中提供全覆盖确定性映射函数 `json_rpc_code_for(ErrorCode) -> i64`：

  | JSON-RPC code | `ErrorCode` (`snake_case`) | 典型触发场景 |
  |---|---|---|
  | `-32000` | `internal` | 未分类内部错误 |
  | `-32001` | `invalid_input` | 参数校验/路径越界/配置语义错误 |
  | `-32002` | `not_initialized` | `runtime/initialize` 完成前调用其他方法 |
  | `-32003` | `unsupported_protocol_version` | 握手主版本号不是 `1` |
  | `-32004` | `not_found` | `session_id` / `turn_id` / `effect_id` 不存在 |
  | `-32005` | `conflict` | 重复初始化、幂等键冲突或资源状态冲突 |
  | `-32006` | `session_locked` | B7 跨进程排他写锁被其他进程占用 |
  | `-32007` | `policy_denied` | Monotonic Guard / 沙箱 / 权限策略拒绝 |
  | `-32008` | `approval_required` | 需人工审批但审批被拒或 fail-closed |
  | `-32009` | `invalid_state_transition` | 非法状态机跳转（如未收敛即调用或非暂停态对账） |
  | `-32010` | `unknown_effect_outcome` | 存在 `UnknownOutcome` / 未收敛 Effect 阻断恢复 |
  | `-32011` | `verification_failed` | 验证门禁未通过 |
  | `-32012` | `timeout` | 工具/命令/外部请求超时 |
  | `-32013` | `cancelled` | turn 或请求被中断/取消 |
  | `-32014` | `storage_failure` | JSONL 会话日志读写/校验异常 |
  | `-32015` | `provider_failure` | 模型 Provider 请求或流式响应失败 |

  所有应用层错误响应的 `error.data` 均序列化为 `WireErrorData { code: ErrorCode, kind: FailureKind, #[serde(default, skip_serializing_if = "Option::is_none")] details: Option<Value> }`。

#### D-M1-5：P5/P6 线缆 DTO 隔离、前向兼容与 Schema 生成方案

- **线缆类型独立（ADR-0015 决定 4）**：在 `crates/core/protocol/src/wire/v1/` 定义全量 DTO，不直接复用 `hameo-session`、`hameo-llm` 或 `hameo-core` 内部结构（`hameo-protocol` 自身也只依赖 `serde` / `serde_json` / `thiserror` / `uuid`，不依赖其他 workspace crate）。
- **事件载荷完整覆盖与未知事件容忍（P6）**：
  - `WireSessionEventPayload` 覆盖当前 `crates/core/session/src/event.rs:64-190` 中的全部 18 种事件，以及 M2 门禁 B1/B3/B4/B5 需要的 5 种事件（`instruction_loaded`、`approval_requested`、`approval_decided`、`context_compacted`、`provider_retry`），共 23 个标准变体；
  - 对外加第 24 个前向兼容变体 `Unknown { event_type: String, raw: Value }`（自定义反序列化，当 `payload.type` 为未来版本新增事件名时反序列化为 `Unknown` 而不报错，满足 P6“客户端必须忽略未知事件类型”的验收要求）；
  - 所有线缆 DTO 结构体**严禁**标记 `#[serde(deny_unknown_fields)]`，确保新增可选字段时旧客户端自动忽略未知字段（P6）。
- **Schema 生成选型**：
  - 采用 `schemars v1.2.3`（Draft 2020-12，已实测兼容 `rust-version = "1.89"` 且在 `cargo package` 下无任何被撤回传递依赖）挂在 `hameo-protocol` 的可选 feature `schema = ["dep:schemars"]` 下（**默认不启用**，因此 `hameo-cli` 等普通下游编译完全不拉取 `schemars` 依赖）。
  - 在 `xtask` 中以 `hameo-protocol = { workspace = true, features = ["schema"] }` 依赖并新增 `schemas` 子命令：
    - `cargo run -p xtask -- schemas --generate`：生成规范化 JSON Schema（稳定键序、2 空格缩进、末尾换行）至 `schemas/v1/`：
      - `schemas/v1/rpc-frame.schema.json`
      - `schemas/v1/error-data.schema.json`
      - `schemas/v1/session-event.schema.json`
      - `schemas/v1/methods.schema.json`
    - `cargo run -p xtask -- schemas --check`：在内存中重新生成并与 `schemas/v1/` 逐文件精确比对，不一致则打印 diff 摘要并以非零退出码失败。

#### D-M1-6：P7 一致性测试框架（`hameo-e2e`）与 M0 门禁兼容策略

- **新增成员位置与依赖边界**：新增 `crates/apps/e2e`（包名 `hameo-e2e`，`publish = false`）。按 `Cargo.toml` 的 `unused_dependencies = "deny"` 规则，M1 阶段只在 `[dependencies]` / `[dev-dependencies]` 中加入框架自身实际使用到的 crate（如 `hameo-protocol`、`serde`、`serde_json`、`tokio`），断言类 crate（`hameo-session`、`hameo-storage`、`hameo-eval`）待 M2/M4 编写实际日志回放断言时再按实际使用加入。
- **三块核心基础设施**：
  1. `binary.rs`：按 ADR-0015 决定 6 查找 `hameo-server`（及后续 `hameo`）二进制，优先读取显式环境变量（如 `HAMEO_SERVER_BIN`、`HAMEO_CLI_BIN`），回退到当前测试可执行文件推导的 `target/{debug,release}` 目录；找不到或不可执行时**立即明确失败**，绝不静默跳过。
  2. `rpc_client.rs`：异步双向 NDJSON 测试客户端，同时抽象传输流，既可挂接真实子进程 stdio，也可挂接内存 `tokio::io::duplex`；读取端逐行解析并校验服务端 stdout 的每一行都是合法 JSON-RPC 2.0 帧（若出现非 JSON 行或日志混入直接报 P8 违规），并支持向客户端待处理的服务端请求（`approval/request` / `input/request`）注入 scripted 应答或模拟断连/超时。
  3. `mock_provider.rs`：基于 `tokio::net::TcpListener` 绑定 `127.0.0.1:0` 的脚本化 mock SSE HTTP 服务，支持按请求队列返回 OpenAI Responses、OpenAI Chat Completions、Anthropic Messages 三种协议族的 SSE 流、HTTP 429 + `Retry-After`、延迟 chunk 与可观测请求体记录。
- **M1 验收策略（不欺骗、不跳过）**：
  - M1 期间通过 `tokio::io::duplex` 与 `127.0.0.1:0` 回环测试对 `rpc_client`（双向并发、`id: null`、批量请求检测、stdout 污染拦截）和 `mock_provider`（三协议族 SSE、429 头、请求体记录）进行全面自测；
  - `cargo test --workspace` 在裸检出下不依赖提前手工构建 `hameo-server` 即可全绿；M2 实现 `hameo-server` 后再在 `tests/conformance.rs` 中落地真实进程一致性用例并通过 `cargo build -p hameo-server && cargo test -p hameo-e2e --test conformance` 验收。
- **M0 门禁兼容性**：
  - 在 `xtask/src/main.rs` 落实 ADR-0015 决定 7 的三条机械检查规则；
  - 同步更新 `.github/workflows/ci.yml:77`（以及文档中提及的打包验收命令）为 `cargo package --workspace --exclude xtask --exclude hameo-e2e`，避免新增 `publish = false` 包后被 `cargo package` 拒绝或错误检查。

---

## 2. 条目总览

| ID | 标题 | 对应门禁 / ADR |
|---|---|---|
| M1-01 | `hameo-protocol`：补齐 `RpcResponse.id: Option<RpcId>`、双向 `RpcMessage` 与严格 NDJSON 解析 | P1、P8 |
| M1-02 | `hameo-protocol`：扩展 `ErrorCode` 并建立 `-32000..-32015` 映射与 `WireErrorData` | P2、P4、B7 |
| M1-03 | `hameo-protocol`：新增 `wire::v1` 全量线缆 DTO 与前向兼容离线单测 | P1–P6、ADR-0015 |
| M1-04 | `hameo-protocol` + `xtask`：可选 `schema` 特性、生成 `schemas/v1/` 与 `xtask schemas --check` | P5 |
| M1-05 | `xtask`：落实 ADR-0015 决定 7 的 `crates/apps/` 边界与 `publish = false` 校验 | C1、ADR-0015 |
| M1-06 | `crates/apps/e2e`：搭建 `hameo-e2e` 测试框架与离线/回环自测 | P7、P8、ADR-0015 |
| M1-07 | 双语协议文档 `docs/en/protocol.md` 与 `docs/zh/protocol.md` 同步定稿 | P1–P6、P8–P9、D2 |
| M1-08 | `hameo-server` 最小签名适配（对齐 `RpcResponse.id: Option<RpcId>`） | A1、P1 |
| M1-09 | 接入 `justfile`、`schemas/README.md` 与 GitHub Actions CI 并全量复验 | A1–A7、P5 |

---

## 3. 条目明细

### M1-01：`hameo-protocol` 帧格式扩展与严格 NDJSON 解析

- [x] M1-01
- **位置**：`crates/core/protocol/src/rpc.rs`、`crates/core/protocol/src/lib.rs`
- **设计要点**：按 D-M1-1 改造 `RpcResponse.id` 为必须序列化为 `"id":null` 的 `Option<RpcId>`，提供双向帧联合体 `RpcMessage` 与严格符合 JSON-RPC 2.0 / NDJSON 约束的解析函数。
- **实施内容**：
  1. 在 `crates/core/protocol/src/rpc.rs` 中将 `RpcResponse.id` 改为 `pub id: Option<RpcId>`（**不加** `skip_serializing_if`），更新 `RpcResponse::ok(id: RpcId, result: Value)`（`id: Some(id)`）与 `RpcResponse::err(id: Option<RpcId>, code: i64, message: impl Into<String>, data: Option<Value>)`。
  2. 新增 `RpcMessage` 枚举（`Request(RpcRequest)`、`Response(RpcResponse)`、`Notification(RpcNotification)`）及 `RpcFrameParseError`（携带标准码 `-32700` / `-32600` 与 `Option<RpcId>`，可一键转为 `RpcResponse`）。
  3. 新增 `parse_ndjson_line(line: &str) -> Result<RpcMessage, RpcFrameParseError>`：
     - 拒绝批量请求数组（`Value::Array` → `-32600`, `id: None`）；
     - 拒绝非对象 JSON（→ `-32600`, `id: None`）；
     - 拒绝语法非法 JSON（→ `-32700`, `id: None`）；
     - 校验 `jsonrpc == "2.0"`、`method` 非空、区分含 `id` 的请求与无 `id` 的通知（注意：请求中显式传入 `"id": null` 视为非法 `RpcId` → `-32600`, `id: None`）；若对象含合法 `id` 但结构非法，错误保留该 `id`。
  4. 为所有新增公开符号补充完整 rustdoc，在 `crates/core/protocol/src/lib.rs` 导出新类型。
- **验收**：
  ```sh
  cargo test -p hameo-protocol --lib
  ```
  期望：单元测试覆盖 `"id":null` 序列化往返、批量请求 `[]` 返回 `-32600`、语法错误返回 `-32700` + `id: null`、合法 `id` 的错误请求保留原 `id`、双向 Request/Response/Notification 往返，全部通过。

### M1-02：扩展 `ErrorCode` 与 `-32000..-32015` 映射表

- [x] M1-02
- **位置**：`crates/core/protocol/src/error.rs`、`crates/core/protocol/src/wire/v1/error.rs`（或 `wire/v1/mod.rs`）
- **设计要点**：按 D-M1-4 补全跨协议与生命周期必需的 `ErrorCode` 变体，建立从 `ErrorCode` / `ProtocolError` 到 JSON-RPC `-32000..-32015` 与 `WireErrorData` 的确定性单射。
- **实施内容**：
  1. 在 `crates/core/protocol/src/error.rs` 的 `ErrorCode` 中新增：`NotInitialized`、`UnsupportedProtocolVersion`、`SessionLocked`。
  2. 核查工作区内所有 `match ErrorCode` 的调用点（目前 `crates/` 中均为各模块向 `ErrorCode` 的构造转换，已通过 `#[non_exhaustive]` 保护；确认无未覆盖分支）。
  3. 在 `wire::v1` 中定义 `WireErrorData { pub code: ErrorCode, pub kind: FailureKind, pub details: Option<Value> }` 与全量 `const fn json_rpc_code(code: ErrorCode) -> i64`（覆盖全部 16 个变体：`-32000`～`-32015`）及 `from_protocol_error(&ProtocolError) -> (i64, String, WireErrorData)`。
- **验收**：
  ```sh
  cargo test -p hameo-protocol --lib
  ```
  期望：单元测试穷举验证 16 个 `ErrorCode` 变体均落在 `-32000..-32015` 区间且码值互不碰撞（无重叠），`snake_case` 序列化与 `WireErrorData` 往返完全正确。

### M1-03：`hameo-protocol` 新增 `wire::v1` 全量线缆 DTO 与前向兼容单测

- [x] M1-03
- **位置**：`crates/core/protocol/src/wire/mod.rs`、`crates/core/protocol/src/wire/v1/{mod.rs, handshake.rs, session.rs, turn.rs, events.rs, approval.rs}`、`crates/core/protocol/src/lib.rs`
- **设计要点**：按 D-M1-2、D-M1-3、D-M1-5 与 ADR-0015 决定 4，构建独立于核心内部结构的 `hameo_protocol::wire::v1` DTO 契约，并内建未知字段/未知事件容忍语义。
- **实施内容**：
  1. 定义协议版本常量 `PROTOCOL_VERSION_V1: &str = "1.0"` 与主次版本解析/协商辅助函数。
  2. 定义方法名常量模块（如 `methods::RUNTIME_INITIALIZE` 等 11 个客户端请求 + `methods::SESSION_EVENT` + `methods::APPROVAL_REQUEST` + `methods::INPUT_REQUEST`）。
  3. 为全部 14 个 RPC 方法（11 客户端请求 + 1 服务端通知 + 2 服务端请求）定义强类型 `Params` 与 `Result` 结构体（遵循 D-M1-1：所有 `Result` 序列化为 JSON 对象）：
     - 握手：`ClientInfo`、`ServerInfo`、`InitializeParams`、`InitializeResult`、`ServerCapabilities`、`PingResult`。
     - 会话：`SessionCreateParams/Result`、`SessionListParams/Result`（含 `WireSessionSummary` 与会话汇总 `WireTokenUsage`）、`SessionLoadParams`（含 `from_seq`）/`Result`（含 `head_seq`、`replayed_count`、`unsettled_effects`、`usage`）。
     - Turn 与 Effect：`TurnStartParams/Result`、`TurnInterruptParams/Result`、`TurnSteerParams/Result`、`TurnReconcileParams/Result`、`EffectResolveParams/Result`、`TurnResumeParams/Result`。
     - 双向请求：`ApprovalRequestParams`、`ApprovalScope`（`tool_name`、`path_prefix`、`command_prefix`）、`ApprovalDecisionWire`（4 种决定）、`InputRequestParams`、`InputResponseWire`。
  4. 定义线缆事件与核心值 DTO：
     - `WireVisibilityScope`、`WireRole`、`WireContentPart`、`WireMessage`、`WireTokenUsage`、`WireTurnTerminal`（6 终态）；
     - `WireSessionEventNotification`（`persisted` / `stream_delta` / `stream_invalidated`）；
     - `WireSessionEvent` 与 `WireSessionEventPayload`（23 个标准事件 + `Unknown { event_type, raw }` 前向兼容分支）。
     - **严禁**任何线缆结构体使用 `#[serde(deny_unknown_fields)]`。
  5. 为全部公开类型、模块、常量与方法编写完整 rustdoc。
- **验收**：
  ```sh
  cargo test -p hameo-protocol --lib
  RUSTDOCFLAGS="-D warnings" cargo doc -p hameo-protocol --no-deps
  ```
  期望：单元测试覆盖全部 14 个方法载荷、23 个事件变体 + `Unknown` 未知事件反序列化、未知字段自动忽略、以及 6 终态序列化；`cargo doc` 零警告。

### M1-04：`hameo-protocol` 可选 `schema` 特性、生成 `schemas/v1/` 与 `xtask schemas --check`

- [x] M1-04
- **位置**：`Cargo.toml`、`crates/core/protocol/Cargo.toml`、`crates/core/protocol/src/wire/v1/**`、`xtask/Cargo.toml`、`xtask/src/main.rs`、`schemas/v1/*.schema.json`
- **设计要点**：按 D-M1-5 将 JSON Schema 推导隔离在 `hameo-protocol` 的可选 feature `schema` 下，通过 `xtask` 实现生成与漂移检查（P5）。
- **实施内容**：
  1. 已实测验证 `schemars = "1"`（锁定 `v1.2.3`，支持 Draft 2020-12），兼容 `rust-version = "1.89"` 且在 `cargo package` 下无任何 `yanked` 传递依赖。
  2. 在根 `Cargo.toml` 的 `[workspace.dependencies]` 加入 `schemars`（带精确版本号与必要 feature）；在 `crates/core/protocol/Cargo.toml` 加入 `optional = true` 的 `schemars` 依赖和 `[features] schema = ["dep:schemars"]`。
  3. 为 `RpcMessage`、`RpcRequest`、`RpcResponse`、`RpcNotification`、`RpcId`、`RpcErrorObject`、`ErrorCode`、`FailureKind` 及 `wire::v1` 全部类型添加 `#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]`（对自定义反序列化枚举 `WireSessionEventPayload` 补充准确的 `JsonSchema` 实现，确保 Schema 中包含所有已知事件与前向兼容结构）。
  4. 在 `hameo-protocol` 的 `#[cfg(feature = "schema")] pub mod schema` 暴露导出根（如 `export_v1_schemas() -> BTreeMap<&'static str, serde_json::Value>`），并在 `xtask/Cargo.toml` 中引入 `hameo-protocol = { workspace = true, features = ["schema"] }`。
  5. 在 `xtask/src/main.rs` 新增 `schemas` 子命令（支持 `--generate` 与 `--check`），生成并校验以下 4 份确定性规范化文件（键按字典序排序、2 空格缩进、末尾单换行符）：
     - `schemas/v1/rpc-frame.schema.json`
     - `schemas/v1/error-data.schema.json`
     - `schemas/v1/session-event.schema.json`
     - `schemas/v1/methods.schema.json`
  6. 确认 `cargo check -p hameo-protocol`（默认不启 `schema`）及 `cargo check -p hameo-protocol --features schema` 均可单独通过。
- **验收**：
  ```sh
  cargo run -p xtask -- schemas --generate
  cargo run -p xtask -- schemas --check
  cargo check -p hameo-protocol
  cargo check -p hameo-protocol --features schema
  cargo run -p xtask -- check-standalone
  ```
  期望：全部退出码为 0。反向验证：临时修改 `schemas/v1/methods.schema.json` 任意一行后执行 `cargo run -p xtask -- schemas --check`，必须非零退出并指出差异文件；恢复后重新通过。

### M1-05：`xtask` 落实 ADR-0015 决定 7 的机械边界校验

- [x] M1-05
- **位置**：`xtask/src/main.rs`
- **设计要点**：按 [ADR-0015](../../adr/0015-in-repo-reference-cli-over-stdio-json-rpc.md) 决定 7 与门禁 C1，把 `crates/apps/` 的三条约束机械化写入 `xtask verify`（`check-deps`）。
- **实施内容**：
  1. 在 `xtask/src/main.rs` 的 `check_core_host_deps`（或扩展架构边界检查函数）中读取 `cargo metadata` 对每个 workspace package 的所有 `dependencies`（含普通、dev、build）：
     - 规则 1：若包名为 `hameo-cli`，遍历其全部 `dependencies`，若依赖名是任意其他 workspace 包且不是 `hameo-protocol`，判为违规；
     - 规则 2：若包所在 `manifest_path` 属于 `/crates/core/` 或 `/crates/host/`，遍历其全部 `dependencies`，若引用了任何 `manifest_path` 属于 `/crates/apps/` 的包，判为违规；
     - 规则 3：若包名为 `hameo-e2e`，校验其 `publish` 字段必须为空数组（`publish = false`），否则判为违规。
  2. 保持 Windows/Unix 路径分隔符归一化兼容（沿用现有 `normalize_path`）。
- **验收**：
  ```sh
  cargo run -p xtask -- verify
  ```
  期望：退出码 0。反向验证：在 `crates/apps/e2e` 落地后（M1-06），临时把 `crates/apps/e2e/Cargo.toml` 的 `publish = false` 删除，或临时让 `crates/host/server/Cargo.toml` 依赖 `hameo-e2e`，`cargo run -p xtask -- verify` 必须失败并清晰打印违规原因；同时对 `hameo-cli` 规则补充 `xtask` 单元测试验证解析逻辑。

### M1-06：`crates/apps/e2e` 测试框架搭建与框架自测

- [x] M1-06
- **位置**：`Cargo.toml`（`members` 加入 `"crates/apps/e2e"`）、新增 `crates/apps/e2e/{Cargo.toml, src/lib.rs, src/binary.rs, src/rpc_client.rs, src/mock_provider.rs, tests/harness_smoke.rs, tests/conformance.rs}`
- **设计要点**：按 D-M1-6 与 ADR-0015 决定 6 搭建真实的进程/stdio 测试框架、双向 NDJSON 客户端与本地 mock SSE HTTP 服务，不在 M1 留下默认失败或静默跳过的空一致性用例。
- **实施内容**：
  1. 创建 `crates/apps/e2e/Cargo.toml`，设置 `publish = false`、`[lints] workspace = true`；只声明 M1 实际使用的依赖（`hameo-protocol`、`serde`、`serde_json`、`thiserror`、`tokio`（含 `macros`/`rt-multi-thread`/`io-util`/`net`/`process`/`time`/`sync`）），确保满足 `unused_dependencies = "deny"`。
  2. `src/binary.rs`：实现 `resolve_server_binary()`（及通用 `resolve_workspace_binary(env_var, bin_name)`），按 `env::var_os(env_var)` → 测试自身可执行文件路径推导 `target/{debug,release}/{bin_name}` 解析，缺失或非可执行时返回显式错误。
  3. `src/rpc_client.rs`：实现异步双向 `JsonRpcTestClient`：
     - 支持 `from_duplex`（内存 `tokio::io::duplex`）和 `spawn_process`（真实子进程 stdin/stdout/stderr）；
     - 读取循环将每一行 stdout 用 `RpcMessage` 严格解析（遇到非 JSON 或非 JSON-RPC 2.0 行立即记录 P8 stdout 污染错误并中止读循环）；
     - 按 `id` 关联客户端发出的请求响应，按顺序记录 `session/event` 通知队列，并支持注册服务端反向请求处理器（`approval/request` / `input/request`）及模拟断连（drop writer 关闭 stdin）。
  4. `src/mock_provider.rs`：基于 `tokio::net::TcpListener` 绑定 `127.0.0.1:0` 实现脚本化 HTTP/SSE 服务器，支持预置响应队列（OpenAI Responses、OpenAI Chat Completions、Anthropic Messages 三种 SSE 流格式、429 + `Retry-After`、延迟 chunk），并记录收到的全部请求头与 JSON 请求体供断言校验。
  5. `tests/harness_smoke.rs`：离线与回环自测，覆盖：`JsonRpcTestClient` 在 `tokio::io::duplex` 上完成双向通信、`id: null` 错误响应、批量请求错误识别、stdout 污染拦截、以及 `MockSseServer` 对三协议族 SSE 与 429 的真实 HTTP 响应与请求捕获。
  6. `tests/conformance.rs`：建立一致性测试文件骨架与文档注释，列出 M2 待接入的 P1–P6/P8/P9 用例清单与辅助夹具（不含默认 `#[ignore]` 凑数或必然失败的占位测试）。
- **验收**：
  ```sh
  cargo test -p hameo-e2e
  cargo run -p xtask -- verify
  ```
  期望：`hameo-e2e` 全部框架自测通过（禁止任何静默跳过）；`xtask verify` 通过并完成 M1-05 中涉及 `hameo-e2e` 的反向验证。

### M1-07：双语协议文档 `docs/en/protocol.md` 与 `docs/zh/protocol.md` 同步定稿

- [x] M1-07
- **位置**：新增 `docs/en/protocol.md`、`docs/zh/protocol.md`
- **设计要点**：对照最终定稿的 `wire::v1` DTO 与 `schemas/v1/*.schema.json` 撰写（安排在代码与 Schema 之后，保证零漂移），满足门禁 P6 与 D2。
- **实施内容**：
  1. 两份文档结构与语义严格一一对应，至少完整覆盖：
     - **帧格式与双向通信**：NDJSON（UTF-8 单行 JSON + `\n`）、stdout/stderr 职责分离（P8）、`id: null` 错误处理、批量请求被 `-32600` 拒绝、并发请求与不阻塞的 `turn/interrupt`。
     - **会话与生命周期**：`runtime/initialize` 握手前置约束与 `"<major>.<minor>"` 版本协商、未初始化统一错误码 `-32002`、断开连接（stdin EOF）时的 fail-closed 审批拒绝 + Turn `Interrupted` + Effect 落盘 + 5 秒内退出码 0 契约（P9）。
     - **全部 14 个方法/通知详解**：每个方法/通知写明方向、参数、结果、可能错误码与完整 JSON-RPC 样例；特别明确 `turn/reconcile` → `effect/resolve` → `turn/resume` 的完整对账续跑流程（P3）。
     - **统一事件模型**：`persisted`（含 23 种 payload 说明与可见性隔离原则）、`stream_delta`（临时增量不落盘）、`stream_invalidated`（重试作废信号）。
     - **错误码映射表**：标准 JSON-RPC 码（`-32700`～`-32603`）与 `-32000..-32015` 完整映射表及 `error.data` 格式（P4）。
     - **兼容性承诺（v0.1.x）**：0.1.x 期间协议 v1 只增不破（可新增可选字段、新方法、新事件类型），客户端必须忽略未知字段和未知事件类型（P6）。
  2. 交叉核对文档中每一个方法名、字段名、枚举字符串、错误码与 `schemas/v1/` 及 `hameo-protocol/src/wire/v1/` 完全一致。
- **验收**：
  - 人工/交叉比对：`docs/en/protocol.md` 与 `docs/zh/protocol.md` 章节一一对应，覆盖全部 14 个方法、23 个事件、16 个应用错误码及 Schema 引用路径；
  - 检索文档内不存在旧的“单独仓库”错误引用或未定义的内部类型名泄露。

### M1-08：`hameo-server` 最小签名适配（保持 M0 编译与测试全绿）

- [x] M1-08
- **位置**：`crates/host/server/src/transport/stdio.rs`、`crates/host/server/src/router.rs`
- **设计要点**：`M1-01` 将 `RpcResponse.id` 改为 `Option<RpcId>` 后，只做最小签名适配使 `hameo-server` 编译通过并立刻修复 `id: null` 与批量请求拒绝，不提前在 M1 实现完整 M2 路由逻辑。
- **实施内容**：
  1. 在 `crates/host/server/src/transport/stdio.rs` 中将解析错误回传的 `RpcId::Number(0)` 改为按 P1 要求传入 `None`（当无法提取合法 `id` 时输出 `"id":null`），并支持对 JSON 数组行返回 `-32600` + `"id":null`。
  2. 更新 `crates/host/server/src/router.rs`（`RpcResponse::err(Some(request.id), ...)`）及 `transport/stdio.rs` 现有单元测试以断言 `"id":null`。
  3. 保持 `crates/host/server/src/main.rs` 和现有 `runtime/ping`（以及 BF-05 行为）工作正常，完整 14 个方法的异步双向重构留待 M2 执行。
- **验收**：
  ```sh
  cargo test -p hameo-server
  cargo build -p hameo-server --bin hameo-server
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"runtime/ping"}' | ./target/debug/hameo-server
  ```
  期望：单元测试全部通过；`stdio.rs` 对语法错行输出 `"id":null`；`runtime/ping` 依然返回 `"status":"ok"`。

### M1-09：接入 `justfile`、`schemas/README.md` 与 GitHub Actions CI

- [ ] M1-09（本地 macOS + MSRV 1.89 全套验证已通过；待推送至 GitHub 确认双平台 CI 绿灯后勾选）
- **位置**：`justfile`、`schemas/README.md`、`.github/workflows/ci.yml`
- **设计要点**：把 Schema 同步检查纳入本地与 CI 门禁，更新 `cargo package` 排除未发布包 `hameo-e2e`，按 [ADR-0015](../../adr/0015-in-repo-reference-cli-over-stdio-json-rpc.md) 修正 `schemas/README.md` 描述，并在两个平台与 MSRV 1.89 上完成 M1 最终复验。
- **实施内容**：
  1. 更新 `schemas/README.md`：去掉仅服务“external CLI/TUI repositories”的过时表述（ADR-0015 后续文档更新清单），补充 `schemas/v1/` 文件说明与 `cargo run -p xtask -- schemas --generate` / `--check` 用法。
  2. 在 `justfile` 中新增 `schemas-check`（`cargo run -p xtask -- schemas --check`）并接入 `verify` 依赖链。
  3. 更新 `.github/workflows/ci.yml`：
     - 增加 `Check generated JSON schemas` 步骤执行 `cargo run -p xtask -- schemas --check`；
     - 增加 `Check hameo-protocol with schema feature` 步骤执行 `cargo check -p hameo-protocol --features schema`；
     - 将打包命令从 `cargo package --workspace --exclude xtask` 更新为 `cargo package --workspace --exclude xtask --exclude hameo-e2e`。
- **验收**：执行 §5 全部本地验收命令，并推送后确认 GitHub Actions `Verify (macos-latest)`、`Verify (ubuntu-latest)` 与 `MSRV (1.89)` 全部绿色。

---

## 4. 执行顺序

按以下顺序推进，保证每一步之后 workspace 始终保持可编译、测试全绿：

1. **M1-01 → M1-02 → M1-08**：完成帧类型扩展、错误码映射及 `hameo-server` 最小适配（先保编译与现有测试不断）。
2. **M1-03**：完成 `wire::v1` 全量线缆 DTO 与前向兼容单测。
3. **M1-04**：实测验证 `schemars` 兼容性与依赖卫生，生成 `schemas/v1/` 并完成 `xtask schemas --check`。
4. **M1-05**：扩展 `xtask verify` 的 `crates/apps/` 边界规则。
5. **M1-06**：创建 `crates/apps/e2e`（`hameo-e2e`），跑通框架自测并执行 M1-04/M1-05 反向验证。
6. **M1-07**：对照已冻结的 `wire::v1` 与 `schemas/v1/` 同步撰写 `docs/en/protocol.md` 与 `docs/zh/protocol.md`（最后写文档，避免二次返工）。
7. **M1-09**：接入 `justfile`、`schemas/README.md` 与 `.github/workflows/ci.yml`，运行 §5 全部验证并确认双平台 CI 全绿，填写 §6 验收记录。

---

## 5. 完成定义（M1 阶段性验收与 M2 衔接）

### M1 阶段性验收命令清单

在干净工作区依次执行以下命令，全部退出码必须为 0：

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings -W clippy::redundant_clone
cargo test --workspace
cargo run -p xtask -- verify
cargo run -p xtask -- schemas --check
cargo run -p xtask -- check-standalone
cargo check -p hameo-protocol --features schema
cargo check --workspace --lib --bins
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
cargo package --workspace --exclude xtask --exclude hameo-e2e
cargo +1.89 check --workspace --all-targets
```

附加验收条件：

- `cargo check --workspace --all-targets 2>&1 | rg '^warning'` 无任何输出。
- `docs/en/protocol.md` 与 `docs/zh/protocol.md` 完成中英文一致性复核，且与 `schemas/v1/` 无字段/方法/错误码差异。
- GitHub Actions 在 `macos-latest`、`ubuntu-latest` 与 `MSRV (1.89)` 全部绿色。
- 本清单 `M1-01`～`M1-09` 全部勾选，§6 验收记录表填写完整。

### M1 完成后与 M2 的门禁交接状态

- **M1 已落地/阶段验证**：P5（`wire::v1` 与 `schemas/v1/` 生成及同步检查）、P6（双语协议文档与前向兼容反序列化单元测试）、P7（`hameo-e2e` 框架与自测）、ADR-0015 决定 4/6/7 的工程边界与 M0 全部工程健康门禁。
- **留待 M2 完成后与 B1–B9 一起正式验收并写入 `acceptance-record.md`**：P1–P4（基于真实 `hameo-server` 进程的并发/握手/全方法/错误码测试）、P6（真实服务端未知事件兼容用例）、P7（`cargo build -p hameo-server && cargo test -p hameo-e2e --test conformance`）、P8（真实服务端 trace 级别日志下的 stdout 纯净校验）、P9（真实服务端断连 5 秒退出与拒绝/中断落盘）。

---

## 6. 验收记录

| ID | 完成日期 | 提交 | 验收输出摘要 | 验收人 |
|---|---|---|---|---|
| M1-01 | 2026-12-08 | `pending commit` | `cargo test -p hameo-protocol` 通过（`rpc::tests::*` 覆盖 `"id":null`、`[]` 批拒绝、`-32700`/`-32600` 与双向帧） | AI (Antigravity) |
| M1-02 | 2026-12-08 | `pending commit` | `ErrorCode` 16 变体全覆盖单射 `-32000..-32015` 与 `WireErrorData` 往返单测全通过 | AI (Antigravity) |
| M1-03 | 2026-12-08 | `pending commit` | `wire::v1` 14 方法/通知、23 事件 + `Unknown` 容忍与 6 终态单测全过（17 passed）；`cargo doc` 与 D3 `missing_docs` 零警告 | AI (Antigravity) |
| M1-04 | 2026-12-08 | `pending commit` | 验证 `schemars v1.2.3` 兼容 MSRV 1.89 且零 `yanked`；`xtask schemas --generate/--check` 与漂移反向验证均通过；`--features schema` 18 passed | AI (Antigravity) |
| M1-05 | 2026-12-08 | `pending commit` | `cargo test -p xtask` 4 passed；`xtask verify` 通过，且实测删去 `hameo-e2e` `publish = false` 或 `hameo-server -> hameo-e2e` 均准确拦截 | AI (Antigravity) |
| M1-06 | 2026-12-08 | `pending commit` | `cargo test -p hameo-e2e` 5 passed（`harness_smoke` 4 + `conformance` 1）：双向 `duplex`、P8 `stdout` 拦截、三协议族 + 429 mock SSE、二进制显式失败 | AI (Antigravity) |
| M1-07 | 2026-12-08 | `pending commit` | 已完成 `docs/en/protocol.md` 与 `docs/zh/protocol.md`，交叉核对 14 方法、23 事件、16 应用码与 `schemas/v1/` 完全一致 | AI (Antigravity) |
| M1-08 | 2026-12-08 | `pending commit` | `hameo-server` 对齐 `Option<RpcId>` 并输出 `"id":null`；`runtime/ping` 返回 `status: "ok"`，批请求返回 `id: null` / `-32600` | AI (Antigravity) |
| M1-09 | 2026-12-08 | `pending commit` | 本地复验全绿：`fmt`、`clippy`、`HAMEO_REQUIRE_LIVE_HOST_TESTS=1 cargo test --workspace`（201 passed）、`xtask verify/schemas/check-standalone`、14 包 `cargo package`、`+1.89 check` 全部退出码 0；待推送触发 GitHub Actions 验证 | AI (Antigravity) |

---

## 7. 变更记录

| 日期 | 变更 |
|---|---|
| 2026-12-08 | 初版：定义 M1 协议 v1 契约、Schema 生成、测试框架与双语文档执行清单（`M1-01`～`M1-09`） |
| 2026-12-08 | 按确认后的 4 项默认决策完成 M1 实施与本地全量验证（`M1-01`～`M1-08` 勾选，`M1-09` 本地验证通过并记录 §6，待推送触发远端双平台 CI） |
