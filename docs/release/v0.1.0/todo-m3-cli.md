# v0.1.0 · M3 参考 CLI（`hameo-cli` / `hameo`）执行清单

> 本清单是 [v0.1.0 发布标准](release-standard.md) 中 **里程碑 M3（参考 CLI）** 的执行明细，涵盖门禁 **C1–C4**，以及 [ADR-0015](../../adr/0015-in-repo-reference-cli-over-stdio-json-rpc.md) 决定 1–3、5、7 的工程落地与验收。
>
> **三阶段拆分与交付节奏**：
> - **阶段 M3-A（`M3-01`～`M3-04`）**：`crates/apps/cli` 脚手架与 C1 依赖边界、显式 CLI 参数解析与 8 退出码错误模型、C2 四级 server 查找与 `process_group(0)` / `stderr` 日志 / 三段式零孤儿停机、以及异步双向 JSON-RPC v1 客户端与强制握手。
> - **阶段 M3-B（`M3-05`～`M3-07`）**：C3 Headless 模式 `hameo exec`（文本/`--json` 流分离、无 TTY fail-closed、8 退出码契约、`--session` 续跑与 `SIGINT` 中断），以及 C4 交互行模式（REPL 流式输出与作废提示、4 种审批提示 + `input/request`、运行中 `turn/steer` 与 Ctrl-C 状态机、内置命令 `/exit`、`/sessions`、`/resume <id>`、`/reconcile` 对账-裁决-续跑闭环）。
> - **阶段 M3-C（`M3-08`～`M3-10`）**：`crates/apps/e2e` 可复用 PTY 驱动与 C2/C3/C4 真实二进制端到端验收套件、`justfile`/CI 接入 `hameo-cli`（含 15 包打包校验与双平台 CI 复验）、以及 M3（C1–C4）正式门禁验收定稿。
>
> 相关决策：[ADR-0001](../../adr/0001-core-host-separation-and-foundations.md)、[ADR-0015](../../adr/0015-in-repo-reference-cli-over-stdio-json-rpc.md)、[M0 编译与工程健康修复清单](todo-build-fixes.md)、[M1 协议 v1 契约与测试框架执行清单](todo-m1-protocol.md)、[M2 Runtime 能力与异步双向 Server 执行清单](todo-m2-runtime-and-server.md)。

## 0. 使用方法

- 每个条目（`M3-01`～`M3-10`）均明确列出 **阶段**、**位置**、**设计要点**、**实施内容** 与 **验收**。
- 实施过程中若需改动「位置」以外的文件，须先更新本清单或新增条目再改代码；条目编号固定、不复用，新发现的问题从 `M3-11` 起顺序递增。
- 勾选复选框表示「已实现且验收命令已通过」，并同步在 §6 验收记录表中填写完成日期、阶段/提交号和验收输出摘要。
- **工程与文档红线**：
  - **严格 C1 边界**：在 `[dependencies]`、`[dev-dependencies]`、`[build-dependencies]` 全部依赖段中，`hameo-cli` **仅允许依赖 `hameo-protocol` 这一个 workspace crate**；绝不链接 `hameo-core` 或任何 `crates/host/*` crate，也绝不直接读写 `session.v1.jsonl`（由 `xtask verify` 机械化校验）。
  - **P0 不变量**：无 TTY、非交互流、错误、EOF 或断开连接时，`approval/request` 与 `input/request` 一律 fail-closed 拒绝/取消；严禁明文密钥参数（显式拒绝 `--api-key`）与在错误输出/日志中回显配置/参数值；开启 `#![forbid(unsafe_code)]`，遵守 `unwrap_used` / `expect_used` / `await_holding_lock` 禁止策略。
  - **文档注解约束（A3 / D3）**：`crates/apps/cli/src/lib.rs` 及其子模块中所有新增 `pub` 模块、结构体、枚举、Trait、函数、方法与常量必须附带 rustdoc 注释（D3 仅豁免结构体字段和枚举变体），确保 `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` 与 D3 检查持续零警告。

---

## 1. 基线与核心设计决策

### 基线现状（2026-12-18，M2 完成后：`d1e47c5` / `f27ba70`）

1. **M0 / M1 / M2 已结项**：`hameo-server` 已完整实现协议 v1（11 个客户端方法、`session/event`、`approval/request`、`input/request`、P8 仅 `stderr` 日志、P9 stdin EOF ≤5 秒码 0 优雅停机），`docs/release/v0.1.0/acceptance-record.md` 已登记 `A1–A7`、`B1–B9`、`P1–P9`（其中 CI `Verify (macos-latest)` 因 runner 容量未分配待补跑，本机 macOS arm64 已通过全部本地门禁）。
2. **脚手架已部分预置**：
   - `xtask/src/main.rs:299-304` 已内置 `hameo-cli` 单一 workspace 依赖校验规则；
   - `crates/apps/e2e/src/binary.rs:93` 已预置 `resolve_cli_binary()`（支持 `HAMEO_CLI_BIN` 与 Cargo target profile 目录定位）；
   - 根 `Cargo.toml` 的 `[workspace.dependencies]` 已包含 `portable-pty = "0.9"` 与 `nix = { version = "0.29", default-features = false, features = ["signal"] }`，且均已通过 MSRV 1.89 与 `cargo package` 零 `yanked` 验证。
3. **M3 待建缺口（C1–C4）**：
   - `crates/apps/cli` 尚未创建；workspace 可发布 crate 需从 14 个扩展为 15 个（新增 `hameo-cli`，二进制名 `hameo`）；
   - `justfile`、`.github/workflows/ci.yml` 与 `crates/apps/e2e` 尚未接入 `hameo` 二进制构建、15 包发布校验与 C2/C3/C4（含 PTY）端到端测试。

### 核心设计决策（实施前冻结）

#### D-M3-1：零新增外部依赖与显式 CLI 参数解析（C1、B8）

- **依赖最小化**：`hameo-cli` 仅复用根 `Cargo.toml` 中已实测兼容 MSRV 1.89 且零 `yanked` 的现有依赖：
  - workspace 内部依赖：**仅 `hameo-protocol`**（满足 C1 与 `xtask verify`）；
  - 外部依赖：`serde`、`serde_json`、`thiserror`、`tokio`（`features = ["io-std", "io-util", "macros", "process", "rt-multi-thread", "signal", "sync", "time"]`），以及 `[target.'cfg(unix)'.dependencies]` 下的 `nix`（`features = ["signal"]`）。不引入额外 CLI 解析或终端 raw-mode crate。
- **不污染 `[workspace.dependencies]`**：不在根 `Cargo.toml` 的 `[workspace.dependencies]` 中添加 `hameo-cli`，避免触发 `[workspace.lints.cargo] unused_workspace_dependencies = "deny"`。
- **显式两段式解析**：参照 `crates/host/server/src/config.rs:1907` 的 `ServerCliAction`，手写 `CliAction::parse_from` 与 `CliRequest::resolve() -> Result<CliSpec, CliError>`：
  - **支持动作**：`PrintVersion`（`-V`/`--version` 输出 `hameo <version>`）、`PrintHelp`（`-h`/`--help`）、`Exec(ExecRequest)`（`hameo exec [OPTIONS] <PROMPT>`）与 `Repl(ReplRequest)`（无子命令进入交互行模式）。
  - **全局/透传配置参数**（透传给子进程 `hameo-server`）：`-c/--config <PATH>`、`--provider <KIND>`、`--base-url <URL>`、`--model <MODEL>`、`--api-key-env <VAR>`、`--api-key-file <PATH>`、`--workspace <DIR>`、`--session-dir <DIR>`、`--sandbox-mode <MODE>`、`--os-sandbox <STATE>`、`--log-level <LEVEL>`。
  - **CLI 专属参数**：`--server <PATH>`、`--approval <MODE>`（同时接受兼容别名 `--approval-mode <MODE>`）、`--session <ID>`、`--json`（仅 `exec`）、`--log-file <PATH>`、`-v/--verbose`。
  - **密钥安全校验**：显式拒绝 `--api-key` 明文密钥参数（退出码 `2`），拒绝同时指定 `--api-key-env` 与 `--api-key-file`，所有 CLI 解析错误严禁在错误信息中回显参数值。
  - **审批模式透传规则**：若用户显式指定 `--approval <mode>`，则同时作为 `--approval-mode <mode>` 传给 `hameo-server`，并在 `session/create` / `turn/start` 请求中填入 `approval_mode: Some(...)`；未显式指定则不向服务端或 RPC 传覆盖值，尊重服务端配置文件与已持久化会话的 `approval_mode`。

#### D-M3-2：C2 Server 查找顺序、Unix 进程组隔离与零孤儿停机

- **四级查找顺序**（严格遵循 ADR-0015 决定 3）：
  1. `--server <PATH>`（命令行参数）；
  2. 非空环境变量 `HAMEO_SERVER`；
  3. 与当前运行中的 `hameo` 可执行文件同目录的 `hameo-server`；
  4. `PATH` 中可执行的 `hameo-server`。
  - 当显式传入 `--server` 或设置了非空 `HAMEO_SERVER` 但目标文件不存在或不可执行时，**立即返回连接错误（退出码 `6`）**，绝不静默回退到后续级别，也绝不回退到进程内运行时。
- **Unix 进程组隔离（关键防线）**：`hameo-server` 自身不拦截 `SIGINT`；如果与 `hameo` 处于同一前台进程组，用户在终端或 PTY 按下 Ctrl-C 会把 `SIGINT` 同时发给 `hameo-server` 并将其直接杀掉，导致无法通过 `turn/interrupt` 优雅中断。因此拉起子进程时必须在 `#[cfg(unix)]` 下使用标准库/Tokio 安全 API `Command::process_group(0)`（无需任何 `unsafe` 代码），让 `hameo-server` 进入独立子进程组，终端 `SIGINT` 仅送达 `hameo`，由 `hameo` 发送 JSON-RPC `turn/interrupt` 控制中断与恢复，保证 C4 中断后 server 存活、C3/S5 中断时工具收敛且事件落盘。
- **三段式零孤儿停机**：
  1. **优雅停机**：关闭子进程 `stdin` 写端（触发 `hameo-server` P9 机制：fail-close 挂起审批、取消活跃 turn、落盘并在 5 秒内码 0 退出），等待子进程退出（预算 `5.5s`）；
  2. **温和终止**：若超时仍未退出，在 Unix 上通过 `nix::sys::signal::killpg` 向子进程组发送 `SIGTERM` 并等待 `1s`（非 Unix 使用 `start_kill()`）；
  3. **强制清理**：若仍存活，向子进程组发送 `SIGKILL`（并执行 `child.start_kill()`）且 `wait().await` 彻底回收，防止僵尸或孤儿进程。同时配置 `kill_on_drop(true)`、实现 `Drop` 兜底清理，并在主循环监听 `SIGTERM` 触发同一停机链路。
- **Server `stderr` 路由（P8、C2）**：启动即创建独立异步任务持续排空 `child.stderr`（防止 64 KiB 管道写满阻塞 server）：
  - 默认写入日志文件：优先级为 `--log-file <PATH>` → `$XDG_STATE_HOME/hameo/logs/hameo-server-<pid>.log` → `$HOME/.hameo/logs/hameo-server-<pid>.log` → `std::env::temp_dir()/hameo-logs/hameo-server-<pid>.log`；
  - 传入 `-v/--verbose` 时转发到 CLI 自身的 `stderr`（若同时指定 `--log-file` 则双写）；
  - 内存保留最近 4 KiB 尾部缓冲，供启动失败或握手失败时输出诊断上下文；任何情况下 server `stderr` 不得写入 CLI `stdout`。

#### D-M3-3：C3 8 退出码契约与启动期配置错误/连接错误分界

- 严格遵守 [release-standard.md](release-standard.md) C3 定义的 8 个退出码：

  | 退出码 | 语义 | 触发来源 |
  |---|---|---|
  | `0` | `VerifiedComplete` / 正常退出 | `TurnTerminal::VerifiedComplete`、REPL 正常退出、`--version`、`--help` |
  | `1` | `Failed` / 业务执行失败 | `TurnTerminal::Failed`、与连接无关的运行期 RPC 错误 |
  | `2` | 用法或配置错误 | `CliAction` / `CliRequest::resolve()` 失败、明文 `--api-key`、启动前 server 报告配置无效（码 `2`） |
  | `3` | `VerificationFailed` | `TurnTerminal::VerificationFailed` 或 `-32011` |
  | `4` | `AwaitingReconcile` | `TurnTerminal::AwaitingReconcile`、`-32010`、`--session` 加载时检测到未收敛 Effect |
  | `5` | `MaxStepsReached` | `TurnTerminal::MaxStepsReached` |
  | `6` | 与 server 连接异常 | 找不到 server、`spawn` 失败、握手失败/版本不匹配（`-32003`）、非 JSON-RPC stdout 帧违反 P8、运行期 server 意外退出/断连 |
  | `130` | `Interrupted` | `TurnTerminal::Interrupted` 或运行中捕获 `SIGINT` 完成中断收敛 |

- **启动期码 `2` vs 码 `6` 边界**：若 `hameo-server` 在 `runtime/initialize` 完成前即退出且进程退出码为 `2`、且其 `stderr` 包含配置错误标志（对应 `crates/host/server/src/main.rs:33-34` 的 `"hameo-server configuration error:"`），`hameo` 将其映射为配置错误退出码 `2` 并向 `stderr` 输出精简提示；其他过早退出、非 `2` 退出码、`spawn` 失败或协议版本不匹配（`-32003`）一律返回连接异常退出码 `6`。

#### D-M3-4：C3 `hameo exec` 输出流规范与无 TTY Fail-Closed

- **命令形态**：支持 `hameo exec [OPTIONS] <PROMPT>`（当 `<PROMPT>` 为 `"-"` 时从 `stdin` 读取全文；空白 prompt 或未传 prompt 且 `stdin` 为 TTY 时返回退出码 `2`）。
- **流隔离契约**：
  - **文本模式（默认）**：`stdout` **仅**输出最终回答正文（优先读取 `TurnEnded` 的 `WireTurnTerminal::VerifiedComplete { message }` 文本，若为空则回退本轮最后一条 `AssistantOutput` 文本），避免中间步骤、工具 JSON、审批提示或被重试作废的流式文本污染管道输出；步骤进展、工具调用/结算、审批结果、重试通知、验证失败摘要与 token 用量统一写往 `stderr`。
  - **`--json` 模式**：`stdout` 逐行严格输出协议 v1 的 `WireSessionEventNotification` NDJSON；CLI 自身状态提示与错误信息写往 `stderr`。
- **P6 前向兼容**：遇到 `WireSessionEventPayload::Unknown`、`WireStreamDelta::Unknown` 或 `WireSessionEventNotification::Unknown` 时，文本模式静默忽略，JSON 模式原样序列化透传，绝不报错中断。
- **审批与输入 fail-closed（P0）**：使用标准库 `std::io::IsTerminal` 检测终端状态；若 `!stdin.is_terminal() || !stderr.is_terminal()`、或开启了 `--json`、或 `<PROMPT>` 来自 `stdin` 管道，收到 `approval/request` 立即回复 `WireApprovalDecision::Deny { reason }`，收到 `input/request` 立即回复 `InputRequestResult::Cancelled { reason }`。仅当 `stdin`/`stderr` 均为 TTY 且非 `--json` 时允许在交互提示后响应（遇到 EOF、IO 错误或中断同样 fail-closed 拒绝）。

#### D-M3-5：C4 交互行模式（REPL）并发输入调度、Steer 与 Ctrl-C 状态机

- **并发输入架构**：采用标准行模式（cooked line input），避免引入 raw-mode 终端库及真实终端与 `portable-pty` 之间的差异。由独立 `std::thread` 阻塞读取 `stdin` 并向 `tokio::sync::mpsc::UnboundedSender<StdinEvent>` 推送 `Line(String)` / `Eof`（退出时直接停止等待该线程，避免异步阻塞在 `tokio::io::stdin()`），主循环通过 `tokio::select!` 并行调度：
  1. 服务端 `session/event` 通知；
  2. 服务端入站请求（`approval/request` / `input/request`）；
  3. 用户输入行或 EOF；
  4. `tokio::signal::ctrl_c()` 与（Unix）`SIGTERM`。
- **三态输入路由**：
  - `AwaitingApproval` / `AwaitingInput`：输入行仅用于裁决当前挂起请求（优先级最高，绝不误发为 `turn/steer`）。审批提示清晰展示工具名、`effect_class`、`resource_scope`、`summary` 与可选 `suggested_scope`，支持 4 种决定：`[o]nce`（`AllowOnce`）、`[s]ession`（`AllowSession`）、`[c]scope`（`AllowScope`：确认 `suggested_scope` 或录入 `path_prefix`/`command_prefix`）、`[d]eny`（`Deny`），空输入/无法识别选项/EOF 一律 fail-closed 视为 `Deny`。
  - `RunningTurn`（且无挂起审批/输入）：非空输入行立即发送 `turn/steer`，并在 `stderr` 输出确认；`StreamDelta::Text` 实时流式打印至 `stdout` 并立即 `flush`；收到 `StreamInvalidated` 时在 `stderr` 提示本步草稿已作废，准备接收重试流。
  - `Idle`：以 `/` 开头路由至内置命令；其他非空输入直接发起 `turn/start`。
- **双态 Ctrl-C 状态机（C4）**：
  - **运行态（含正在等待审批输入）**：发送 `turn/interrupt` 请求（`hameo-server` 会同步 fail-close 挂起的 `approval/request` 并以 `Interrupted` 结束当前 turn）；等待 turn 结束回到空闲态并将 `exit_on_next_idle_ctrl_c` 置为 `true`（若在等待中断收敛期间再次按下 Ctrl-C，直接触发强制优雅停机退出，防止卡死）。
  - **空闲态**：若 `exit_on_next_idle_ctrl_c == true`，执行优雅停机并以码 `0` 退出；否则在 `stderr` 提示再按一次 Ctrl-C 或输入 `/exit` 退出，并置 `exit_on_next_idle_ctrl_c = true`。只要收到任何非空输入行或启动新 turn，立即将该标志复位为 `false`。

#### D-M3-6：C4 内置命令与 `/reconcile` 协议闭环

- **必需命令**：
  - `/exit`（别名 `/quit`）：优雅关闭 `hameo-server` 并退出（码 `0`）。
  - `/sessions [limit]`：调用 `session/list`（默认列举最近 20 条），打印 `session_id`、更新时间、事件数、最近 turn 状态与累计 token 用量。
  - `/resume <id>`：调用 `session/load`（支持从头或最新状态恢复摘要），切换当前活跃会话；若返回的 `unsettled_effects` 非空，提示用户执行 `/reconcile` 完成对账。
  - `/reconcile`：完整驱动协议 v1 恢复闭环——调用 `session/load` 定位 `active_turn_id` 与未收敛 Effect → 调用 `turn/reconcile` 尝试自动对账 → 若 `all_settled == false`，逐条展示未收敛 Effect 并交互询问人工裁决（`confirmed_succeeded` / `confirmed_not_applied` / `requires_manual_review`）并发送 `effect/resolve` → 全部收敛后调用 `turn/resume` 并流式输出直至新 `TurnEnded`。
- **辅助命令**：`/help`（显示可用命令）、`/new`（通过 `session/create` 创建并切换至新会话）、`/approval [mode]`（查看或更新后续 `turn/start` 传递的审批模式）。

#### D-M3-7：可复用 PTY 驱动与 M3 / M4 测试分层

- 在 `crates/apps/e2e` 新增 `src/pty.rs`（基于 workspace 已有的 `portable-pty = "0.9"`），封装异步友好的 PTY 会话启动、按正则/子串超时等待输出、输入行/控制字符（如 `\x03` Ctrl-C）与退出码回收。
- 在 `crates/apps/e2e/src/mock_provider.rs` 补充截断流构造器（例如缺失 `response.completed` 的 OpenAI Responses 流），用于端到端触发 `ResponseNotTruncatedVerifier`（验证退出码 `3`）。
- M3 新增 `crates/apps/e2e/tests/cli_e2e.rs` 完整验收门禁 C2、C3、C4；M4 的 12 个离线场景 `tests/scenarios.rs`（C5）、真实 Provider 套件（C6）与 Dogfooding（C7）直接复用该 PTY 与 mock 基础设施。

---

## 2. 阶段与条目总览

| 阶段 | ID | 标题 | 对应门禁 |
|---|---|---|---|
| **M3-A** | M3-01 | `crates/apps/cli`：脚手架、crates.io 元数据、`LICENSE` 链接与 C1 依赖边界 | C1、A5 |
| **M3-A** | M3-02 | `hameo-cli`：显式 CLI 参数解析、8 退出码模型与密钥不回显校验 | C2、C3、B8 |
| **M3-A** | M3-03 | `hameo-cli`：C2 四级 Server 查找、`process_group(0)`、`stderr` 日志与零孤儿停机 | C2、P8 |
| **M3-A** | M3-04 | `hameo-cli`：异步全双工 JSON-RPC v1 客户端、`runtime/initialize` 握手与前向兼容 | C2、P1–P6 |
| **M3-B** | M3-05 | `hameo-cli`：C3 Headless 模式 `hameo exec`（流隔离、无 TTY fail-closed、8 退出码） | C3 |
| **M3-B** | M3-06 | `hameo-cli`：C4 交互行模式核心（流式渲染、4 种审批交互、Steer 与 Ctrl-C 状态机） | C4 |
| **M3-B** | M3-07 | `hameo-cli`：C4 内置命令（`/exit`、`/sessions`、`/resume`、`/reconcile`）与 `main.rs` 装配 | C2、C4 |
| **M3-C** | M3-08 | `crates/apps/e2e`：可复用 `pty.rs`、截断流 Mock 与 C2/C3 真实二进制 e2e 套件 | C2、C3 |
| **M3-C** | M3-09 | `crates/apps/e2e`：C4 PTY 交互行模式端到端冒烟测试 | C4 |
| **M3-C** | M3-10 | `justfile`、双平台 CI 集成与 M3（C1–C4）正式验收定稿 | C1–C4、A5、A7 |

---

## 3. 条目明细

### 阶段 M3-A：脚手架、CLI 配置、子进程模型与双向客户端（C1、C2）

#### M3-01：`crates/apps/cli` 脚手架、发布元数据、`LICENSE` 链接与 C1 依赖边界

- [x] M3-01
- **阶段**：M3-A
- **位置**：`Cargo.toml`、`crates/apps/cli/{Cargo.toml, LICENSE, src/lib.rs, src/main.rs}`
- **设计要点**：按 ADR-0015 决定 1、2、7 建立 `hameo-cli`（二进制 `hameo`），保持可独立编译、打包和发布，并由 `xtask verify` 强制锁定单一 workspace 依赖 `hameo-protocol`。
- **实施内容**：
  1. 在根 `Cargo.toml` 的 `[workspace].members` 加入 `"crates/apps/cli"`（不修改 `[workspace.dependencies]`，防止触发未使用依赖 lint）。
  2. 创建 `crates/apps/cli/Cargo.toml`：继承 workspace 的 `version`、`edition`、`rust-version`、`license`、`repository`、`readme`、`[lints]`，声明 `[[bin]] name = "hameo"`、`description`、`keywords`、`categories`；按 D-M3-1 配置依赖，`hameo-protocol` 为全依赖段唯一的 workspace crate。
  3. 创建符号链接 `crates/apps/cli/LICENSE -> ../../../LICENSE`（与其他可发布包保持一致）。
  4. 创建最小 `src/lib.rs`（`#![forbid(unsafe_code)]`，完整 rustdoc 与 `pub const CLI_VERSION: &str = env!("CARGO_PKG_VERSION");`）与 `src/main.rs` 占位入口。
- **验收**：
  - `cargo run -p xtask -- verify` 与 `cargo run -p xtask -- check-standalone`（包含 `hameo-cli` 共 15 个可发布 crate）通过；
  - 反向验证：临时向 `crates/apps/cli/Cargo.toml` 加入 `hameo-core`，`cargo run -p xtask -- verify` 必须报错退出（验证后立即还原）；
  - `cargo package --list -p hameo-cli` 包含 `LICENSE` 与 `README.md`。

#### M3-02：`hameo-cli` 显式 CLI 参数解析、8 退出码模型与密钥不回显校验

- [x] M3-02
- **阶段**：M3-A
- **位置**：`crates/apps/cli/src/{error.rs, cli.rs, lib.rs}`
- **设计要点**：按 D-M3-1 与 D-M3-3 建立与 `Request::resolve() -> Result<Spec, Error>` 同构的显式解析与错误退出码映射，杜绝隐藏默认值与明文密钥泄露。
- **实施内容**：
  1. 在 `error.rs` 定义 `CliExitCode`（映射 `0 / 1 / 2 / 3 / 4 / 5 / 6 / 130` 为 `std::process::ExitCode`）与分层错误 `CliError`（`thiserror` 驱动，区分用法/配置错误、连接/握手/协议错误、运行期 RPC 错误与中断，并提供 `CliError::exit_code(&self) -> CliExitCode`）。
  2. 在 `cli.rs` 实现 `CliAction`（`PrintVersion` / `PrintHelp` / `Exec(ExecRequest)` / `Repl(ReplRequest)`）、`ServerLaunchRequest`（含全部 server 透传选项及 `--server` / `--log-file` / `--verbose` / `--approval`）、`parse_from` 与 `resolve(cwd)`。
  3. 强制校验：拒绝 `--api-key`（返回退出码 `2`）、拒绝 `--api-key-env` 与 `--api-key-file` 共存、拒绝未知参数与空 prompt；非 UTF-8 或解析失败时严禁回显用户输入的参数值；`--version` 输出 `hameo <version>`。
- **验收**：`cargo test -p hameo-cli` 单元测试覆盖全部命令形态、server 透传参数转换、`--approval` 是否覆写、密钥拒绝与无值回显断言、以及 8 退出码映射。

#### M3-03：`hameo-cli` C2 四级 Server 查找、`process_group(0)`、`stderr` 日志与零孤儿停机

- [x] M3-03
- **阶段**：M3-A
- **位置**：`crates/apps/cli/src/{discovery.rs, process.rs, lib.rs}`
- **设计要点**：按 D-M3-2 实现确定性四级查找、Unix 子进程组隔离、`stderr` 日志分流与三段式停机，确保正常退出、Ctrl-C、出错均不留孤儿 `hameo-server`。
- **实施内容**：
  1. 在 `discovery.rs` 实现 `resolve_server_binary_with`（接收可注入的 `--server`、env 查找器、`current_exe` 路径与 `PATH`）及生产入口 `resolve_server_binary`：严格按 `--server` → `HAMEO_SERVER` → 同目录 → `PATH` 顺序解析；校验可执行权限；前两级显式配置无效时直接报错（码 `6`）不回退。
  2. 在 `process.rs` 实现 `ServerProcess::spawn`：使用 `tokio::process::Command` 配置 `Stdio::piped()`、Unix 下 `process_group(0)`、以及 `kill_on_drop(true)`；拼接服务端配置覆写参数；启动独立 `stderr` 排空任务将日志写入日志文件（按 `--log-file` → `$XDG_STATE_HOME` → `$HOME` → `temp_dir` 解析）并在 `--verbose` 时转发至 CLI `stderr`（同时保留最近 4 KiB 尾部缓冲）。
  3. 实现 `ServerProcess::shutdown()` 三段式停机（关闭 `stdin` → 等待 `5.5s` → `killpg(SIGTERM)` `1s` → `killpg(SIGKILL)` + `wait`）及 `Drop` 兜底，提供启动期退出码 `2` 配置错误识别辅助。
- **验收**：`cargo test -p hameo-cli` 单元测试覆盖 4 级查找优先级、显式覆盖失效不回退、`stderr` 日志路径回退规则及 `ServerProcess` 参数构造。

#### M3-04：`hameo-cli` 异步全双工 JSON-RPC v1 客户端、`runtime/initialize` 握手与前向兼容

- [x] M3-04
- **阶段**：M3-A
- **位置**：`crates/apps/cli/src/{rpc.rs, lib.rs}`
- **设计要点**：基于 `hameo_protocol` 的 `parse_ndjson_line` 与 `wire::v1` 实现严格双向 NDJSON 客户端，强制 `runtime/initialize` 握手并完整支持并发中断、双向请求与未知事件容忍。
- **实施内容**：
  1. 在 `rpc.rs` 实现 `RpcClient`（基于泛型 `AsyncRead` / `AsyncWrite` 便于 `tokio::io::duplex` 离线测试）：独立 writer 任务（串行写入 NDJSON 行）与 reader 任务（使用 `parse_ndjson_line` 校验每行，`Response` 按 `RpcId` 唤醒 `oneshot`，`Notification` 推送至事件通道，`Request` 推送至入站服务端请求通道，遇到非法 JSON/协议违规帧立即向通道报告协议违规 → 退出码 `6`）。
  2. 实现 `initialize()`（发送 `ClientInfo { name: "hameo-cli", version: CLI_VERSION }`、`protocol_version: PROTOCOL_VERSION_V1` 与 `ClientCapabilities { supports_approval_requests: true, supports_input_requests: true, supports_stream_deltas: true }`，校验服务端返回版本 `major == 1`）。
  3. 实现剩余 10 个客户端方法的强类型异步封装（`ping`、`session_create`、`session_list`、`session_load`、`turn_start`、`turn_interrupt`、`turn_steer`、`turn_reconcile`、`effect_resolve`、`turn_resume`）及回复服务端请求方法（`send_response` / `send_error`）；将 `-32010` 映射至码 `4`、`-32011` 映射至码 `3`、传输/断连映射至码 `6`。
- **验收**：基于 `tokio::io::duplex` 的离线单元测试覆盖正常握手、主版本不匹配拒绝（码 `6`）、并发 `turn/start` + `turn/interrupt`、双向 `approval/request` / `input/request`、`Unknown` 事件容忍及非法帧触发码 `6`。

---

### 阶段 M3-B：Headless `exec` 与交互行模式 REPL（C3、C4）

#### M3-05：`hameo-cli` C3 Headless 模式 `hameo exec`

- [x] M3-05
- **阶段**：M3-B
- **位置**：`crates/apps/cli/src/{exec.rs, render.rs, approval_prompt.rs, lib.rs}`
- **设计要点**：按 D-M3-3 与 D-M3-4 实现非交互单轮执行，保证 `stdout` 输出纯洁（默认仅最终回答、`--json` 仅 NDJSON）、无 TTY 强制 fail-closed 拒绝与精确 8 退出码。
- **实施内容**：
  1. 在 `render.rs` 实现 `TurnEnded` 终态到 `CliExitCode` 的确定性映射、文本回答提取（`VerifiedComplete { message }` 优先，回退最后一次 `AssistantOutput`）、进度摘要格式化（工具/审批/重试/压缩/验证/用量写往 `stderr`）与 `WireSessionEventNotification` `--json` NDJSON 行输出。
  2. 在 `approval_prompt.rs` 实现通用审批与输入策略裁决器：当非交互（`!stdin_is_tty || !stderr_is_tty` 或 `--json` 或 prompt 来自管道 `stdin`）时直接回复 `WireApprovalDecision::Deny` 与 `InputRequestResult::Cancelled`；仅交互 TTY 文本模式才提示人工选择。
  3. 在 `exec.rs` 实现完整执行流：启动与握手（识别启动前码 `2` 配置错误）→ 若传 `--session` 则调用 `session/load`（存在 `unsettled_effects` 则停机并返回码 `4`），否则 `session/create` → 调用 `turn/start` → `tokio::select!` 循环监听事件、入站 `approval/request`/`input/request`、与 `SIGINT`/`SIGTERM`（收到信号发送 `turn/interrupt`、等待 `TurnEnded` 后优雅停机返回码 `130`）→ 完成后执行 `ServerProcess::shutdown()` 并返回对应退出码。
- **验收**：基于 mock RPC 流（`tokio::io::duplex`）的离线单元测试覆盖全部 8 个退出码（`0`/`1`/`2`/`3`/`4`/`5`/`6`/`130`）、文本模式 `stdout` 仅含最终回答、`--json` 仅含 NDJSON、`Unknown` 事件容忍及无 TTY 自动 fail-closed 拒绝。

#### M3-06：`hameo-cli` C4 交互行模式核心（流式渲染、审批交互、Steer 与 Ctrl-C 状态机）

- [x] M3-06
- **阶段**：M3-B
- **位置**：`crates/apps/cli/src/{repl.rs, approval_prompt.rs, render.rs, lib.rs}`
- **设计要点**：按 D-M3-5 实现响应迅捷的行模式事件循环，确保正在运行 `turn` 时 `stdin` 输入作为 `turn/steer`、挂起审批时输入绝不误发 steer，且 Ctrl-C 精确切换中断与退出状态。
- **实施内容**：
  1. 在 `repl.rs` 建立 REPL 状态机（`Idle` / `RunningTurn` / `AwaitingApproval` / `AwaitingInput` + `exit_on_next_idle_ctrl_c`），在独立阻塞读线程读取用户行并与服务端事件/请求、`ctrl_c()`、`SIGTERM` 在同一 `tokio::select!` 中协调调度。
  2. 在 `render.rs` 补充 REPL 流式渲染：即时输出 `StreamDelta::Text` 至 `stdout` 并 flush；收到 `StreamInvalidated` 时向 `stderr` 输出作废提示并重置当前步流标记；在 `TurnEnded` 时补打换行、状态摘要与 token 用量，并在 `AwaitingReconcile` 时提示执行 `/reconcile`。
  3. 在 `approval_prompt.rs` 实现完整的 4 选 1 交互审批提示（`[o]nce` / `[s]ession` / `[c]scope` / `[d]eny`，`AllowScope` 支持一键确认 `suggested_scope` 或手动收窄路径/命令前缀，空行/无效字符/EOF 默认安全拒绝）与 `input/request` 交互提示（支持 `choices` 与取消）。
  4. 实现运行态输入发送 `turn/steer` 及双态 Ctrl-C 状态机（运行中按 Ctrl-C 发 `turn/interrupt` 保持 server 存活并在回空闲后置位二次确认；空闲再按 Ctrl-C 优雅退出）。
- **验收**：基于内存输入流 + `tokio::io::duplex` 的离线单元测试覆盖多轮对话流式输出、4 种审批选择与非法输入 fail-closed、运行中输入触发 `turn/steer` 与挂起审批时不误发 steer、以及双态 Ctrl-C 状态转移。

#### M3-07：`hameo-cli` C4 内置命令与 `main.rs` 入口装配

- [x] M3-07
- **阶段**：M3-B
- **位置**：`crates/apps/cli/src/{commands.rs, repl.rs, main.rs, lib.rs}`
- **设计要点**：按 D-M3-6 实现全部必需与辅助内置命令，特别是 `/reconcile` 对账-人工裁决-续跑闭环；完成 `main.rs` 真实异步主入口装配。
- **实施内容**：
  1. 在 `commands.rs` 实现命令解析与调度：
     - `/exit`（`/quit`）：退出循环并优雅关闭 server；
     - `/sessions [limit]`：调用 `session/list` 格式化输出会话列表与累计 token 用量；
     - `/resume <id>`：调用 `session/load` 切换活跃会话并展示摘要/未收敛 Effect 警示；
     - `/reconcile`：串联 `session/load` → `turn/reconcile` → 若 `!all_settled` 则逐条交互询问 `ReconcileOutcome` 并发送 `effect/resolve` → 全部收敛后调用 `turn/resume` 并流式渲染直至新终态；
     - `/help`、`/new`、`/approval [mode]`。
  2. 在 `main.rs` 串接 `CliAction::parse_from`、`CliRequest::resolve`、`ServerProcess::spawn`、`RpcClient::initialize`、分派 `exec` / `repl`，以及全局 `SIGTERM` / 错误清理链路，返回规范的 8 退出码。
- **验收**：`cargo test -p hameo-cli` 单元测试覆盖命令解析、`/sessions`、`/resume` 与 `/reconcile` 完整多步恢复流转；`cargo build -p hameo-cli` 编译零警告。

---

### 阶段 M3-C：真实二进制 / PTY 端到端验收与 CI 定稿（C1–C4、A5、A7）

#### M3-08：`crates/apps/e2e` 新增可复用 `pty.rs` 与 C2/C3 真实二进制 e2e 套件

- [x] M3-08
- **阶段**：M3-C
- **位置**：`crates/apps/e2e/{Cargo.toml, src/lib.rs, src/pty.rs, src/mock_provider.rs, tests/cli_e2e.rs}`
- **设计要点**：按 D-M3-7 构建真实的 `hameo` → `hameo-server` → `MockSseServer` 端到端测试基础设施，在不依赖 API key 的前提下逐项实证 C2 与 C3 门禁。
- **实施内容**：
  1. 在 `crates/apps/e2e/Cargo.toml` 启用 workspace 既有的 `portable-pty` 与（Unix）`nix` 依赖，在 `src/lib.rs` 导出新模块 `pty`。
  2. 新增 `crates/apps/e2e/src/pty.rs`：封装真实 PTY 子进程启动、非阻塞累积输出缓冲区、超时等待期望文本、写入按键/控制字节（含 `\x03` Ctrl-C）与退出码读取。
  3. 在 `crates/apps/e2e/src/mock_provider.rs` 新增截断 SSE 构造器（例如缺失 `response.completed` 的 OpenAI Responses 流）用于端到端触发 `VerificationFailed`。
  4. 新增 `crates/apps/e2e/tests/cli_e2e.rs` 覆盖：
     - **C2**：`--server` → `HAMEO_SERVER` → 同目录 → `PATH` 四级查找顺序；`hameo --version` 输出；server `stderr` 默认落日志文件与 `--verbose` 转发且绝不污染 CLI `stdout`；通过临时 wrapper 脚本记录真实 `hameo-server` PID，在正常退出与 `SIGINT` 中断后分别断言 `kill(pid, 0) == ESRCH` 零孤儿残留。
     - **C3**：`hameo exec` 文本模式（`stdout` 仅终答）与 `--json`（NDJSON）；`--session <id>` 跨进程续跑；`--approval ask` 无 TTY 自动拒绝且日志留痕；全部 8 个退出码（`0`/`1`/`2`/`3`/`4`/`5`/`6`/`130`）逐一端到端触发与断言。
- **验收**：`cargo build -p hameo-server -p hameo-cli && cargo test -p hameo-e2e --test cli_e2e` 中 C2 与 C3 用例全通过。

#### M3-09：`crates/apps/e2e` C4 PTY 交互行模式端到端冒烟测试

- [x] M3-09
- **阶段**：M3-C
- **位置**：`crates/apps/e2e/tests/cli_e2e.rs`
- **设计要点**：使用真实 PTY 驱动编译后的 `hameo` 二进制与 `hameo-server`、Mock SSE Provider 交互，验证 C4 全部用户可见交互与进程生命周期。
- **实施内容**：
  1. 在真实 PTY 中启动 `hameo`，完成 **两轮连续对话**（流式输出展示、第二轮 Mock 请求体确认包含第一轮历史）。
  2. 在 `ask` 模式下触发一次工具调用审批提示，在 PTY 中交互选择允许（覆盖 `once` 或 `session`/`scope`）并校验工具实际执行与日志审计记录。
  3. 启动一个慢速响应 turn，期间向 PTY 发送 `\x03`（Ctrl-C），断言当前 turn 以 `Interrupted` 结束、回到空闲提示符且 `hameo-server` 保持存活可继续问答；随后触发空闲 Ctrl-C 或 `/exit` 退出，并验证无残留 `hameo-server` 进程。
  4. 补充 PTY 用例覆盖运行中输入触发 `turn/steer`、`/sessions`、`/resume <id>` 与 `/reconcile` 对账-人工裁决-续跑闭环。
- **验收**：`cargo build -p hameo-server -p hameo-cli && cargo test -p hameo-e2e --test cli_e2e` 全部通过（无忽略、无静默跳过）。

#### M3-10：`justfile`、双平台 CI 集成与 M3（C1–C4）正式验收定稿

- [x] M3-10
- **阶段**：M3-C
- **位置**：`justfile`、`.github/workflows/ci.yml`、`docs/release/v0.1.0/acceptance-record.md`、`docs/release/v0.1.0/todo-m3-cli.md`
- **设计要点**：将 `hameo-cli` 的构建、测试与 15 包发布检查正式纳入本地流水线与双平台 GitHub Actions CI，并完成 M3 正式验收登记（同时补记 M2-17 待补跑的 macOS CI 验证）。
- **实施内容**：
  1. 更新 `justfile`：`test` 目标构建 `-p hameo-server -p hameo-cli`；新增 `cli-e2e` 目标（构建 `-p hameo-server -p hameo-cli` 并运行 `cargo test -p hameo-e2e --test cli_e2e`）并接入 `verify` 依赖链。
  2. 更新 `.github/workflows/ci.yml`：新增 `Build hameo-server and hameo-cli and run Gate C CLI e2e suite` 步骤；在 `cargo package` 元数据/`LICENSE`/`README.md` 校验循环中加入 `hameo-cli`（覆盖全部 15 个可发布 crate）。
  3. 按 §5 全量执行本地验证命令（含 C1 反向验证、D3 零缺失检查与独立 `CARGO_TARGET_DIR` 15 包 `cargo package`）。
  4. 推送至 GitHub 确认 `Verify (ubuntu-latest)`、`Verify (macos-latest)` 与 `MSRV (1.89)` 全部绿色（同步消除 `P7` 的 macOS CI 待补备注），并更新 `docs/release/v0.1.0/acceptance-record.md` 中的 `C1`–`C4` 行与本清单 §6 验收记录。
- **验收**：§5 全部命令与双平台 CI 全绿，M3 门禁 `C1–C4` 正式结项。

---

## 4. 阶段执行顺序

严格按 **`M3-A`（`M3-01`～`M3-04`）→ `M3-B`（`M3-05`～`M3-07`）→ `M3-C`（`M3-08`～`M3-10`）** 推进，确保每个阶段完成后 workspace 始终处于可编译、全测试通过、无警告且兼容 MSRV 1.89 的健康状态。

---

## 5. 全量验证命令清单

每阶段结束及 M3 整体完成后，在干净工作区依次执行以下命令，全部退出码必须为 0：

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings -W clippy::redundant_clone
cargo build -p hameo-server -p hameo-cli
HAMEO_REQUIRE_LIVE_HOST_TESTS=1 cargo test --workspace
cargo test -p hameo-e2e --test conformance
cargo test -p hameo-e2e --test cli_e2e
cargo run -p xtask -- verify
cargo run -p xtask -- schemas --check
cargo run -p xtask -- check-standalone
cargo check -p hameo-protocol --features schema
cargo check --workspace --lib --bins
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
cargo +1.89 check --workspace --all-targets
```

附加检查：
- `cargo check --workspace --all-targets 2>&1 | rg '^warning'` 无任何输出；
- D3 缺失文档检查（独立 `CARGO_TARGET_DIR=target/missing-docs`）无任何输出；
- C1 反向验证：临时向 `crates/apps/cli/Cargo.toml` 添加 `hameo-core` 依赖，`cargo run -p xtask -- verify` 必须以非零状态失败（验证后还原）；
- M3 完成后（使用独立 `CARGO_TARGET_DIR`）：`cargo package --workspace --exclude xtask --exclude hameo-e2e` 退出码为 0（15 个可发布包均无 `yanked` 依赖且全部包含 `LICENSE` 与 `README.md`），且双平台 CI（`ubuntu-latest`、`macos-latest`、`MSRV 1.89`）全绿。

---

## 6. 验收记录

| ID | 完成日期 | 阶段 / 提交 | 验收输出摘要 | 验收人 |
|---|---|---|---|---|
| M3-01 | 2026-12-18 | `M3-A` | `xtask verify`（含 C1 反向验证：临时加 `hameo-core` 依赖精准拦截）、`xtask check-standalone`（15 包全 ok）、`cargo package`（15 包零 `yanked`）与 `cargo package --list -p hameo-cli`（含 `LICENSE`/`README.md`）全通过；`./target/debug/hameo --version` 输出 `hameo 0.1.0` | AI (Antigravity) |
| M3-02 | 2026-12-18 | `M3-A` | `cargo test -p hameo-cli`（`error::tests` 3 + `cli::tests` 5 passed）：覆盖全部 8 退出码、`CliAction` 解析与 `--` 分隔符、`ServerLaunchRequest::resolve()`、`--approval` 透传/省略、密钥拒绝（`--api-key`/冲突来源）及参数值零回显 | AI (Antigravity) |
| M3-03 | 2026-12-18 | `M3-A` | `cargo test -p hameo-cli`（`discovery::tests` 2 + `process::tests` 3 passed）：覆盖 4 级 server 查找优先级与显式覆盖不回退、`stderr` 日志路径回退与 4 KiB 尾部缓冲、真实进程 `process_group(0)` / EOF 退出 / `SIGTERM`→`SIGKILL` 升级零残留与启动期码 2/6 分类 | AI (Antigravity) |
| M3-04 | 2026-12-18 | `M3-A` | `cargo test -p hameo-cli`（`rpc::tests` 5 passed）：基于 `tokio::io::duplex` 覆盖 `runtime/initialize` 与主版本拒绝（码 6）、全部 11 客户端方法、并发 `turn/start`+`turn/interrupt`、双向 `approval/request`/`input/request`（含 `-32602` 自动响应）、P6 未知事件/增量/通知容忍、P8 污染（码 6）与 `-32010`/`-32011`/`-32013` 退出码映射 | AI (Antigravity) |
| M3-05 | 2026-12-18 | `M3-B` | `cargo test -p hameo-cli`（`exec::tests` 5 + `render::tests` 2 + `approval_prompt::tests` 3 passed）：基于 `tokio::io::duplex` 覆盖全部 8 个退出码（`0`/`1`/`2`/`3`/`4`/`5`/`6`/`130`）、文本模式 `stdout` 仅终答与 `--json` NDJSON、P6 `Unknown` 容忍、`--session` 未收敛阻断（码 4）、无 TTY/`--json`/管道输入自动 fail-closed 拒绝与 `SIGINT` 中断收敛（码 130） | AI (Antigravity) |
| M3-06 | 2026-12-18 | `M3-B` | `cargo test -p hameo-cli`（`repl::tests` 4 passed）：覆盖 `StreamDelta::Text` 实时流式渲染与 `StreamInvalidated` 作废重试恢复、4 种审批选择（含 2 步/单行 `AllowScope`）与 `input/request` 交互、运行态输入 `turn/steer`（挂起审批时绝不误发 steer）、非 TTY fail-closed 与双态 Ctrl-C 状态机（运行中 `turn/interrupt` 保活、挂起二连按码 130、空闲提示后二次退出码 0） | AI (Antigravity) |
| M3-07 | 2026-12-18 | `M3-B` | `cargo test -p hameo-cli`（`commands::tests` 3 passed）与真实二进制冒烟校验：覆盖 `/exit`、`/quit`、`/help`、`/new`、`/sessions`、`/resume`、`/approval` 与 `/reconcile`（`session/load`→`turn/reconcile`→交互 `effect/resolve`→`turn/resume` 及 `RequiresManualReview` 跳过）；`hameo --version`/`--help`/`--api-key`（码 2 零回显）/无效 `--server`（码 6）全通过且编译零警告 | AI (Antigravity) |
| M3-08 | 2026-12-18 | `M3-C` / `db71f8b` | 新增 `crates/apps/e2e/src/pty.rs`（`PtySession` + `pty::tests` 1 passed）、`mock_provider.rs` 截断流/分段慢速 SSE 构造器及 `tests/cli_e2e.rs`（C2/C3 4 用例：`c2_version_flags_and_four_tier_server_discovery`、`c2_server_stderr_log_routing_verbose_and_zero_orphan_on_normal_and_sigint`、`c3_exec_text_json_stdin_prompt_session_resume_and_headless_approval_deny`、`c3_exec_all_eight_exit_codes_end_to_end` 全通过） | AI (Antigravity) |
| M3-09 | 2026-12-18 | `M3-C` / `db71f8b` | `tests/cli_e2e.rs` 3 项真实 PTY 用例（`c4_pty_two_turns_interactive_approval_ctrl_c_interrupt_and_zero_orphan`、`c4_pty_steer_sessions_and_resume`、`c4_pty_reconcile_resolve_and_resume_closed_loop`）通过：覆盖两轮历史、4 种/缓存审批、`Ctrl-C` 中断保活+空闲双按退出、运行中 `turn/steer`、`/new`/`/sessions`/`/resume`/`/reconcile` 闭环及零孤儿校验；`cli_e2e` 7/7 passed | AI (Antigravity) |
| M3-10 | 2026-12-18 | `M3-C` / `db71f8b` | 更新 `justfile`（`cli-e2e` 接入 `verify`）与 `.github/workflows/ci.yml`（新增 Gate C `cli_e2e` 步骤并扩展 15 包校验）；全量本地验证通过（`cli_e2e` 7/7、`conformance` 8/8、`HAMEO_REQUIRE_LIVE_HOST_TESTS=1 cargo test --workspace` 335/335、`fmt`/`clippy`/`xtask verify` 含 C1 反向校验/`schemas --check`/`check-standalone` 15/15/`cargo doc -D warnings`/D3 零缺失/`+1.89`/`cargo package` 15 包零警告）；GitHub Actions run [50209790814](https://github.com/TuJinSAMA/hameo-agent-runtime/actions/runs/50209790814)（`Verify (ubuntu-latest)`、`Verify (macos-latest)`、`MSRV (1.89)`）全绿并已登记 [acceptance-record.md](acceptance-record.md) | AI (Antigravity) |

---

## 7. 变更记录

| 日期 | 变更 |
|---|---|
| 2026-12-18 | 初版：制定 M3 参考 CLI 三阶段执行清单（`M3-01`～`M3-10`），冻结 7 项核心设计决策（`D-M3-1`～`D-M3-7`）并对齐门禁 `C1–C4` 与 `ADR-0015` |
| 2026-12-18 | 完成阶段 M3-A（`M3-01`～`M3-04`）实施与全量验证：`HAMEO_REQUIRE_LIVE_HOST_TESTS=1 cargo test --workspace`（310 passed，含 `hameo-cli` 18 passed）、`conformance`（8/8 passed）、`fmt`/`clippy`/`xtask verify`（含 C1 反向验证）/`schemas --check`/`check-standalone`（15 crates）/`doc -D warnings`/D3 零缺失/`cargo package`（15 包零 `yanked`）/`+1.89` 全绿 |
| 2026-12-18 | 完成阶段 M3-B（`M3-05`～`M3-07`）实施与全量验证：`HAMEO_REQUIRE_LIVE_HOST_TESTS=1 cargo test --workspace`（327 passed，含 `hameo-cli` 35 passed）、`conformance`（8/8 passed）、`fmt`/`clippy`/`xtask verify`/`schemas --check`/`check-standalone`（15 crates）/`doc -D warnings`/D3 零缺失/`+1.89`/零编译器警告全绿 |
| 2026-12-18 | 完成阶段 M3-C（`M3-08`～`M3-10`，提交 `db71f8b`）及 M3 整体结项：新增 `pty.rs` 与 `cli_e2e`（7/7 passed）、接入 `justfile`/CI、`HAMEO_REQUIRE_LIVE_HOST_TESTS=1 cargo test --workspace`（335 passed）、`conformance`（8/8 passed）、`cargo package`（15 包全通过）、双平台 CI run [50209790814](https://github.com/TuJinSAMA/hameo-agent-runtime/actions/runs/50209790814)（`ubuntu-latest`、`macos-latest`、`MSRV 1.89`）全绿，门禁 `C1–C4` 正式验收通过 |
