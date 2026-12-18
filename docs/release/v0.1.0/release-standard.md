# Hameo Agent Runtime v0.1.0 发布标准

- **状态**：生效
- **日期**：2026-12-08
- **适用版本**：v0.1.0（以及 0.1.x 补丁版本的兼容性承诺）
- **相关文档**：
  - [M0 编译与工程健康修复清单](todo-build-fixes.md)（门禁 A 的执行明细）
  - [ADR-0015：参考 CLI 放在本仓库，只走 stdio JSON-RPC](../../adr/0015-in-repo-reference-cli-over-stdio-json-rpc.md)
  - [ADR-0001：Core/Host 分层与基础决策](../../adr/0001-core-host-separation-and-foundations.md)

## 0. 使用说明

### 0.1 阅读顺序

1. 先读本文 §1–§3，了解发布什么、不发布什么。
2. 再读 [ADR-0015](../../adr/0015-in-repo-reference-cli-over-stdio-json-rpc.md)，了解参考 CLI 的定位和依赖边界。
3. 然后执行 [todo-build-fixes.md](todo-build-fixes.md)，也就是里程碑 M0（门禁 A）。
4. 之后按 §6 的里程碑推进，逐条对照 §4 的门禁完成验收。

### 0.2 条目格式

§4 的每条门禁都包含三项：

- **ID**：例如 A1、B3、P5、C2、D4。ID 固定，不复用。
- **要求**：必须达到的结果。
- **验收**：可以独立复现的检查方法，可以是命令、测试或场景。

部分条目还附有 **现状**，记录 2026-12-08 基线与要求之间的差距，只供参考，不构成要求。标注 `TODO: verify` 的内容尚未实测，执行时必须先确认。

### 0.3 通过规则

- 只有 §4 的**全部**条目通过、并且 §8 的验收记录填写完毕，才能打 `v0.1.0` tag。没有"有条件通过"。
- 门禁 A 是其余门禁的前提：A 没通过时，B/P/C/D 的验收结果无效。

### 0.4 修订规则

- 本标准要调整 P1 或 P2 约定时，先新增 ADR（`docs/adr/`），再修改本文。
- P0 不变量（§5）不能通过修订放宽。
- 任何修订都要在 §9 变更记录中登记。
- 发生冲突时，P0 优先，其次 P1，再次 P2。

### 0.5 术语

- **离线场景**：不访问外部网络，也不需要 API key。provider 由本地 mock SSE 端点扮演。
- **mock SSE provider**：e2e 测试在 `127.0.0.1` 上启动的 HTTP 服务，按脚本返回三种协议族之一的 SSE 流。provider 配置的 `base_url` 指向它（`ProviderEndpointRequest` 允许 `http://` 地址，见 `crates/host/llm-providers/src/config.rs:104`）。
- **真实 Provider**：使用真实 API key 的模型服务。
- **回放校验**：用 `DeterministicReplayChecker`（`crates/core/eval/src/replay.rs:69`）从会话日志重建每一次模型请求，并与记录做比对。

## 1. 发布定义

v0.1.0 的含义是：

1. 本仓库内的参考 CLI `hameo-cli`（二进制 `hameo`）**只通过 stdio JSON-RPC** 驱动 `hameo-server`（ADR-0015）。
2. 离线场景 S1–S12 和真实 Provider 套件全部通过。离线场景走的都是真实的 CLI → server → provider 链路。
3. 14 个 runtime crate 加上 `hameo-cli`，每一个都能单独编译、打包和发布。
4. 用户文档、协议文档和稳定性承诺齐全，并且中英文同步。
5. CI 在 macOS 和 Linux 上都是绿色。

## 2. 发布物

| 发布物 | 形式 | 说明 |
|---|---|---|
| `hameo-server` | 二进制，`cargo install hameo-server` | stdio JSON-RPC v1 服务 |
| `hameo` | 二进制，`cargo install hameo-cli` | 参考 CLI：headless 模式 `hameo exec`，以及交互行模式 |
| 14 个 runtime crate | crates.io | `hameo-protocol`、`hameo-llm`、`hameo-session`、`hameo-context`、`hameo-tools`、`hameo-verify`、`hameo-core`、`hameo-eval`、`hameo-storage`、`hameo-llm-providers`、`hameo-host-local`、`hameo-mcp`、`hameo-host-web`、`hameo-server` |
| `hameo-cli` | crates.io | 唯一的 workspace 依赖是 `hameo-protocol` |
| 协议 v1 | 文档 + Schema | `docs/en/protocol.md`、`docs/zh/protocol.md`、`schemas/v1/` |
| 文档 | Markdown | 中英文 README、配置文档、稳定性声明、`CHANGELOG.md`、`SECURITY.md` |
| 支持平台 | — | macOS 和 Linux。CI 覆盖 macOS arm64 和 Linux x86_64，其他架构不做承诺 |

不发布的包：`xtask`、`hameo-e2e`（两者都设置 `publish = false`）。

## 3. 不在范围内

以下内容不阻断 v0.1.0，可以在以后的版本中加入：

- 子 Agent 与多 Agent 编排
- Context Graph 上下文编排（P2 方向，需要先有实验证据，再通过 ADR 确定）
- SQLite 元数据索引
- HTTP / WebSocket 传输
- 多语言 SDK（`sdks/`）
- Windows 支持
- 插件系统（动态库、内嵌脚本 VM）
- 计费
- 全屏 TUI

## 4. 门禁

### 4.1 门禁 A：工程健康（M0）

执行明细、根因和修法都在 [todo-build-fixes.md](todo-build-fixes.md) 中。

| ID | 要求 | 对应条目 | 验收 |
|---|---|---|---|
| A1 | 每个可发布的 crate 不启用 dev-dependencies 也能单独编译；`hameo-server` 二进制可以构建并响应 `runtime/ping` | BF-01～06 | `cargo run -p xtask -- check-standalone` 和 `cargo check --workspace --lib --bins` 的退出码都为 0；BF-05 的 ping 输出 `"status":"ok"` |
| A2 | 测试全部通过，并且不能靠环境侥幸通过 | BF-07 | `cargo test --workspace` 全部通过；BF-07 新增的离线精确断言测试存在并通过 |
| A3 | rustdoc 零警告 | BF-08 | `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` 的退出码为 0 |
| A4 | 依赖卫生：没有未使用的依赖，没有被撤回的依赖 | BF-06、BF-09～11、BF-16 | `cargo check --workspace --all-targets 2>&1 \| rg '^warning'` 没有输出；`cargo package` 的输出中没有 `yanked` |
| A5 | 可以打包发布：内部依赖带 version，元数据齐全，每个包都含 LICENSE 和 README | BF-12、BF-13 | `cargo package --workspace --exclude xtask` 的退出码为 0；BF-13 的循环检查对每个包都输出 `LICENSE` 和 `README.md` |
| A6 | 声明的 MSRV 属实 | BF-14 | `cargo +<rust-version> check --workspace --all-targets` 的退出码为 0 |
| A7 | CI 覆盖 macOS 和 Linux，并且全绿 | BF-15 | `main` 分支最新提交的 CI 运行链接，两个平台都是绿色 |

### 4.2 门禁 B：Runtime 能力（M2）

#### B1 指令层

- **要求**：
  - 系统提示、项目指令文件（例如仓库根目录及上级目录中的 `AGENTS.md`）和环境信息（工作目录、操作系统、日期、沙箱与审批模式）都以**带来源的会话事件**进入模型上下文。
  - 每个事件记录来源（路径或配置项）和内容摘要（hash），并按文档规定的固定顺序拼进模型请求。
  - 指令文件在两轮之间发生变化时，必须产生新的事件。
  - 指令内容中的密钥必须脱敏。
- **验收**：
  - 单元测试覆盖来源记录、拼接顺序和变化检测。
  - 离线场景 S12 通过。
  - 所有场景的日志都通过回放校验（回放必须能重建指令部分）。
- **现状**：代码中没有加载指令的逻辑。`ContextItemSource::PolicyInstruction` 已定义（`crates/core/context/src/curator.rs:17`），但没有被使用。`SessionEventPayload`（`crates/core/session/src/event.rs:64`）中没有指令类事件。

#### B2 统一事件模型

- **要求**：
  - 持久化日志、协议通知 `session/event` 和回放使用同一个事件序列。每条通知都携带对应的持久化事件（`seq`、可见性、payload），客户端渲染等价于重放日志。
  - 流式增量（文本、推理）可以作为临时通知发送，不落盘，但必须标明所属的 turn 和 step。
  - 通知按 `seq` 递增发送，不能有间隔。
  - `session/load` 可以从指定的 `seq` 开始补发事件。
- **验收**：一致性测试收集一个 turn 的全部 `session/event` 通知，与 JSONL 文件逐条比对，`seq` 和 payload 完全一致。
- **现状**：`TurnObserver` 只有 `on_stream_chunk` 和 `on_state_changed` 两个回调（`crates/core/engine/src/loop_driver.rs:66-72`），持久化事件不会推送给观察者。server 没有任何通知。

#### B3 审批策略

- **要求**：
  - 审批决定分四种：**本次允许**、**本会话允许**、**按范围允许**（例如某个工具加路径前缀，或者命令前缀）、**拒绝**。
  - 审批模式和 Effect 类别的对应关系：

    | 模式 | `ReadOnly` | `IdempotentWrite` | `NonIdempotentExternal` |
    |---|---|---|---|
    | `read_only` | 允许 | 拒绝（不询问） | 拒绝（不询问） |
    | `ask` | 允许 | 询问 | 询问 |
    | `auto_edit` | 允许 | 工作区内允许 | 询问 |
    | `full_auto` | 允许 | 允许 | 允许 |

  - 任何模式和任何已授予的权限都不能绕过 Monotonic Guards 和 OS 沙箱。`full_auto` 也不例外。
  - fail-closed：没有审批组件、审批组件出错、超时或断开连接，一律视为拒绝。
  - 每一次审批请求和决定都写入会话日志（审计）。
  - "本会话"和"按范围"的授权在 server 重启后**不恢复**，需要重新询问。
- **验收**：
  - 单元测试覆盖上表中的每一格、每种决定，以及 fail-closed 的各种情况。
  - 离线场景 S3 通过；协议门禁 P9 通过。
- **现状**：`ApprovalDecision` 只有 `AllowedOnce` 和 `Denied`（`crates/core/tools/src/capabilities.rs:107-110`）。管道已经做到 fail-closed（`crates/core/tools/src/pipeline.rs:362-382`）。没有审批模式，审批也不落日志。

#### B4 上下文预算与压缩

- **要求**：
  - 按模型的上下文窗口设定 token 预算，超过阈值时通过 `ContextCurator` 压缩历史。
  - 压缩结果作为事件落盘，记录被替换的 `seq` 范围和摘要来源。
  - 压缩后的请求必须能通过回放重建。
- **验收**：单元测试通过；离线场景 S7 通过，回放校验无差异。
- **现状**：只有线性的 `LinearContextAssembler`（`crates/core/context/src/assembler.rs:65`），没有预算和压缩。代码里的 "compaction" 只用于工具 schema。

#### B5 Provider 重试与用量汇总

- **要求**：
  - 遇到可重试的错误（429、5xx、传输错误）时，按指数退避加随机抖动重试，并遵守 `Retry-After`。最大次数和总时长都可以配置。
  - 每一次重试都作为审计事件落盘。
  - 如果流式输出已经推送给客户端，重试前必须先发出"作废"信号。
  - 按 turn 和会话汇总 token 用量，在 turn 结果和 `session/list` 中返回。
- **验收**：单元测试通过；离线场景 S10 通过。
- **现状**：只有 `LlmError::HttpStatus { retryable }` 这一个标志（`crates/core/llm/src/provider.rs:38-42`），没有重试循环、退避或 `Retry-After` 处理。用量只记录在每个 step 的 `AssistantOutput.usage` 上（`crates/core/session/src/event.rs:122`），没有汇总。

#### B6 会话生命周期

- **要求**：
  - **多轮**：同一个会话可以连续进行多轮对话。
  - **重启后恢复**：server 重启后，可以通过 `session/load` 从 JSONL 恢复历史并继续对话。
  - **中断**：`turn/interrupt` 让 turn 以 `Interrupted` 结束。执行中的 Effect 要么正常收敛，要么标记为 `UnknownOutcome`，等待 reconcile。
  - **插话（steer）**：`turn/steer` 在运行中的 turn 的下一个 step 边界注入一条用户消息，并作为带来源的 `UserInput` 事件落盘。
- **验收**：离线场景 S5、S9、S11 通过。
- **现状**：`run_turn` 和 `resume_turn` 接受 `CancellationToken`（`crates/core/engine/src/loop_driver.rs:315`、`:581`）；`resume_turn`（`:576`）只能用于 `AwaitingReconcile` 状态。存储层有 `read_all` 和 `list_sessions`（`crates/host/storage/src/jsonl.rs:307`、`:320`）。没有 steer。

#### B7 JSONL 存储

- **要求**：
  - 追加事件的开销为 O(1)，不能每次追加都重读整个文件。
  - 用跨进程的排他写锁，保证两个 server 进程不能同时写同一个会话。拿不到锁时返回结构化错误。
  - 必须能读取 v0.1.0 写出的 `session.v1.jsonl`（见 D4）。
- **验收**：
  - 性能测试：连续追加 10,000 个事件，最后 1,000 次的平均耗时不超过前 1,000 次的 2 倍。
  - 锁测试：两个进程或两个独立的 store 实例写同一个会话，第二个必须得到约定的错误码。
- **现状**：每次 append 都调用 `read_and_validate` 重读整个文件（`crates/host/storage/src/jsonl.rs:281`）；锁是进程内的 `Mutex`（`:278`）。注意：标准库的 `File::lock` 可能要求高于 1.85 的 Rust 版本（`TODO: verify`），实现时要和 MSRV（A6）一起考虑。

#### B8 配置与装配层

- **要求**：
  - 配置文件和 CLI 参数都通过显式的 `Request::resolve() -> Result<Spec, Error>` 校验和物化，不在 `run()` 内部偷偷使用默认值。
  - 有一个装配层，可以根据解析后的配置一次构建完整的运行时：provider、工具、MCP、存储、审批。`hameo-server` 通过它读取配置，不再只使用默认配置。
  - 密钥只能来自环境变量或文件引用，并且在 `Debug` 输出、日志、事件和错误信息中一律脱敏。
  - Rust API 的最小嵌入示例（provider + 本地工具 + 跑一轮）不超过 60 行。
- **验收**：
  - 示例文件 `wc -l` 不超过 60 行，在 CI 中编译，并且有一个测试让它跑在 mock provider 上。
  - 单元测试断言每一种配置错误都返回结构化错误。
  - 一个测试在开启 trace 日志的情况下跑完一个 turn，检查日志、事件和 stderr 中都不包含测试用的密钥字符串。
- **现状**：`crates/host/server/src/main.rs:20` 只使用 `RuntimeConfigRequest::default()`。现有的装配示例 `examples/live_agent.rs` 有 481 行，`examples/acceptance_live.rs` 有 1118 行。

#### B9 扩展点

- **要求**：
  - **Rust API 自定义工具**：第三方实现 `ToolHandler`（`crates/core/tools/src/pipeline.rs:220`），声明 `EffectDeclaration`，然后通过装配层注册。
  - **MCP**：通过配置文件挂载 MCP server，默认使用 `McpEffectPolicy::DefaultNonIdempotent`（`crates/host/mcp/src/config.rs:31-42`）。
- **验收**：一个自定义工具的示例和测试；离线场景 S8 通过。

### 4.3 门禁 P：协议 v1（M1，在 M2 中实现）

#### P1 帧格式与双向通信

- **要求**：
  - 使用 NDJSON：每行一个 UTF-8 JSON 对象，以 `\n` 结尾。
  - 两个方向都可以发送请求、响应和通知。
  - server 并发处理请求，正在运行的 `turn/start` 不能阻塞 `turn/interrupt`。
  - 遵守 JSON-RPC 2.0。无法确定 id 的错误响应，`id` 必须为 `null`。
  - v1 不支持批量请求，收到数组时返回 `-32600`。
- **验收**：一致性测试覆盖并发中断、`id: null` 和批量请求被拒绝。
- **现状**：`StdioTransport` 逐行同步处理，一个请求对应一个响应（`crates/host/server/src/transport/stdio.rs:26-41`）。解析失败时 `id` 用 `0` 代替 `null`（`:50`、`:54`），因为 `RpcResponse.id` 不是可选类型（`crates/core/protocol/src/rpc.rs:53`）。

#### P2 握手与版本

- **要求**：
  - `runtime/initialize` 必须是第一个请求，在它之前调用其他方法一律返回约定的错误码。
  - 请求参数包含客户端名称、版本和 `protocol_version`；结果包含 server 名称、版本、`protocol_version` 和能力列表。
  - 主版本号不同就拒绝连接；次版本号只会增加内容。
- **验收**：一致性测试覆盖正常握手、未初始化就调用方法、主版本不匹配三种情况。
- **现状**：只有 `runtime/ping` 和 `runtime/capabilities`（`crates/host/server/src/router.rs:42`、`:49`）。

#### P3 最小方法集

- **要求**：
  - 客户端 → server 的请求：`runtime/initialize`、`session/create`、`session/list`、`session/load`、`turn/start`、`turn/interrupt`、`turn/steer`、`turn/reconcile`、`effect/resolve`。保留 `runtime/ping`。
  - server → 客户端的通知：`session/event`。
  - server → 客户端的请求：`approval/request`、`input/request`。
  - `turn/start` 立即返回 `turn_id`，turn 的进展和结束通过 `session/event` 通知送达。
  - `turn/reconcile` 对应 `reconcile_turn`（`crates/core/engine/src/loop_driver.rs:368`），`effect/resolve` 对应 `resolve_effect_manually`（`:476`）。完成对账后，如何继续执行 turn（对应 `resume_turn`，`:576`）由协议文档写明。
- **验收**：每个方法至少有一个一致性测试；离线场景 S6 走完"崩溃 → 对账 → 人工裁决 → 继续"的完整流程。

#### P4 错误码映射

- **要求**：
  - 协议层错误使用 JSON-RPC 标准错误码：`-32700`、`-32600`、`-32601`、`-32602`、`-32603`。
  - 应用错误使用 `-32000`～`-32099`，并在 `error.data` 中携带 `code`（`ErrorCode`，snake_case）和 `kind`（`FailureKind`）。两个枚举定义在 `crates/core/protocol/src/error.rs:9` 和 `:29`。
  - 映射表写进协议文档。
- **验收**：一致性测试逐一触发映射表中的每个错误码。

#### P5 线上 DTO 与 Schema

- **要求**：
  - 线上 DTO 放在 `hameo-protocol` 的版本化模块中（例如 `hameo_protocol::wire::v1`），与内部类型分离（ADR-0015 决定 4）。
  - JSON Schema 自动生成到 `schemas/v1/`，CI 检查 Schema 是否与代码同步。
- **验收**：重新生成 Schema 后，`git diff --exit-code schemas/` 的退出码为 0（例如通过一个 xtask 子命令，带 `--check` 模式）。

#### P6 协议文档与兼容承诺

- **要求**：
  - `docs/en/protocol.md` 和 `docs/zh/protocol.md` 内容同步。文档覆盖帧格式、生命周期，以及每个方法和通知的参数、结果、错误和示例。
  - 0.1.x 期间协议 v1 只增不破：可以新增可选字段、方法和事件类型。
  - 客户端必须忽略未知字段和未知事件类型。
- **验收**：文档评审通过；一致性测试包含"server 发出未知事件类型，客户端不报错"的用例。

#### P7 一致性测试

- **要求**：`crates/apps/e2e` 启动真实的 `hameo-server` 二进制，直接用 NDJSON 驱动它（不经过 `hameo-cli`），覆盖 P1–P6、P8、P9。
- **验收**：
  ```sh
  cargo build -p hameo-server && cargo test -p hameo-e2e --test conformance
  ```
  在 CI 的两个平台上都通过。

#### P8 stdout 只输出协议消息

- **要求**：server 的 stdout 只写协议帧，日志和诊断信息只写 stderr。即使开启最详细的日志级别也是如此。
- **验收**：在所有一致性测试和离线场景中，server stdout 的每一行都能解析成 JSON-RPC 2.0 消息，日志开到 trace 级别时也一样。

#### P9 断开连接

- **要求**：stdin 读到 EOF 或客户端断开时：
  - 挂起的 `approval/request` 一律按拒绝处理；
  - 运行中的 turn 被取消，以 `Interrupted` 结束；
  - 执行中的 Effect 状态已经落盘；
  - server 在 5 秒内退出，退出码为 0。
- **验收**：一致性测试在审批挂起期间关闭 stdin，然后检查日志中有拒绝事件和 `Interrupted`，并确认 server 进程已经退出。

### 4.4 门禁 C：参考 CLI（M3–M4）

#### C1 依赖边界

- **要求**：在所有依赖类型中，`hameo-cli` 只依赖 `hameo-protocol` 这一个 workspace crate（ADR-0015 决定 2、7）。
- **验收**：
  - `cargo run -p xtask -- verify` 检查这条规则。
  - 反向验证：临时给 `hameo-cli` 加一个 `hameo-core` 依赖，命令必须失败。

#### C2 子进程模型

- **要求**：
  - 按 ADR-0015 决定 3 的顺序查找 server：`--server` → `HAMEO_SERVER` → `hameo` 所在目录 → `PATH`。
  - server 的 stderr 不得混入 CLI 的 stdout：默认写入日志文件，`--verbose` 时转发到 CLI 的 stderr。
  - CLI 退出时（正常退出、Ctrl-C、出错）都会结束子进程。
  - `hameo --version` 和 `hameo-server --version` 都输出版本号。
- **验收**：e2e 测试覆盖查找顺序的每一步；e2e 断言 `hameo exec` 返回后，按 PID 检查不到残留的 `hameo-server` 进程，包括被 SIGINT 中断的情况。

#### C3 headless 模式 `hameo exec`

- **要求**：
  - `hameo exec "<prompt>"` 以非交互方式运行。最终回答写到 stdout，进度写到 stderr。`--json` 时，stdout 输出 NDJSON 事件流。
  - `--approval <mode>` 选择审批模式。没有 TTY 时，需要询问的审批一律拒绝。
  - `--session <id>` 继续已有的会话。
  - 退出码是对外契约，修改时必须同步更新文档和 CHANGELOG：

    | 退出码 | 含义 |
    |---|---|
    | 0 | `VerifiedComplete` |
    | 1 | `Failed`（运行时或 provider 错误） |
    | 2 | 用法或配置错误 |
    | 3 | `VerificationFailed` |
    | 4 | `AwaitingReconcile` |
    | 5 | `MaxStepsReached` |
    | 6 | 与 server 的连接异常（找不到 server、握手失败、server 崩溃） |
    | 130 | `Interrupted` |

    这些终态对应 `TurnTerminal`（`crates/core/engine/src/turn.rs:33`）。
- **验收**：离线场景检查每一个退出码。

#### C4 交互行模式

- **要求**：
  - 不带子命令运行 `hameo`，进入行模式（REPL）：支持多轮对话和流式输出。
  - 审批提示可以选择本次、本会话、按范围或拒绝。
  - turn 运行时按 Ctrl-C 中断当前 turn；空闲时再按一次 Ctrl-C 退出。
  - turn 运行时输入的文字作为 steer 发送。
  - 内置命令至少包括 `/exit`、`/sessions`、`/resume <id>`、`/reconcile`。
- **验收**：e2e 用 PTY 驱动 `hameo`，完成一次冒烟测试：两轮对话、一次审批、一次 Ctrl-C 中断。

#### C5 离线场景 S1–S12

- **通用要求**：
  - 全部走真实的 `hameo` → `hameo-server` → mock SSE provider 链路。
  - 不需要 API key，除回环地址外不访问网络。
  - 不允许静默跳过：环境不支持时，场景必须失败并写明原因。
  - 每个场景结束后，会话日志必须通过回放校验。
  - S1 对三种协议族（OpenAI Responses、OpenAI Chat Completions、Anthropic Messages）各跑一次，其余场景至少跑一种。
- **验收命令**：
  ```sh
  cargo build -p hameo-server -p hameo-cli && cargo test -p hameo-e2e --test scenarios
  ```
  在 CI 的两个平台上都通过。

| ID | 场景 | 期望结果 |
|---|---|---|
| S1 | 只读问答：`read_only` 模式，模型先调用 `read_file`，再给出回答 | 退出码 0；日志中有 `ToolCalled(read_file)`，Effect 为 `ReadOnly`，没有审批请求，以 `VerifiedComplete` 结束 |
| S2 | 改代码 → 测试 → 修复：`full_auto` 模式，第一次补丁让测试失败，第二次补丁修好 | 文件内容符合预期；日志中有两次测试命令的 Effect，先失败后成功；退出码 0 |
| S3 | 审批：`ask` 模式下分别选择拒绝、本次允许、本会话允许；另外测试没有 TTY 的 headless 情况 | 拒绝时文件没有写入，模型收到拒绝信息；本次允许后，下一次写入仍然询问；本会话允许后不再询问；headless 时自动拒绝；每个决定都写入日志 |
| S4 | 后台进程：`start_process` → `read_process_output` → `stop_process` | 进程被启动和停止；CLI 退出后没有残留进程 |
| S5 | 中断：运行一个长时间命令期间（S5a），以及无在途非幂等 Effect 的慢速响应期间（S5b），分别向 CLI 发送 SIGINT | S5a：子命令与整个进程组被结束（零孤儿）、日志中完整记录 `Prepared → Dispatched → UnknownOutcome` 且无未记录 Effect，按 P0 Effect-First 进入 `AwaitingReconcile`（退出码 4）且未经对账直接续跑仍被阻断；S5b：退出码 130、以 `Interrupted` 结束、零孤儿且无未记录 Effect；两项均通过回放校验 |
| S6 | 崩溃后对账：`NonIdempotentExternal` Effect 处于 `Dispatched` 时，`kill -9` 掉 server；重启后执行对账 → 人工裁决 → 继续 | 外部副作用计数器恰好为 1，证明 Effect 没有被自动重放；turn 先进入 `AwaitingReconcile`，裁决后以 `VerifiedComplete` 结束 |
| S7 | 压缩：把上下文预算设得很小，进行长对话 | 日志中有压缩事件，并记录被替换的 `seq` 范围；mock 收到的后续请求中是摘要而不是旧消息；回放校验通过 |
| S8 | MCP：通过配置挂载一个 stdio MCP 测试 server，模型调用其中的工具 | `ask` 模式下会请求审批（默认按 `NonIdempotentExternal` 处理）；工具结果返回给模型 |
| S9 | 多轮 + 重启：第一轮结束后 CLI 退出；新启动 `hameo exec --session <id>` 继续 | mock 收到的请求中包含第一轮的历史；回放校验通过 |
| S10 | 429 重试：mock 连续两次返回 429 和 `Retry-After: 1`，之后成功 | 退出码 0；日志中有 2 个重试事件；总耗时不少于 2 秒；用量被正确汇总 |
| S11 | 插话：在多步 turn 运行期间发送 steer | mock 收到的下一次请求中包含 steer 消息；日志中，steer 对应的 `UserInput` 事件位于 step 边界 |
| S12 | 指令层：fixture 中有 `AGENTS.md`，并配置了系统提示；两轮之间修改 `AGENTS.md` | mock 收到的请求按规定顺序包含指令；日志中的指令事件带有来源路径和摘要；修改后产生新的事件；回放校验通过 |

#### C6 真实 Provider 套件

- **要求**：
  - 把现有 `crates/host/server/examples/acceptance_live.rs` 中 T1–T6 的等价用例（多步工具调用、只读模式拒绝后恢复、错误的 API key、错误的模型名、网络故障、工具失败与超时保护）改为通过 CLI → server 执行。
  - 对三种协议族，各至少用一个真实模型全部通过。
  - 密钥来自 `.env`（参考 `.env.example`），不能提交到仓库，也不能出现在日志里。
- **验收**：在验收记录中填写 provider、模型、日期、每个用例的结果和会话日志位置。

#### C7 Dogfooding

- **要求**：用 `hameo` 在本仓库中完成至少 10 个真实开发任务，时间跨度至少 3 天，覆盖 macOS 和 Linux。发现的 P0 问题必须全部修复；P1 问题要么修复，要么明确推迟并写明理由。
- **验收**：`docs/release/v0.1.0/dogfooding.md` 中逐条记录任务、会话 ID、结果、发现的问题和处理方式。

### 4.5 门禁 D：文档与承诺（M5）

| ID | 要求 | 验收 |
|---|---|---|
| D1 | `README.md` 和 `README.zh.md` 都覆盖：项目介绍、安装方法（`cargo install hameo-server hameo-cli`）、快速上手、稳定性说明；不再出现"CLI 在独立仓库"的说法（`README.md:44`、`README.zh.md:44`，见 ADR-0015 的后续文档更新） | 两份 README 的章节一一对应；按快速上手的步骤能在干净环境中跑通 |
| D2 | 协议文档 `docs/{en,zh}/protocol.md`（P6）和配置文档 `docs/{en,zh}/configuration.md` 齐全，中英文内容同步 | 文档评审通过；配置文档中的每个配置项都有对应的测试或示例 |
| D3 | rustdoc：库 target 中，除结构体字段和枚举变体以外，没有任何缺失文档的公开项 | 见下方命令，期望没有输出 |
| D4 | 稳定性声明（README 或 `docs/{en,zh}/stability.md`）：Rust API 在 0.x 的 minor 版本之间可能破坏（0.1 → 0.2），0.1.x 补丁版本遵循 cargo 的 semver 规则保持兼容；协议 v1 在 0.1.x 期间只增不破；后续版本必须能读取 v0.1.0 写出的 `session.v1.jsonl` | 把 v0.1.0 生成的 `session.v1.jsonl` 作为测试 fixture 提交，由测试负责读取并做回放校验 |
| D5 | `CHANGELOG.md` 中有 0.1.0 条目 | 发布前评审 |
| D6 | `SECURITY.md`：写明漏洞报告渠道（需要项目所有者提供）、支持的版本，以及默认安全设置（OS 沙箱默认是否开启、默认审批模式、`web_fetch` 的 SSRF 防护）和已知限制 | 发布前评审 |
| D7 | 每个发布包中都有 LICENSE | 同 A5（BF-13） |

D3 的验收命令。单独使用一个 target 目录，避免使主构建缓存失效：

```sh
CARGO_TARGET_DIR=target/missing-docs RUSTFLAGS="-W missing_docs" \
  cargo check --workspace --all-targets --message-format short 2>&1 \
  | rg 'warning: missing documentation for' \
  | rg -v '/(tests|examples)/|src/main\.rs|^xtask/|^crates/apps/e2e/' \
  | rg -v 'missing documentation for (a struct field|a variant)$'
```

基线（2026-12-08）：把最后一行换成 `rg -o 'missing documentation for .*' | sort | uniq -c`，得到 673 个结构体字段、290 个枚举变体和 1 个模块（`crates/host/server/src/transport/mod.rs:3`）。也就是说，基线时 D3 只差这 1 个模块。

## 5. P0 不变量与验收点对照

P0 不变量的定义见 `CONTRIBUTING.md:13`、ADR-0001 §Decisions 2，以及本地工程规范。

| P0 不变量 | 对应的验收点 |
|---|---|
| 状态机合法：`TurnState`、`EffectState` 只能经受控的转换流转；只有经过 `Verifying` 才能进入 `VerifiedComplete` | engine 和 tools 的现有单元测试；S1–S12 的终态；回放校验 |
| 审批和 Monotonic Guards 不可绕过；审批 fail-closed | B3、P9、C3（没有 TTY 时拒绝）、S3、S8 |
| `UnknownOutcome` 状态的 `NonIdempotentExternal` Effect 不能自动重放，必须先对账 | B6、P3、S5、S6（副作用计数器为 1） |
| 验证门禁：有未收敛的 Effect 时不能 `VerifiedComplete` | S2、S6；engine 和 verify 的单元测试 |
| 模型输入可追溯，模型请求可重建；日志可见不等于模型可见；密钥脱敏 | B1、B2、B4、B8；每个场景日志都通过回放校验 |
| 合规与仓库边界：不复制外部代码；不提交密钥和本地规范文件 | `cargo run -p xtask -- verify`（`check-git`）；C6 的密钥要求；发布前评审 |

## 6. 里程碑

| 里程碑 | 内容 | 门禁 | 前置条件 |
|---|---|---|---|
| M0 | 编译与工程健康 | A1–A7 | — |
| M1 | 协议 v1：DTO、Schema、协议文档、一致性测试框架 | P1–P6 的设计和文档，P7 框架 | M0 |
| M2 | Runtime 能力与 server 实现协议 | B1–B9，P1–P9 全部通过 | M1 |
| M3 | 参考 CLI | C1–C4 | M1（可以与 M2 并行，最终验收需要 M2） |
| M4 | 场景与真实 Provider | C5–C7 | M2、M3 |
| M5 | 文档与发布 | D1–D7，§7 发布流程 | M4 |

## 7. 发布流程

1. 确认 §4 全部门禁通过，并完成 §8 的验收记录。
2. 确认版本号一致：workspace 版本（`Cargo.toml:22`）与所有内部依赖的 `version`（BF-12）一致。
3. CHANGELOG 定稿。
4. 运行 `cargo publish --workspace --dry-run`，退出码为 0。
5. 发布到 crates.io。建议使用 `cargo publish --workspace`，由 cargo 计算发布顺序（它如何处理 dev-dependencies：`TODO: verify`）。如果手动发布，按以下顺序进行，这个顺序同时满足普通依赖和 dev-dependencies 的要求：
   `hameo-protocol` → `hameo-llm` → `hameo-session` → `hameo-context` → `hameo-tools` → `hameo-verify` → `hameo-core` → `hameo-eval` → `hameo-storage` → `hameo-llm-providers` → `hameo-host-local` → `hameo-mcp` → `hameo-host-web` → `hameo-server` → `hameo-cli`
6. 打 tag：`git tag -a v0.1.0 -m "Hameo Agent Runtime v0.1.0"`，推送 tag，用 CHANGELOG 的内容创建 GitHub Release。
7. 在 macOS 和 Linux 的干净环境（新的 `CARGO_HOME` 和临时目录）中验证安装：
   ```sh
   cargo install hameo-server hameo-cli --locked
   hameo --version && hameo-server --version
   ```
   两个版本号都必须是 `0.1.0`。然后用真实 Provider 跑一次 `hameo exec`，作为冒烟测试。

## 8. 验收记录模板

发布前，把下表复制到 `docs/release/v0.1.0/acceptance-record.md` 并逐项填写。本文保持为标准，不直接写入记录。

| ID | 结果（通过/失败） | 日期 | 提交 | 证据（命令输出摘要、CI 链接、日志路径） | 验收人 |
|---|---|---|---|---|---|
| A1–A7 | | | | 见 todo-build-fixes.md §6 | |
| B1 | | | | | |
| B2 | | | | | |
| B3 | | | | | |
| B4 | | | | | |
| B5 | | | | | |
| B6 | | | | | |
| B7 | | | | | |
| B8 | | | | | |
| B9 | | | | | |
| P1 | | | | | |
| P2 | | | | | |
| P3 | | | | | |
| P4 | | | | | |
| P5 | | | | | |
| P6 | | | | | |
| P7 | | | | | |
| P8 | | | | | |
| P9 | | | | | |
| C1 | | | | | |
| C2 | | | | | |
| C3 | | | | | |
| C4 | | | | | |
| C5（S1–S12） | | | | | |
| C6 | | | | provider / 模型 / 每个用例的结果 | |
| C7 | | | | dogfooding.md | |
| D1 | | | | | |
| D2 | | | | | |
| D3 | | | | | |
| D4 | | | | | |
| D5 | | | | | |
| D6 | | | | | |
| D7 | | | | | |
| §7 安装验证 | | | | macOS / Linux | |

## 9. 变更记录

| 日期 | 变更 |
|---|---|
| 2026-12-08 | 初版 |
| 2026-12-18 | 依 §0.4「P0 优先」原则澄清 §4.4 S5 中断终态：补充在途 `NonIdempotentExternal` 命令中断按 P0 Effect-First 进入 `UnknownOutcome`/`AwaitingReconcile`（码 4）且无在途非幂等 Effect 时中断返回 `Interrupted`（码 130） |
