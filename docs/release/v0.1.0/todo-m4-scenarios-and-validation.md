# v0.1.0 · M4 场景验证、真实 Provider 套件与 Dogfooding 执行清单

> 本清单是 [v0.1.0 发布标准](release-standard.md) 中 **里程碑 M4（场景与真实 Provider）** 的执行明细，涵盖门禁 **C5（离线场景 S1–S12）**、**C6（真实 Provider CLI 套件）** 与 **C7（Dogfooding）**，并对 **B1 / B3 / B4 / B5 / B6 / B9 / P3** 在 [acceptance-record.md](acceptance-record.md) 中遗留的「CLI 场景待 M4」项完成端到端实证闭环。
>
> **三阶段拆分与交付节奏**：
> - **阶段 M4-A（`M4-01`～`M4-05`）**：离线场景基础设施补齐（`mock_provider.rs` 补齐 OpenAI Chat / Anthropic 工具调用 SSE 与 `MockSseServer::start_with_handler` 动态处理器、`crates/apps/e2e/src/replay.rs` 统一回放与脱敏校验模块、`crates/host/local-env/src/process.rs` `execute_prepared_command` Unix `process_group(0)` + `killpg` 进程组清理加固）、完整离线场景 `crates/apps/e2e/tests/scenarios.rs`（**S1–S12** + 全量 `DeterministicReplayChecker` 回放校验）、以及 `justfile`/双平台 CI 集成与 C5 验收。
> - **阶段 M4-B（`M4-06`～`M4-07`）**：C6 真实 Provider CLI 验收套件实现（`crates/apps/e2e/src/bin/live_cli_acceptance.rs`，完整 CLI 化 [acceptance_live.rs](../../../crates/host/server/examples/acceptance_live.rs) 的 T1–T6，走真实 `hameo` → `hameo-server` 链路），以及针对 **OpenAI Responses / OpenAI Chat Completions / Anthropic Messages** 三种协议族各至少 1 个真实模型执行实跑与证据登记。
> - **阶段 M4-C（`M4-08`～`M4-09`）**：C7 Dogfooding 执行与记录（`docs/release/v0.1.0/dogfooding.md`，用 `hameo` 在本仓库完成 ≥10 个真实开发任务、跨度 ≥3 个自然日、覆盖 macOS 与 Linux、全部 P0 归零与 P1 修复或书面推迟说明），以及 M4（C5–C7）全量复验与 [acceptance-record.md](acceptance-record.md) 定稿。
>
> 相关决策：[ADR-0001](../../adr/0001-core-host-separation-and-foundations.md)、[ADR-0015](../../adr/0015-in-repo-reference-cli-over-stdio-json-rpc.md)、[M0 编译与工程健康修复清单](todo-build-fixes.md)、[M1 协议 v1 契约与测试框架执行清单](todo-m1-protocol.md)、[M2 Runtime 能力与异步双向 Server 执行清单](todo-m2-runtime-and-server.md)、[M3 参考 CLI 执行清单](todo-m3-cli.md)。

## 0. 使用方法

- 每个条目（`M4-01`～`M4-09`）均明确列出 **阶段**、**位置**、**设计要点**、**实施内容** 与 **验收**。
- 实施过程中若需改动「位置」以外的文件，须先更新本清单或新增条目再改代码；条目编号固定、不复用，新发现的问题从 `M4-10` 起顺序递增。
- 勾选复选框表示「已实现且验收命令已通过」，并同步在 §6 验收记录表中填写完成日期、阶段/提交号和验收输出摘要。
- **工程与安全红线**：
  - **严格 C1 边界不可退化**：`crates/apps/cli/Cargo.toml` 全依赖段仍仅允许依赖 `hameo-protocol` 这一个 workspace crate（绝不为测试便利引入任何 `core` 或 `host` 依赖），由 `xtask verify` 持续拦截；所有 C5 场景与 C6 套件必须通过外部真实的 `hameo` 与 `hameo-server` 二进制运行。
  - **零静默跳过（C5）**：离线场景 `S1`–`S12` 绝不因环境差异静默 `return` 跳过；若环境不满足，场景必须明确失败并写明原因；除 `127.0.0.1` 回环外严禁访问外网且无需任何 API key。
  - **全量回放校验与密钥隔离（P0）**：C5 每个场景（含 `S5`、`S6`、`S7`、`S12` 等所有场景）及 C6 的 T1/T2/T6 结束后，必须读取落盘的 `session.v1.jsonl` 通过 `DeterministicReplayChecker` 零差异验证；C6/C7 真实密钥仅来自本地 `.env`（gitignored），严禁提交 `.env` 或将真实密钥写入 `session.v1.jsonl`、server `stderr` 日志、`dogfooding.md` 或 `acceptance-record.md`。
  - **Workspace Lint、MSRV 与文档门禁**：保持 `#![forbid(unsafe_code)]`，非测试路径（含 `crates/apps/e2e/src/replay.rs` 与 `crates/apps/e2e/src/bin/live_cli_acceptance.rs`）严禁 `unwrap()` / `expect()`，遵守 `[workspace.lints.cargo]` 的 `unused_dependencies = "deny"` / `unused_workspace_dependencies = "deny"`，保持 MSRV `1.89`、`RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` 与 D3 零缺失文档全绿。

---

## 1. 基线与核心设计决策

### 基线现状（2026-12-18，M3 完成后：`db71f8b` / `afd8a5f`）

1. **M0 / M1 / M2 / M3 已验收结项**：`A1–A7`、`B1–B9`、`P1–P9`、`C1–C4` 均已通过并登记至 [acceptance-record.md](acceptance-record.md)，CI run [50209790814](https://github.com/TuJinSAMA/hameo-agent-runtime/actions/runs/50209790814) 在 `Verify (ubuntu-latest)`、`Verify (macos-latest)`、`MSRV (1.89)` 三条作业全绿；`crates/apps/e2e` 已具备 `binary.rs`、`mock_provider.rs`、`rpc_client.rs` 与可复用真实 PTY 驱动 `pty.rs`（`cli_e2e.rs` 7/7、`conformance.rs` 8/8 通过）。
2. **基线缺口 1（`mock_provider.rs` 工具调用 SSE 与动态请求处理能力不足）**：
   - `crates/apps/e2e/src/mock_provider.rs`（`openai_responses_tool_call_sse` 位于第 344 行）当前仅提供 OpenAI Responses 的工具调用 SSE 构造器，缺少 `openai_chat_tool_call_sse` 与 `anthropic_messages_tool_call_sse`，无法支撑 **S1** 要求对三种协议族分别走通 `read_file` 工具调用的离线端到端验收；
   - `MockSseServer::start`（第 124 行）仅接收静态 FIFO `Vec<ScriptedHttpResponse>` 队列，无法读取前置工具返回给模型的动态字段（例如 **S4** 中 `start_process` 在运行时生成的 `proc-<uuid>` 形式 `process_id`，后续 `read_process_output` / `stop_process` 必须携带该动态 ID）。
3. **基线缺口 2（`hameo-e2e` 回放校验模块缺失）**：
   - `crates/apps/e2e/Cargo.toml` 当前仅在 `[dev-dependencies]` 中引用 `hameo-session`，尚未引入 workspace 既有的 `hameo-context` 与 `hameo-eval`，也缺少供 `tests/scenarios.rs` 与 C6 二进制共用的 `src/replay.rs`（封装 `session.v1.jsonl` 解析、`DeterministicReplayChecker` 校验与密钥脱敏断言）。
4. **基线缺口 3（`LocalProcessRunner` 缺少 Unix 子进程组隔离）**：
   - `crates/host/local-env/src/process.rs:195-244` 的 `execute_prepared_command`（支撑 `run_command` 工具）当前直接 `cmd.spawn()`，未像 `process_session.rs:754` 与 `crates/apps/cli/src/process.rs:133` 那样在 Unix 下设置 `process_group(0)`，取消或超时仅 `child.kill().await`。当 **S5** 运行 `sh -c "echo $$ ... && sleep 30"` 并收到 `SIGINT` 时，若不以进程组为单位发送 `killpg(SIGKILL)`，包装 shell 退出的同时可能遗留子孙进程成为孤儿。
5. **基线缺口 4（S5 中断语义与 P0 Effect-First 的实测对齐差异）**：
   - `RunCommandTool`（`crates/host/local-env/src/tools/process_tool.rs:79`）显式声明为 `EffectClass::NonIdempotentExternal`；
   - 依据已落盘的 P0 引擎状态机：当 `NonIdempotentExternal` 工具执行期间收到 `turn/interrupt`（`SIGINT`），`crates/core/engine/src/tool_batch.rs:1031-1051` 会将该 Effect 转入 `EffectState::UnknownOutcome`，随后 `crates/core/engine/src/loop_driver.rs:1665-1683` 将 turn 暂停在 `TurnState::AwaitingReconcile`（对应 `hameo exec` 退出码 `4`，与 `docs/{en,zh}/protocol.md §5` 及 `crates/core/eval/tests/agent_loop_e2e.rs:1882, 2205` 一致）；
   - 仅当无在途 `NonIdempotentExternal` Effect（如模型流式输出期、或仅存在 `ReadOnly`/`IdempotentWrite` 工具）收到 `SIGINT` 时，turn 才以 `TurnState::Interrupted`（退出码 `130`）结束；
   - 对照 [release-standard.md](release-standard.md)：§4.4 S5 行期望「长时间命令期间向 CLI 发送 `SIGINT` → 退出码 `130`、`Interrupted`」，同时 §5 表格又将 S5 列为 `UnknownOutcome`（不能自动重放）的 P0 验收点，因此需要在实施 M4-A 前通过 `D-M4-2` 明确决策路径。

### 核心设计决策（实施前冻结）

#### D-M4-1：离线测试基础设施扩充与零新增外部依赖

- **扩展 `crates/apps/e2e/src/mock_provider.rs`**：
  - 保留既有 `MockSseServer::start(Vec<ScriptedHttpResponse>)` 不变，新增 `MockSseServer::start_with_handler(Arc<dyn Fn(usize, &RecordedHttpRequest) -> ScriptedHttpResponse + Send + Sync>)`（入参为 0-based 请求序号与解析后的入站请求），使多步工具场景（如 S4 动态提取 `process_id`）无需预先写死动态 ID；
  - 新增并严格对齐真实协议解析器的工具调用 SSE 构造器：
    - `openai_chat_tool_call_sse(completion_id, call_id, name, arguments_json)`：严格对齐 `crates/host/llm-providers/src/openai_chat.rs:799-855`（带 `index: 0`、`id`、`function.name`、`function.arguments` 的 `delta.tool_calls` + `finish_reason: "tool_calls"` + `usage` + `data: [DONE]`）；
    - `anthropic_messages_tool_call_sse(message_id, call_id, name, input_json)`：严格对齐 `crates/host/llm-providers/src/anthropic.rs:691-835`（`message_start` → `content_block_start(type: "tool_use")` → `content_block_delta(type: "input_json_delta", partial_json)` → `content_block_stop` → `message_delta(stop_reason: "tool_use")` → `message_stop`）。
- **接入回放模块 `crates/apps/e2e/src/replay.rs`（`lib.rs` 导出）**：
  - 在 `crates/apps/e2e/Cargo.toml` 的 `[dependencies]` 接入 workspace 既有的 `hameo-session`、`hameo-context`、`hameo-eval`（移除 `[dev-dependencies]` 重复项，不引入任何新外部 crate，继续保持 `publish = false` 与零 `unused_dependencies`）；
  - 提供非测试路径可复用（无 `unwrap`/`expect`）的辅助接口：
    - `read_session_jsonl_envelopes(path) -> Result<Vec<SessionEventEnvelope>, ReplayHarnessError>`（校验首行 `format == "hameo-session-jsonl"` 且 `version == 1`）；
    - `verify_session_replay(events) -> Result<ReplayCheckResult, ReplayHarnessError>`（调用 `DeterministicReplayChecker::verify_requests(events, &LinearContextAssembler, &AcceptEligibleCurator)`，要求 `steps_checked >= 1 && is_clean()`）；
    - `assert_no_secret_leaked(secret, paths)`（扫描 `session.v1.jsonl`、server 日志文件与文本输出确认零密钥残留）。

#### D-M4-2：S5 中断语义（P0 优先裁决，需在 M4-A 开工前确认）与 `LocalProcessRunner` Unix 进程组清理加固

- **`LocalProcessRunner` 进程组加固（`crates/host/local-env/src/process.rs`）**：
  - `hameo-host-local` 的 `[target.'cfg(unix)'.dependencies]` 已引入 `nix`。在 `execute_prepared_command` 中于 `#[cfg(unix)]` 下使用 `cmd.process_group(0)` 为每次 `run_command` 分配独立子进程组；
  - 在 `cancel.cancelled()` 与超时分支中，先通过 `nix::sys::signal::killpg` 向该 `pgid` 发送 `Signal::SIGKILL` 彻底终结子进程及其全部孙进程，再 `child.kill().await` 与 `child.wait().await` 完成回收；补充离线单元测试验证 `sh -c` 派生休眠孙进程在取消/超时后均不可达（`ESRCH`）。
- **S5 中断语义决策（待用户确认，推荐按 `release-standard.md §0.4`「P0 优先」执行）**：
  - **推荐方案（P0 Effect-First 一致，不改核心状态机契约）**：将 S5 拆分为两个互补断言并入同一测试或相邻子用例：
    - `S5a（长时间 run_command 期间 SIGINT — P0 UnknownOutcome 与零未记录 Effect）`：启动 `run_command` 执行 `sh -c` 写出子进程 PID 后 `sleep 30`，收到 `SIGINT` 后通过 `turn/interrupt` 触发 `cancel.cancel()`，断言：① `run_command` 子进程及孙进程全部被终结（`ESRCH`）、`hameo-server` 零孤儿；② JSONL 中 `run_command` Effect 完整记录 `Prepared → Dispatched → UnknownOutcome`（绝无未记录或悬空 Effect）；③ 遵循 P0 Effect-First 规则，`TurnEnded` 停在 `TurnState::AwaitingReconcile`（`hameo exec` 返回退出码 `4`），且再次 `hameo exec --session <id>` 未经对账直接续跑仍被码 `4` 阻断；④ 回放校验通过；
    - `S5b（无在途 NonIdempotentExternal Effect 期间 SIGINT — 退出码 130 与 Interrupted）`：在慢速模型 SSE 流或仅只读阶段发送 `SIGINT`，断言：① `hameo exec` 返回退出码 `130`；② JSONL 记录 `TurnState::Interrupted`；③ `hameo-server` 零孤儿且无未记录 Effect；④ 回放校验通过；
    - 于 `M4-05` 按 `release-standard.md §0.4` 在 [release-standard.md](release-standard.md) S5 行与 §9 变更记录中正式登记该「P0 优先」澄清（无需修改 `protocol.md §5` 或已验收的引擎不变量）。
  - **备选方案（修改核心引擎）**：允许在途 `NonIdempotentExternal` 被取消时在 `UnknownOutcome` 下仍直接收束为 `TurnState::Interrupted`（退出码 `130`），并同步修改 `session/load` / `turn/resume` 契约允许从带未收敛 Effect 的 `Interrupted` 恢复。该方案会改动已通过 M2 验收的 `protocol.md §5`、`loop_driver.rs:830` 与 `agent_loop_e2e.rs:1882, 2205`，代价较高且不建议采用。

#### D-M4-3：C5 离线场景 S1–S12 工程设计矩阵（全部走真实 `hameo` → `hameo-server` → `MockSseServer`）

| ID | 驱动模式与配置重点 | Mock 剧本与动作序列 | 关键断言与回放校验 |
|---|---|---|---|
| **S1** | `hameo exec` × **3 协议族**（`openai_responses` / `openai_chat_completions` / `anthropic_messages`）；`sandbox_mode = "read_only"`，`approval = "read_only"` | Step 1 调用 `read_file` 读取工作区种子文件；Step 2 根据文件内容给出终答 | 每种协议族均退出码 `0`、`stdout` 仅含终答；JSONL 含 `ToolCalled(read_file)`、`EffectClass::ReadOnly`、0 条 `ApprovalRequested`、`TurnState::VerifiedComplete`；`verify_session_replay` 通过；零孤儿 |
| **S2** | `hameo exec`；`sandbox_mode = "workspace_write"`，`approval = "full_auto"`；fixture 内置 `target.txt` 与自包含校验脚本 `check.sh`（避免嵌套 `cargo test` 拖慢或受外网/锁影响） | Step 1 `apply_patch` 写入错误值 → Step 2 `run_command("sh check.sh")` 失败 → Step 3 `apply_patch` 修复为正确值 → Step 4 `run_command("sh check.sh")` 成功 → Step 5 总结 | 工作区 `target.txt` 内容符合预期；JSONL 含 2 条 `run_command` Effect（按序先 `EffectState::Failed` 后 `EffectState::Succeeded`）；退出码 `0`（`VerifiedComplete`）；`verify_session_replay` 通过 |
| **S3** | PTY REPL（`approval = "ask"`）+ 无 TTY `hameo exec --approval ask` | PTY 内顺序执行 4 次 `write_file`：① `[d]eny` 拒绝 → ② `[o]nce` 允许（验证下一次仍询问）→ ③ `[s]ession` 本会话允许 → ④ 第 4 次直接通过 `CachedGrant` 写入不询问；另跑无 TTY `hameo exec --approval ask` 触发写入 | ① 被拒文件未创建且模型后续请求收到拒绝信息；②③④ 每次审批均在 JSONL 写入 `ApprovalRequested` 与 `ApprovalDecided`（含 `Deny` / `AllowOnce` / `AllowSession` / `CachedGrant`）；无 TTY `exec` 自动 `Deny`（`FailClosedNonInteractive` 语义）且文件未创建；两次日志均通过 `verify_session_replay` |
| **S4** | `hameo exec` + `MockSseServer::start_with_handler`；`workspace.enable_background_processes = true`（`config.rs:164` 默认 `false`），`approval = "full_auto"` | Step 1 `tool_search`（`query = "process"`, `namespace = "process"`）激活延迟进程工具（`tools/mod.rs:106`）→ Step 2 `start_process`（`pipe` 模式运行写入 `bg.pid`、输出 `BG_READY` 后 `sleep 30` 的脚本）→ Step 3 动态处理器从请求消息解析 `proc-...` ID 并发起 `read_process_output` → Step 4 `stop_process` → Step 5 完成 | `read_process_output` 结果包含 `BG_READY`；`bg.pid` 对应进程与 `hameo-server` 在 CLI 退出后均为 `ESRCH` 零残留；退出码 `0`；`verify_session_replay` 通过 |
| **S5** | `hameo exec` + `SIGINT`（按 `D-M4-2` 执行 `S5a` 与 `S5b`） | `S5a`：`run_command` 启动写入 `cmd.pid`（含子进程）并 `sleep 30` 的脚本，在位期间发 `SIGINT`；`S5b`：慢速流期间发 `SIGINT` | `S5a`：子进程及进程组与 `hameo-server` 全终止（`ESRCH`）、`run_command` 记录 `UnknownOutcome`（无未记录 Effect）、退出码 `4`（或按确认方案）；`S5b`：退出码 `130`、`Interrupted`、无未记录 Effect；两者均通过 `verify_session_replay` |
| **S6** | 无 TTY `hameo exec` 触发崩溃 + 无 TTY `hameo exec --session` 验证阻断 + PTY `/resume` + `/reconcile` | 挂载写出调用次数文件 `count.txt` 与 `started.flag` 并阻塞的 stdio MCP 测试 server；`Dispatched` 后 `SIGKILL` 杀掉 `hameo-server`；重启用 `exec --session` 验证码 `4`；再进 PTY 执行 `/resume` → `/reconcile` → 人工裁决 → `turn/resume` 至终答 | `count.txt` 行数始终严格为 `1`（零重放）；先 `AwaitingReconcile`（码 `4`），人工裁决并 `turn/resume` 后以 `VerifiedComplete` 结束；`verify_session_replay` 通过 |
| **S7** | `hameo exec --session` 多轮（或 PTY REPL 多轮）；`[runtime.context_budget]` 设为极小阈值（如 `context_window_tokens = 96`、`reserve_output_tokens = 16`、`trigger_threshold_percent = 50`、`keep_recent_messages = 2`、`max_summary_bytes = 256`，驱动内置 `DeterministicLocalCompactor`） | 使用带有唯一早期金丝雀标记文本的多轮较长对话，触发预算阈值压缩，之后再续一轮对话 | JSONL 含 `ContextCompacted` 且记录 `replaced_from_seq`～`replaced_to_seq` 与 `summary_source`；Mock 后续收到的 HTTP 请求体包含摘要文本且不再包含被替换早期消息的金丝雀原文；`verify_session_replay` 零差异 |
| **S8** | PTY REPL；`[[mcp_servers]]` 挂载本地 stdio MCP 测试 server，**显式省略 `effect_policy`**（验证默认 `McpEffectPolicy::DefaultNonIdempotent`）；`approval = "ask"` | 先若 MCP 工具按配置为 `AlwaysLoaded`（或通过 `always_loaded_tools` 暴露）直接调用 MCP 工具，触发 `approval/request`，PTY 输入 `o` 放行，Step 2 返回含有 MCP 返回结果的终答 | JSONL `ApprovalRequested` 中该 MCP 工具 `effect.effect_class == EffectClass::NonIdempotentExternal`；PTY 交互确认后 MCP 工具实际执行且结果回传模型；终答包含预期值；`verify_session_replay` 通过 |
| **S9** | 两次独立 `hameo exec` 进程（第 1 次 `--json` 读取 `session_id`，确认退出后启动第 2 次 `--session <id>`） | Turn 1 回复包含唯一识别令牌的答案；CLI 与 `hameo-server` 完全退出后，Turn 2 发起新提问 | Mock 第 2 次 HTTP 请求体中明确包含 Turn 1 的用户提示与助手回复；两个进程退出后均零孤儿；最终 `session.v1.jsonl` 通过 `verify_session_replay` |
| **S10** | `hameo exec`；Mock 前两次返回 HTTP `429` + `Retry-After: 1` | Request 1 → `429`（`Retry-After: 1`）；Request 2 → `429`（`Retry-After: 1`）；Request 3 → `200 OK` SSE（含固定 `input_tokens`/`output_tokens`） | 退出码 `0`；总耗时 `>= 2s`；JSONL 含恰好 2 条 `ProviderRetry`（`status_code == Some(429)`、`retry_after_ms == Some(1000)`）；`TurnEnded.usage` 精确汇总真实成功尝试的 token 用量；`verify_session_replay` 通过 |
| **S11** | PTY REPL；工具文件门控同步 | Step 1 调用写出 `ready.flag` 并轮询 `release.flag` 的脚本/工具；测试等到 `ready.flag` 后在 PTY 发送 steer 文本并等待 `[steer]` 回执，再写入 `release.flag` 放行 Step 1，模型于 Step 2 给出终答 | Mock 收到的第 2 次 HTTP 请求体中包含 steer 文本；JSONL 中 `UserInput { source: Some(UserInputSource::Steer) }` 严格位于 Step 1 `StepEnded` 之后、Step 2 `ModelRequestDispatched` 之前（step 边界）；`verify_session_replay` 通过 |
| **S12** | 两次 `hameo exec`（`--session <id>` 跨轮）；fixture 内建独立 `.git/` 目录阻止向上逃逸到主仓库，配置 `[instructions] enabled = true`、`system_prompt = "..."`、`include_environment = true` | Turn 1 使用初始 `AGENTS.md`（v1）；Turn 1 结束后覆写 `AGENTS.md` 为 v2；Turn 2 继续同一会话 | Mock 请求消息严格按 `SystemPrompt` → `ProjectFile(AGENTS.md)` → `Environment` → `UserInput` 顺序排列；JSONL `InstructionLoaded` 带 `source_locator` 路径与 `sha256` 摘要；修改后产生新 `InstructionLoaded` 事件且摘要改变、Mock 第 2 轮请求体现 v2 内容；`verify_session_replay` 通过 |

#### D-M4-4：C6 真实 Provider CLI 套件设计（`live-cli-acceptance`）

- 将 [acceptance_live.rs](../../../crates/host/server/examples/acceptance_live.rs)（直接调用 Rust `AgentRuntimeBuilder`）等价迁移为 `crates/apps/e2e/src/bin/live_cli_acceptance.rs`（`[[bin]] name = "live-cli-acceptance"`），**全部用例通过真实 `hameo` → `hameo-server` 链路执行**：
  - 支持 `--env-file <PATH>`（默认自动定位仓库根 `.env`）、`--profile <openai_responses|openai_chat|anthropic>`（优先读取协议族专属前缀变量，如 `HAMEO_OPENAI_RESPONSES_*` / `HAMEO_OPENAI_CHAT_*` / `HAMEO_ANTHROPIC_*`，缺省回退通用 `HAMEO_*`，便于对三大协议族逐一实跑）、`--only t1,t2,...`、`--log-dir <DIR>`（保留 `session.v1.jsonl` 与 server stderr 日志供验收登记）。
  - 用例对齐 `T1–T6`：
    - `T1`：多步 `read_file` → `write_file`（`--approval full_auto`、`--sandbox-mode workspace_write`），校验文件内容、≥2 个 `Succeeded` Effect、回放零差异、日志与产物零密钥泄露；
    - `T2`：`--sandbox-mode read_only` 下要求先尝试 `write_file` 再读 `info.txt`，校验文件未改动、`AuditNote(tool_denied)`、`ToolSettled(is_error: true)`、退出码 `0` 与回放零差异；
    - `T3`：临时配置中 `api_key_file` 指向无效密钥，运行 `hameo exec` 校验退出码 `1`、`TurnState::Failed`、0 次 `ProviderRetry`、跳过 `VerificationGate`，且错误信息与日志绝不含真实或无效密钥泄漏；
    - `T4`：临时配置指定不存在模型名，运行 `hameo exec` 校验退出码 `1`、`TurnState::Failed`、0 次 `ProviderRetry`、跳过 `VerificationGate`；
    - `T5`：临时配置显式设 `retry_policy.max_retries = 0`、`connect_timeout_ms = 1000/600`、`stream_idle_timeout_ms = 1000`，分别探活 `http://127.0.0.1:1` 与 `http://192.0.2.1:81`，校验均在 `<3s` 内返回退出码 `1` 并报传输错误；
    - `T6`：`T6a` 真实模型调用不存在命令 `hameo_missing_cmd_acceptance`（退出码 `0`、`EffectState::Failed`、回放零差异）；`T6b` 启动本地 loopback `MockSseServer` 通过 `hameo exec` 触发 `run_command("sleep", ["5"], timeout_ms: 150)` 在 `<2s` 超时返回退出码 `4`（`AwaitingReconcile`），再通过 PTY `hameo` `/resume` → `/reconcile` → `confirmed_not_applied` → `turn/resume` 收敛至 `VerifiedComplete` 且回放零差异。
- 仅在 `.env.example` 补充可选三协议族环境变量注释，保持既有默认变量完全兼容；在 `crates/host/server/examples/acceptance_live.rs` 顶部补充指向 `live-cli-acceptance`（Gate C6）的说明注释。

#### D-M4-5：C7 Dogfooding 执行与记录规范（`docs/release/v0.1.0/dogfooding.md`）

- 严格满足 [release-standard.md §4.4 C7](release-standard.md#L375-L379) 三项硬指标：
  1. 使用 `hameo`（交叉覆盖 `hameo exec` 与交互行模式 REPL）在本仓库中完成 **≥10 个真实开发任务**（建议覆盖代码阅读与分析、文档同步、单元测试补全、xtask/脚本诊断、bug 修复或小重构）；
  2. 记录的自然日时间跨度 **≥3 天**；
  3. 运行环境同时覆盖 **macOS** 与 **Linux**。
- 在 `docs/release/v0.1.0/dogfooding.md` 按统一模板逐条登记：`任务 ID（DF-01..DF-10+）`、`日期`、`OS/架构`、`Provider/模型`、`CLI 模式`、`Session ID`、`任务内容`、`结果`、`发现问题与分级（P0 / P1 / P2）`、`处置结果（修复提交号 / 离线回归测试 / P1 书面推迟依据）`。
- 收敛规则：任何 **P0 问题必须全部修复并补充离线回归测试**；**P1 问题要么修复，要么在 `dogfooding.md` 明确记录推迟原因与目标版本**；所有从 C7 新增的修复或延期记录同步以 `M4-10+` 登记在本清单或 `dogfooding.md` 中，且记录文件严禁包含任何真实 API key。

#### D-M4-6：本地流水线与双平台 CI 接入（C5）

- `justfile` 新增 `scenarios` 目标（`cargo build -p hameo-server -p hameo-cli && cargo test -p hameo-e2e --test scenarios`）并纳入 `verify` 依赖链；
- `.github/workflows/ci.yml` 新增 `Build hameo-server and hameo-cli and run Gate C5 offline scenarios suite` 步骤，使 macOS 与 Linux 双平台 CI 每次运行均强制验证全部 S1–S12 离线场景。

---

## 2. 阶段与条目总览

| 阶段 | ID | 标题 | 对应门禁 |
|---|---|---|---|
| **M4-A** | M4-01 | `hameo-e2e` 与 `hameo-host-local`：SSE/动态 Mock、回放模块与 Unix 进程组清理加固 | C5、B1、P0 |
| **M4-A** | M4-02 | `crates/apps/e2e/tests/scenarios.rs`：实现场景 S1–S4 及回放校验 | C5、B3、B5、B9 |
| **M4-A** | M4-03 | `crates/apps/e2e/tests/scenarios.rs`：实现场景 S5–S8 及回放校验 | C5、B3、B4、B6、B9、P3 |
| **M4-A** | M4-04 | `crates/apps/e2e/tests/scenarios.rs`：实现场景 S9–S12 及回放校验 | C5、B1、B5、B6 |
| **M4-A** | M4-05 | `justfile`、双平台 CI 集成、S5 变更登记与门禁 C5 验收 | C5、A7 |
| **M4-B** | M4-06 | `crates/apps/e2e`：实现 C6 真实 Provider CLI 验收二进制 `live-cli-acceptance` | C6 |
| **M4-B** | M4-07 | 三大协议族真实模型全量实跑（T1–T6）与 C6 验收记录登记 | C6 |
| **M4-C** | M4-08 | C7 Dogfooding：双平台 ≥10 真实任务、≥3 天跨度、P0/P1 收敛与 `dogfooding.md` | C7 |
| **M4-C** | M4-09 | M4 全量回归复验与 [acceptance-record.md](acceptance-record.md) 正式结项定稿 | C5–C7、B1–B9、P3、A1–A7 |

---

## 3. 条目明细

### 阶段 M4-A：离线场景 S1–S12 基础设施、场景实现与 CI 集成（C5）

#### M4-01：`hameo-e2e` 与 `hameo-host-local` 基础设施补齐

- [x] M4-01
- **阶段**：M4-A
- **位置**：`crates/host/local-env/src/process.rs`、`crates/apps/e2e/{Cargo.toml, src/lib.rs, src/mock_provider.rs, src/replay.rs}`
- **设计要点**：按 `D-M4-1` 与 `D-M4-2` 补齐三协议族工具调用 SSE、动态请求处理、离线回放与脱敏共享模块，以及 `LocalProcessRunner` 的 Unix 子进程组孤儿清理防线。
- **实施内容**：
  1. 在 `crates/host/local-env/src/process.rs` 的 `execute_prepared_command` 中于 `#[cfg(unix)]` 下调用 `cmd.process_group(0)`，在 `cancel.cancelled()` 与超时路径先调用 `nix::sys::signal::killpg(..., Signal::SIGKILL)` 清理整个子进程组后再回收 `child`，并新增离线单元测试验证 `sh -c` 派生孙进程取消/超时后为 `ESRCH`。
  2. 在 `crates/apps/e2e/Cargo.toml` 的 `[dependencies]` 加入 `hameo-session`、`hameo-context`、`hameo-eval`（移除 `[dev-dependencies]` 重复项）。
  3. 在 `crates/apps/e2e/src/mock_provider.rs` 新增 `MockSseServer::start_with_handler`、`openai_chat_tool_call_sse` 与 `anthropic_messages_tool_call_sse`（并补充离线单元测试校验三者分别被 `OpenAiChatCompletionsProvider` / `AnthropicMessagesProvider` 解析或触发完整工具调用）。
  4. 新增 `crates/apps/e2e/src/replay.rs`（`src/lib.rs` 导出）提供 `read_session_jsonl_envelopes`、`verify_session_replay`（内置 `steps_checked >= 1 && is_clean()` 断言）及 `assert_no_secret_leaked`。
- **验收**：
  - `cargo test -p hameo-host-local`、`cargo test -p hameo-e2e --lib` 与 `cargo clippy --workspace --all-targets -- -D warnings -W clippy::redundant_clone` 全通过；
  - `cargo run -p xtask -- verify` 与 `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` 通过。

#### M4-02：`crates/apps/e2e/tests/scenarios.rs` 实现场景 S1–S4 及回放校验

- [x] M4-02
- **阶段**：M4-A
- **位置**：`crates/apps/e2e/tests/scenarios.rs`
- **设计要点**：按 `D-M4-3` 在独立集成测试目标 `scenarios` 中落地 S1（三协议族只读问答）、S2（改代码 → 测试失败 → 修复成功）、S3（交互四态审批与无 TTY fail-closed）与 S4（后台进程全生命周期及零残留）。
- **实施内容**：
  1. 建立场景共享夹具（`ScenarioFixture`、自包含本地 stdio MCP 测试脚本与工作区 `.git/` 隔离辅助、统一进程回收断言及 `verify_session_replay` 收尾校验）。
  2. 实现 **S1**（分别覆盖 `openai_responses`、`openai_chat_completions`、`anthropic_messages` 三个测试或子阶段）：`read_only` 模式调用 `read_file`，断言退出码 `0`、`ToolCalled(read_file)`、`EffectClass::ReadOnly`、0 条审批请求、`VerifiedComplete` 与回放干净。
  3. 实现 **S2**：`full_auto` 模式通过 `apply_patch` 与 `run_command("sh check.sh")` 完成「坏补丁测试失败 → 好补丁修复成功」，断言最终文件、两条先 `Failed` 后 `Succeeded` 的 `run_command` Effect、退出码 `0` 与回放干净。
  4. 实现 **S3**：PTY REPL `ask` 模式下分别验证 `[d]eny`、`[o]nce`、`[s]ession` 与第 4 次缓存直通，外加无 TTY `hameo exec --approval ask` 自动拒绝；断言文件写入状态、全部 `ApprovalRequested`/`ApprovalDecided` 审计事件及双份日志回放干净。
  5. 实现 **S4**：开启 `enable_background_processes = true`，通过 `tool_search` → `start_process` → 动态 Mock 解析 `process_id` 发起 `read_process_output` → `stop_process`，断言后台子进程（`bg.pid`）与 `hameo-server` 退出后均为 `ESRCH` 零残留及回放干净。
- **验收**：`cargo build -p hameo-server -p hameo-cli && cargo test -p hameo-e2e --test scenarios s`（S1–S4 用例）全部通过，零静默跳过。

#### M4-03：`crates/apps/e2e/tests/scenarios.rs` 实现场景 S5–S8 及回放校验

- [x] M4-03
- **阶段**：M4-A
- **位置**：`crates/apps/e2e/tests/scenarios.rs`
- **设计要点**：按 `D-M4-2` 与 `D-M4-3` 落地 S5（`SIGINT` 中断与进程组零残留）、S6（`kill -9` 崩溃 → `turn/reconcile` → `effect/resolve` → `turn/resume` 零重放）、S7（极小上下文预算触发确定性压缩与回放）及 S8（stdio MCP 默认 `NonIdempotentExternal` 审批）。
- **实施内容**：
  1. 实现 **S5**：覆盖 `S5a`（运行 `run_command` 期间发送 `SIGINT`，断言子进程与孙进程均 `ESRCH`、`hameo-server` 零孤儿、JSONL 无未记录 Effect 且按 `D-M4-2` 进入终态）与 `S5b`（慢速响应流期间 `SIGINT`，断言退出码 `130`、`TurnState::Interrupted`、零孤儿、无未记录 Effect），两子用例均通过 `verify_session_replay`。
  2. 实现 **S6**：挂载写 `count.txt` 与阻塞的 stdio MCP 测试 server，`Dispatched` 后 `SIGKILL` 杀掉 `hameo-server`；先后验证 `hameo exec --session <id>` 退出码 `4` 且计数器保持 `1`，再于 PTY REPL 执行 `/resume` → `/reconcile` → 人工裁决 → `turn/resume` 至 `VerifiedComplete`，断言外部调用计数器始终恰好为 `1` 且回放干净。
  3. 实现 **S7**：配置极小 `[runtime.context_budget]` 进行多轮含唯一早期金丝雀原文的长对话，断言 JSONL 含 `ContextCompacted`（带 `replaced_from_seq`～`replaced_to_seq` 与 `summary_source`）、Mock 后续请求体包含摘要而不包含早期原文，且 `verify_session_replay` 零差异。
  4. 实现 **S8**：配置 `[[mcp_servers]]` 挂载 stdio MCP 测试 server 并省略 `effect_policy`，在 PTY `ask` 模式下调用 MCP 工具，断言 `ApprovalRequested` 声明为 `NonIdempotentExternal`、交互允许后工具执行并将结果回传给模型、最终答案一致且回放干净。
- **验收**：`cargo build -p hameo-server -p hameo-cli && cargo test -p hameo-e2e --test scenarios` 中 S5–S8 用例全部通过。

#### M4-04：`crates/apps/e2e/tests/scenarios.rs` 实现场景 S9–S12 及回放校验

- [x] M4-04
- **阶段**：M4-A
- **位置**：`crates/apps/e2e/tests/scenarios.rs`
- **设计要点**：按 `D-M4-3` 落地 S9（跨进程 `--session` 多轮续跑）、S10（两次 `429` + `Retry-After: 1` 重试与用量汇总）、S11（多步运行中 `turn/steer` step 边界注入）及 S12（指令层固定顺序与两轮间修改 `AGENTS.md` 检测）。
- **实施内容**：
  1. 实现 **S9**：Turn 1 `hameo exec --json` 退出后确认零孤儿，Turn 2 `hameo exec --session <id>` 继续对话；断言 Mock 第 2 次请求包含第 1 轮历史，最终日志通过 `verify_session_replay`。
  2. 实现 **S10**：Mock 连续 2 次返回 `429` + `Retry-After: 1` 后第 3 次返回 `200 OK` SSE；断言退出码 `0`、总耗时 `>= 2s`、JSONL 含 2 条 `ProviderRetry`（`status_code: Some(429)`、`retry_after_ms: Some(1000)`）、`TurnEnded.usage` 与汇总用量精确匹配且回放干净。
  3. 实现 **S11**：利用工具文件门控让 Step 1 挂起在执行窗口内，PTY 输入 steer 并等待 `[steer]` 回执后放行 Step 1；断言 Mock Step 2 请求包含 steer 文本、JSONL 中 `UserInput { source: Some(Steer) }` 严格位于 Step 1 `StepEnded` 与 Step 2 `ModelRequestDispatched` 之间且回放干净。
  4. 实现 **S12**：fixture 根目录初始化 `.git/` 与 `AGENTS.md` v1、配置 `[instructions]`；第 1 轮后更新 `AGENTS.md` 为 v2 再以 `--session` 跑第 2 轮；断言 Mock 请求按 `SystemPrompt` → `ProjectFile` → `Environment` → `UserInput` 顺序组装、`InstructionLoaded` 携带来源路径与 `sha256` 摘要、修改后新增事件且第 2 轮请求体现 v2 内容、回放干净。
- **验收**：`cargo build -p hameo-server -p hameo-cli && cargo test -p hameo-e2e --test scenarios` 全部 12 场景（S1–S12，14+ 测试用例）一次通过，零忽略、零静默跳过。

#### M4-05：`justfile`、双平台 CI 集成、S5 变更登记与门禁 C5 验收

- [x] M4-05
- **阶段**：M4-A
- **位置**：`justfile`、`.github/workflows/ci.yml`、`docs/release/v0.1.0/release-standard.md`、`docs/release/v0.1.0/todo-m4-scenarios-and-validation.md`
- **设计要点**：按 `D-M4-6` 与 `D-M4-2` 将 Gate C5 正式纳入本地与双平台 CI 流水线；若 `D-M4-2` 采用 P0 优先方案，同步在 `release-standard.md` §4.4 S5 行与 §9 变更记录登记澄清。
- **实施内容**：
  1. 在 `justfile` 新增 `scenarios` 目标并加入 `verify` 依赖列表。
  2. 在 `.github/workflows/ci.yml` 新增 `Build hameo-server and hameo-cli and run Gate C5 offline scenarios suite` 步骤。
  3. 按已确认的 `D-M4-2` 方案同步更新 `docs/release/v0.1.0/release-standard.md`（若采纳推荐方案，补充 S5a/S5b 期望结果与 §9 变更记录）。
  4. 执行 §5 全量本地离线验证并推送至 GitHub，确认 `Verify (ubuntu-latest)`、`Verify (macos-latest)` 与 `MSRV (1.89)` 全部绿色，在 §6 登记 C5 阶段验收结果。
- **验收**：`cargo build -p hameo-server -p hameo-cli && cargo test -p hameo-e2e --test scenarios` 与双平台 CI 全绿，门禁 **C5** 达到验收条件。

---

### 阶段 M4-B：C6 真实 Provider CLI 套件实现与三协议族实跑（C6）

#### M4-06：`crates/apps/e2e` 实现 C6 真实 Provider CLI 验收二进制 `live-cli-acceptance`

- [ ] M4-06
- **阶段**：M4-B
- **位置**：`crates/apps/e2e/{Cargo.toml, src/bin/live_cli_acceptance.rs}`、`.env.example`、`crates/host/server/examples/acceptance_live.rs`
- **设计要点**：按 `D-M4-4` 构建完整走 `hameo` → `hameo-server` 链路的真实 Provider 验收运行器，等价覆盖 `acceptance_live.rs` 的 T1–T6，同时不让联网测试进入默认 `cargo test --workspace`。
- **实施内容**：
  1. 在 `crates/apps/e2e/Cargo.toml` 声明 `[[bin]] name = "live-cli-acceptance"`，检查不引入多余依赖。
  2. 实现 `src/bin/live_cli_acceptance.rs`（`#![forbid(unsafe_code)]`，禁止 `unwrap`/`expect`）：
     - 解析 `--env-file`、`--profile <openai_responses|openai_chat|anthropic>`、`--only`、`--log-dir`（校验各参数并在 `--log-dir` 下保存可查验的 `session.v1.jsonl`、server 日志与脱敏结果报告）；
     - 在隔离临时目录以 `api_key_file` 方式生成配置（绝不使用命令行密钥），逐一通过真实 `hameo` → `hameo-server`（`T6b` 配合本地 `MockSseServer` 与 `PtySession`）执行 T1–T6；
     - 对 T1/T2/T6 调用 `hameo_e2e::replay::verify_session_replay`，对全部产出日志/输出/配置目录调用 `assert_no_secret_leaked`；
     - 执行完毕后确保无任何孤儿 `hameo-server` 或子进程残留。
  3. 更新 `.env.example` 注释说明三协议族可选变量格式，并在 `crates/host/server/examples/acceptance_live.rs` 顶部补充指向 `live-cli-acceptance`（Gate C6）的注释。
- **验收**：
  - `cargo build -p hameo-server -p hameo-cli && cargo build -p hameo-e2e --bin live-cli-acceptance` 编译零警告；
  - `cargo clippy --workspace --all-targets -- -D warnings -W clippy::redundant_clone`、D3 检查与 `cargo +1.89 check --workspace --all-targets` 全通过。

#### M4-07：三大协议族真实模型全量实跑（T1–T6）与 C6 验收登记

- [ ] M4-07
- **阶段**：M4-B
- **位置**：`docs/release/v0.1.0/acceptance-record.md`、`docs/release/v0.1.0/todo-m4-scenarios-and-validation.md`（以及本地 gitignored `.env` 与本地归档目录）
- **设计要点**：使用本地 `.env` 中的真实 API key 对 **OpenAI Responses**、**OpenAI Chat Completions** 与 **Anthropic Messages** 三种协议族各至少 1 个真实模型完整跑通 T1–T6，杜绝密钥入库或写入日志。
- **实施内容**：
  1. 在沙箱外使用真实 `.env` 分别针对三种协议族运行 `cargo run -p hameo-e2e --bin live-cli-acceptance -- --profile <family> --log-dir <archive_dir>`，每组均要求 `Summary: 6/6 cases passed.`。
  2. 检查归档的 `session.v1.jsonl`、server `stderr` 日志及终端输出，确认 `assert_no_secret_leaked` 零匹配且未提交 `.env` 或日志文件到 Git 仓库（`git status --short` + `cargo run -p xtask -- verify`）。
  3. 将 3 组实跑的 **Provider、模型名、执行日期、T1–T6 逐用例耗时与结果、脱敏会话日志路径** 如实登记至 `docs/release/v0.1.0/acceptance-record.md` 的 `C6` 行与本清单 §6。
- **验收**：3 种协议族各 ≥1 个真实模型全部 `6/6` 通过；`xtask verify` 通过且文档/日志中零真实密钥。

---

### 阶段 M4-C：C7 Dogfooding 与 M4 验收定稿（C7）

#### M4-08：C7 Dogfooding 执行与 `docs/release/v0.1.0/dogfooding.md` 归档

- [ ] M4-08
- **阶段**：M4-C
- **位置**：`docs/release/v0.1.0/dogfooding.md`（以及随 P0/P1 修复涉及的代码与离线回归测试）
- **设计要点**：按 `D-M4-5` 使用真实 `hameo` 在本仓库完成至少 10 个真实开发任务（跨度 ≥3 天、覆盖 macOS 与 Linux），建立可审计的任务台账并彻底清零发现的 P0 问题。
- **实施内容**：
  1. 创建 `docs/release/v0.1.0/dogfooding.md`（含任务统计总览表、环境说明与逐条 `DF-01`～`DF-10+` 详情模板）。
  2. 在真实研发流程中驱动编译好的 `hameo` + `hameo-server`（涵盖 `hameo exec` 与 REPL 模式）在 macOS 与 Linux（本机与 Linux 宿主/容器环境）完成 **≥10 个真实开发任务**，确保首尾任务日历时间跨度 **≥3 天**。
  3. 逐条记录每个任务的 Session ID、所用 Provider/模型、OS、结果与问题分级：
     - 发现的 **P0 问题全部在本仓库修复**，每条 P0 修复必须附带离线回归单元测试或 `scenarios.rs` 用例，且按 `M4-10+` 递增登记；
     - 发现的 **P1 问题全部给出修复提交或书面推迟说明（含影响与目标版本）**；
     - 确保 `dogfooding.md` 不包含任何真实密钥或本地私有文件路径中的敏感凭据。
- **验收**：`docs/release/v0.1.0/dogfooding.md` 满足 `≥10 任务`、`≥3 天跨度`、`macOS + Linux 覆盖`、`P0 = 0 未解决` 与 `P1 全闭环` 五项硬要求。

#### M4-09：M4 全量复验、文档同步与正式结项

- [ ] M4-09
- **阶段**：M4-C
- **位置**：`docs/release/v0.1.0/acceptance-record.md`、`docs/release/v0.1.0/todo-m4-scenarios-and-validation.md`
- **设计要点**：完成 M4 所有 P0/P1 修复后的全量工程门禁复验，更新 `acceptance-record.md`（登记 `C5`–`C7` 并闭合 `B1` / `B3` / `B4` / `B5` / `B6` / `B9` / `P3` 行的 M4 待补备注），为进入 M5（D1–D7 文档与发布流程）扫清所有前置阻塞。
- **实施内容**：
  1. 在干净工作区执行 §5 全量命令（含 `HAMEO_REQUIRE_LIVE_HOST_TESTS=1 cargo test --workspace`、`conformance`、`cli_e2e`、`scenarios`、`xtask verify`、`schemas --check`、`check-standalone`、D3 零缺失检查、`+1.89` 与独立目录 `cargo package` 15 包校验）。
  2. 推送最终代码至 `origin/main`，确认双平台 GitHub Actions CI（`Verify (ubuntu-latest)`、`Verify (macos-latest)`、`MSRV (1.89)`）全部绿色（含 `scenarios` 离线场景作业）。
  3. 更新 `docs/release/v0.1.0/acceptance-record.md`：填写 `C5（S1–S12）`、`C6`、`C7` 三行正式通过证据，并更新 `B1`、`B3`、`B4`、`B5`、`B6`、`B9`、`P3` 行将「CLI 场景 S* 待 M4」补齐为已通过的 `scenarios` 用例引用；同步更新本清单 §6 与 §7 变更记录。
- **验收**：§5 全部检查与双平台 CI 全绿，门禁 `C5–C7` 正式结项。

---

## 4. 阶段执行顺序

严格按 **`M4-A`（`M4-01`～`M4-05`）→ `M4-B`（`M4-06`～`M4-07`）→ `M4-C`（`M4-08`～`M4-09`）** 推进。

> **并行优化提示**：`M4-06`（C6 二进制离线编写与编译检查）可在 `M4-05` 完成后立即进行；一旦 `M4-05` 通过且 `.env` 凭据就绪，`M4-08`（C7 需跨越至少 3 个自然日）可与 `M4-07` 同步启动，以便尽早沉淀真实的 3 天跨度 dogfooding 任务记录。

---

## 5. 全量验证命令清单

### 5.1 离线工程门禁与场景验证（M4-A 起每阶段执行）

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings -W clippy::redundant_clone
cargo build -p hameo-server -p hameo-cli
cargo build -p hameo-e2e --bin live-cli-acceptance   # M4-06 完成后纳入
HAMEO_REQUIRE_LIVE_HOST_TESTS=1 cargo test --workspace
cargo test -p hameo-e2e --test conformance
cargo test -p hameo-e2e --test cli_e2e
cargo test -p hameo-e2e --test scenarios
cargo run -p xtask -- verify
cargo run -p xtask -- schemas --check
cargo run -p xtask -- check-standalone
cargo check -p hameo-protocol --features schema
cargo check --workspace --lib --bins
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
cargo +1.89 check --workspace --all-targets
```

附加离线检查：
- `cargo check --workspace --all-targets 2>&1 | rg '^warning'` 无任何输出；
- D3 缺失文档检查（独立 `CARGO_TARGET_DIR=target/missing-docs`）无任何输出；
- M4 结项前（使用独立 `CARGO_TARGET_DIR=target/pkg-check`）：`cargo package --workspace --exclude xtask --exclude hameo-e2e --offline` 退出码为 0（15 个可发布 crate 均无 `yanked` 依赖且含 `LICENSE` 与 `README.md`）。

### 5.2 C6 真实 Provider 套件实跑命令（需在沙箱外配合本地 `.env`）

```sh
cargo build -p hameo-server -p hameo-cli
cargo run -p hameo-e2e --bin live-cli-acceptance -- --profile openai_responses --log-dir target/live-logs/openai_responses
cargo run -p hameo-e2e --bin live-cli-acceptance -- --profile openai_chat      --log-dir target/live-logs/openai_chat
cargo run -p hameo-e2e --bin live-cli-acceptance -- --profile anthropic        --log-dir target/live-logs/anthropic
```

运行后必须确认 `cargo run -p xtask -- verify` 通过（`.env` 未被 Git 追踪），且归档目录或 `docs/release/v0.1.0/` 中不包含任何真实 API key。

---

## 6. 验收记录

| ID | 完成日期 | 阶段 / 提交 | 验收输出摘要 | 验收人 |
|---|---|---|---|---|
| M4-01 | 2026-12-18 | `M4-A` / `4b09555` | `crates/host/local-env/src/process.rs` 补齐 `process_group(0)` + `killpg(SIGKILL)` + RAII `ProcessGroupKillGuard` 与进程组清理单测（`hameo-host-local` 36/36 passed）；`crates/apps/e2e` 接入 `hameo-context`/`hameo-eval`、新增 `MockSseServer::start_with_handler` / `openai_chat_tool_call_sse` / `anthropic_messages_tool_call_sse` 及 `replay.rs` 共享回放与脱敏模块（`hameo-e2e --lib` 5/5 passed）；`clippy`/`rustdoc -D warnings`/`xtask verify` 全绿 | AI (Antigravity) |
| M4-02 | 2026-12-18 | `M4-A` / `4b09555` | `crates/apps/e2e/tests/scenarios.rs` 实现 S1（`s1_readonly_qa_openai_responses`、`s1_readonly_qa_openai_chat_completions`、`s1_readonly_qa_anthropic_messages`）、S2（`s2_edit_test_fix_loop`）、S3（`s3_approval_decisions_and_headless_fail_closed`）与 S4（`s4_background_process_start_read_stop_zero_orphan`），均通过 `DeterministicReplayChecker` 回放与零孤儿/零密钥泄露断言 | AI (Antigravity) |
| M4-03 | 2026-12-18 | `M4-A` / `4b09555` | `crates/apps/e2e/tests/scenarios.rs` 实现 S5（`s5_sigint_interrupts_command_and_stream_with_p0_ledger` 覆盖 `S5a`/`S5b`）、S6（`s6_crash_reconcile_resolve_and_resume_never_replays` 外部计数恒为 1）、S7（`s7_context_budget_compaction_and_replay`）与 S8（`s8_mcp_default_non_idempotent_approval_and_result`），全部通过回放校验 | AI (Antigravity) |
| M4-04 | 2026-12-18 | `M4-A` / `4b09555` | `crates/apps/e2e/tests/scenarios.rs` 实现 S9（`s9_multi_turn_across_cli_and_server_restart`）、S10（`s10_retry_429_retry_after_and_usage_summary`）、S11（`s11_mid_turn_steer_at_step_boundary`）与 S12（`s12_instruction_layer_order_and_agents_md_change_detection`）；`cargo test -p hameo-e2e --test scenarios` 14/14 passed（零忽略、零静默跳过） | AI (Antigravity) |
| M4-05 | 2026-12-18 | `M4-A` / `4b09555` | 更新 `justfile`（`scenarios` 接入 `verify`）、`.github/workflows/ci.yml`（新增 Gate C5 离线场景作业）与 [release-standard.md](release-standard.md)（S5 依 P0 优先澄清及 §9 登记）；全量本地验证通过（`HAMEO_REQUIRE_LIVE_HOST_TESTS=1 cargo test --workspace` 353/353、`fmt`/`clippy`/`xtask verify`/`schemas --check`/`check-standalone` 15/15/`doc -D warnings`/D3 零缺失/`+1.89`/`cargo package` 15 包零警告）；GitHub Actions CI run [50216698586](https://github.com/TuJinSAMA/hameo-agent-runtime/actions/runs/50216698586)（`Verify (ubuntu-latest)` 3m11s、`Verify (macos-latest)` 5m28s、`MSRV (1.89)` 33s）全绿，门禁 **C5** 正式通过并已登记至 [acceptance-record.md](acceptance-record.md) | AI (Antigravity) |
| M4-06 | | | | |
| M4-07 | | | | |
| M4-08 | | | | |
| M4-09 | | | | |

---

## 7. 变更记录

| 日期 | 变更 |
|---|---|
| 2026-12-18 | 初版：制定 M4 三阶段执行清单（`M4-01`～`M4-09`），固化 6 项核心设计决策（`D-M4-1`～`D-M4-6`），对齐门禁 `C5`（S1–S12）、`C6`（T1–T6 三协议族真实模型）与 `C7`（双平台 ≥10 任务 / ≥3 天 Dogfooding） |
| 2026-12-18 | 完成阶段 M4-A（`M4-01`～`M4-05`，提交 `4b09555`）：补齐 `process.rs` Unix 进程组清理、`mock_provider.rs` 三协议工具调用 SSE 与动态处理器、`replay.rs` 回放模块，实现 `scenarios.rs`（S1–S12 共 14/14 passed）并接入 `justfile`/CI，更新 `release-standard.md` S5 P0 优先澄清；全量本地验证（353/353 passed、15 包 `cargo package`）与双平台 CI run [50216698586](https://github.com/TuJinSAMA/hameo-agent-runtime/actions/runs/50216698586) 全绿，门禁 **C5** 验收通过 |
