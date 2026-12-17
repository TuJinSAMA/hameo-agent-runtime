# v0.1.0 · M2 Runtime 能力与异步双向 Server 执行清单

> 本清单是 [v0.1.0 发布标准](release-standard.md) 中 **里程碑 M2（Runtime 能力与 server 实现协议）** 的执行明细，涵盖门禁 **B1–B9（Runtime 能力）** 与 **P1–P9（真实 `hameo-server` 异步双向协议 v1 实现与 `hameo-e2e` 一致性验收）**。
>
> **四阶段拆分与交付节奏**：
> - **阶段 M2-A（`M2-01`～`M2-05`）**：跨层基础原语、23 种事件契约对齐、B7 O(1) 排他锁 JSONL 存储、B5 `Retry-After` 与用量原语、B3 4 模式 × 3 EffectClass 审批策略矩阵与纯内存授权缓存。
> - **阶段 M2-B（`M2-06`～`M2-10`）**：B1 指令层、B4 上下文预算与确定性压缩、B2 核心事件推送与 B3 审批审计落盘、B5 指数退避重试循环/用量汇总与 B6 Steer/恢复、以及 `hameo-eval` 离线回放全覆盖。
> - **阶段 M2-C（`M2-11`～`M2-13`）**：B8 TOML（+JSON）显式配置解析与环境变量/文件密钥加载、B8/B9 `hameo-server` 装配层（含自定义 `ToolHandler` 与 MCP 自动挂载）、以及 ≤60 行最小嵌入示例与 trace 脱敏测试。
> - **阶段 M2-D（`M2-14`～`M2-17`）**：P8 仅 `stderr` 日志与 P1/P9 异步全双工 `StdioTransport`、P2/P3/P4/B2/B3/B6 完整协议 v1 `RpcRouter` 与 EOF 优雅退出（≤5 秒码 0）、P7 真实进程 `conformance` 套件与双平台 CI 集成。
>
> 相关决策：[ADR-0001](../../adr/0001-core-host-separation-and-foundations.md)、[ADR-0015](../../adr/0015-in-repo-reference-cli-over-stdio-json-rpc.md)、[M0 编译与工程健康修复清单](todo-build-fixes.md)、[M1 协议 v1 契约与测试框架执行清单](todo-m1-protocol.md)。

## 0. 使用方法

- 每个条目（`M2-01`～`M2-17`）均明确列出 **阶段**、**位置**、**设计要点**、**实施内容** 与 **验收**。
- 实施过程中若需改动「位置」以外的文件，须先更新本清单或新增条目再改代码；条目编号固定、不复用，新发现的问题从 `M2-18` 起顺序递增。
- 勾选复选框表示「已实现且验收命令已通过」，并同步在 §6 验收记录表中填写完成日期、阶段/提交号和验收输出摘要。
- 标注 `TODO: verify` 的外部假设（如未来在 M2-C/M2-D 引入 `toml`、`clap` 或 `tracing-subscriber` 的精确版本与 MSRV 1.89 / 无 `yanked` 传递依赖兼容性）在实施对应条目时必须先实测确认。
- **文档注解与工程红线**：
  - 严禁违背 P0 不变量（状态机受控跳转、审批 fail-closed、Monotonic Guards 与 OS 沙箱不可绕过、`NonIdempotentExternal` 严禁自动重放、存在未收敛 Effect 阻断 `VerifiedComplete`、模型输入可追溯且密钥脱敏）。
  - 所有新增 `pub` 模块、结构体、枚举、Trait、函数、方法与常量必须附带 rustdoc 注释（D3 仅豁免结构体字段和枚举变体），确保 A3 与 D3 持续零警告。
  - `crates/core/*` 严禁引入 `tokio` 或任何宿主层 crate；绝不允许跨 `.await` 持有锁（`await_holding_lock = "deny"`）。

---

## 1. 基线与核心设计决策

### 基线现状（2026-12-10，M1 完成后：`4b02eb5`）

1. **协议线缆契约与框架就绪**：`hameo-protocol::wire::v1`、`schemas/v1/`、`docs/{en,zh}/protocol.md` 与 `crates/apps/e2e`（`JsonRpcTestClient` / `MockSseServer`）已完成并在本地通过验证。
2. **核心层缺口（B1–B6）**：
   - `SessionEventPayload` 仅有 18 种变体，缺少 `InstructionLoaded`、`ApprovalRequested`、`ApprovalDecided`、`ContextCompacted`、`ProviderRetry`（共 23 种已在 `wire::v1` 冻结）；`UserInput` 缺 `turn_id`/`source`，`TurnEnded` 缺 `terminal`/`steps_executed`/`verification_attempts`/`usage`。
   - `TurnObserver` 仅有 `on_stream_chunk` 与 `on_state_changed`，不推送持久化事件或流作废信号。
   - `ApprovalDecision` 仅支持 `AllowedOnce` 与 `Denied`，缺少 4 模式 × 3 EffectClass 策略矩阵、会话/范围授权缓存与审计事件落盘。
   - 无指令层加载与变化检测（B1）、无上下文预算与压缩（B4）、无 `Retry-After` / 退避重试循环（B5）、无 `turn/steer` 注入通道（B6）。
3. **存储与服务端缺口（B7–B9、P1–P9）**：
   - `JsonlSessionStore::append` 每次追加都调用 `read_and_validate` 重读整文件（O(N)），且锁为进程内 `Mutex`（B7）。
   - `hameo-server` 仅保留同步一问一答原型（`main.rs` 使用 `RuntimeConfigRequest::default()`，`router.rs` 仅响应 `runtime/ping` / `runtime/capabilities`），缺少配置解析、装配层、异步全双工传输与真实进程 `conformance` 用例。

### 核心设计决策（实施前冻结）

#### D-M2-1：配置文件格式与 CLI 参数解析（B8）
- **配置格式**：以 **TOML** 作为主配置文件格式（用户配置体验清晰、易读），同时兼容读取 JSON 配置文件；引入 `toml` 前必须先验证 MSRV 1.89 兼容性与无被撤回（`yanked`）传递依赖。
- **CLI 参数**：`hameo-server`（以及后续 M3 `hameo-cli`）采用与 `Request::resolve() -> Result<Spec, Error>` 对齐的显式参数结构体（在 `M2-11` 时评估轻量手写或 `clap`，确认满足 MSRV 1.89 与零 `yanked` 约束后锁定）。

#### D-M2-2：上下文预算与确定性压缩策略（B4）
- **默认策略**：默认内置**确定性本地规则摘要压缩器**（不产生额外网络/模型调用、100% 离线确定性可回放），保留 `ContextCurator` 与独立 `ContextCompactor` Trait 接缝，以便未来通过实验与 ADR 演进模型摘要策展。
- **可重建性**：`ContextCompacted` 记录 `replaced_from_seq..=replaced_to_seq`、`summary_source`、`summary_text` 与估算前后 token 数；`LinearContextAssembler` 在检测到 `ContextCompacted` 后跳过被替换区间内的历史消息（保留活跃指令）并注入摘要，使 `DeterministicReplayChecker` 可零差异重建后续请求。

#### D-M2-3：`AGENTS.md` 指令层发现上界与顺序（B1）
- **固定拼接顺序**：严格按 `SystemPrompt` → `ProjectFile`（沿祖先目录由远及近，例如仓库根 `AGENTS.md` 到当前子目录 `AGENTS.md`）→ `Environment`（工作目录、OS、日期、沙箱与审批模式）的固定顺序进入模型请求，并以 `order_index` 固化。
- **祖先止步规则**：从工作区目录向上搜索 `AGENTS.md` 时，默认在遇到最近的 `.git` 仓库根目录时停止（同时支持在配置中显式覆盖 `instruction_search_root`），防止测试或沙箱运行在临时目录时误拾取宿主家目录中的无关 `AGENTS.md`。
- **脱敏与变更检测**：指令正文进入事件前必须经过 configured secrets 脱敏；内容摘要复用 `hameo_tools::sha256_digest`；两轮之间仅在首次加载或内容摘要发生变化时落盘新 `InstructionLoaded` 事件。

#### D-M2-4：装配层与配置层归属（B8、B9）
- 装配层与显式配置解析放置在 **`hameo-server` 的 `config` / `assembly` 模块**，将 `hameo-storage`、`hameo-llm-providers`、`hameo-host-local`、`hameo-mcp`、`hameo-host-web`、`hameo-context`、`hameo-tools`、`hameo-verify`、`hameo-session`、`hameo-llm` 升级为 `hameo-server` 的正常依赖（`[dependencies]`）。
- **保持 14 个可发布 runtime crate 数量与发布拓扑严格不变**（参见 [release-standard.md](release-standard.md) §2 与 §7，以及 `xtask verify` 单向依赖边界）。

#### D-M2-5：领域审批值类型共享位置（B3）
- 将领域层共享审批值类型 **`ApprovalMode`、`ApprovalScope`、`ApprovalDecision`、`ApprovalDecisionSource`** 置于 `hameo-protocol`（由 `hameo-tools` 重导出并被 `hameo-session` 事件模型直接引用），既避免 `hameo-session` 与 `hameo-tools` 之间的循环依赖，又严格保持与 `hameo_protocol::wire::v1` 线缆 DTO 的隔离（ADR-0015 决定 4），不破坏 `schemas/v1/`。

#### D-M2-6：纯核心异步延时接缝 `Sleeper`（B5）
- 在 `hameo-protocol` 中定义环境无关的 `Sleeper` Trait（返回 `SleepOutcome::{Elapsed, Cancelled}`）与离线测试用 `InstantSleeper`，与 `Clock` / `MonotonicClock` 同构。
- `crates/core/*` 保持 **0 `tokio` 依赖**；宿主层（`hameo-server`）在运行时注入基于 `tokio::time::sleep` + `select!(cancel.cancelled())` 的 `TokioSleeper`，使 B5 退避与 `Retry-After` 在核心单元测试中毫秒级确定性验证，在端到端真实链路中真实等待（例如 `S10` 耗时 ≥ 2 秒）。

#### D-M2-7：B7 存储 O(1) 追加与跨进程排他锁选型
- 利用已实测兼容 MSRV 1.89 的 Rust 标准库 **`std::fs::File::try_lock`**（零新增外部 crate），按会话锁定 `<root>/<session_id>/session.v1.lock`。
- `JsonlSessionStore` 在内存维护 per-session 缓存句柄（锁文件句柄、追加写文件句柄、`next_seq`）：首次打开做一次校验与断尾修复，此后 `append` 直接比对 `next_seq` 并单行写入 flush，达成 **O(1) 追加**；锁被占用时返回 `SessionError::SessionLocked` → `ErrorCode::SessionLocked`（`-32006`）。

---

## 2. 阶段与条目总览

| 阶段 | ID | 标题 | 对应门禁 |
|---|---|---|---|
| **M2-A** | M2-01 | `hameo-protocol`：`Sleeper` 延时接缝与共享审批值类型 | B3、B5 |
| **M2-A** | M2-02 | `hameo-llm` + `hameo-session`：对齐 23 种 v1 事件、`SessionLocked` 与 `SessionSummaryProjection` | B1–B7、P3 |
| **M2-A** | M2-03 | `hameo-storage`：B7 O(1) 追加写入与基于 `File::try_lock` 的跨进程排他写锁 | B7 |
| **M2-A** | M2-04 | `hameo-llm` + `hameo-llm-providers`：B5 `Retry-After` 响应头解析与重试分类 | B5 |
| **M2-A** | M2-05 | `hameo-tools` + `hameo-host-local`：B3 4×3 审批策略矩阵、4 种决定与纯内存授权缓存 | B3 |
| **M2-B** | M2-06 | `hameo-host-local` + `hameo-context` + `hameo-core`：B1 指令层加载、脱敏、变更检测与顺序拼接 | B1 |
| **M2-B** | M2-07 | `hameo-context` + `hameo-core`：B4 上下文 Token 预算与确定性压缩（含回放重建） | B4 |
| **M2-B** | M2-08 | `hameo-core`：B2 统一持久化事件推送与 B3 审批审计事件落盘 | B2、B3 |
| **M2-B** | M2-09 | `hameo-core`：B5 重试循环/流作废/用量汇总与 B6 多轮/`turn/steer`/终态对齐 | B5、B6 |
| **M2-B** | M2-10 | `hameo-eval`：指令/压缩/重试/Steer/审批全轨迹离线确定性回放校验 | B1–B6 |
| **M2-C** | M2-11 | `hameo-server`：B8 显式 TOML/JSON + CLI `Request::resolve()` 与密钥脱敏加载 | B8 |
| **M2-C** | M2-12 | `hameo-server`：B8/B9 一站式装配层、自定义 `ToolHandler` 与 MCP server 挂载 | B8、B9 |
| **M2-C** | M2-13 | `hameo-server`：≤60 行 Rust API 最小嵌入示例、自定义工具示例与 trace 脱敏测试 | B8、B9 |
| **M2-C** | M2-18 | `hameo-storage`：`SessionLockFile` RAII 显式 `File::unlock()`，修复并发 fork/exec 窗口下 `flock` 延迟释放 | B7 |
| **M2-D** | M2-14 | `hameo-server`：P8 `stderr` 独占追踪初始化与 P1/P9 异步全双工 `StdioTransport` | P1、P8、P9 |
| **M2-D** | M2-15 | `hameo-server`：P2/P3/P4/B2/B3/B6 协议 v1 全方法路由、双向审批与 EOF 5 秒优雅停机 | P2–P4、P9、B2、B3、B6 |
| **M2-D** | M2-16 | `crates/apps/e2e`：P1–P4、P6、P7、P8、P9 真实 `hameo-server` 进程一致性验收套件 | P1–P9 |
| **M2-D** | M2-17 | CI 接入 `conformance` 套件、双平台验证与 M2（B1–B9 & P1–P9）正式验收定稿 | A7、B1–B9、P1–P9 |
| **M2-D** | M2-19 | `hameo-core` + `hameo-server` + `crates/apps/e2e`：崩溃残留 turn 受控收敛、出站帧队列/事件映射模块拆分与依赖特性补齐 | P1、P3、P9、B2、B6 |
| **M2-D** | M2-20 | 全仓：M2 代码评审修复（7 个 P1 + 18 个影响上线的 P2） | B1、B3–B8、P3、P9 |

---

## 3. 条目明细

### 阶段 M2-A：跨层契约、B7 存储升级与 B3/B5 原语

#### M2-01：`hameo-protocol` 新增 `Sleeper` 延时接缝与共享审批值类型

- [x] M2-01
- **位置**：`crates/core/protocol/src/primitives.rs`、`crates/core/protocol/src/approval.rs`（新增）、`crates/core/protocol/src/lib.rs`
- **设计要点**：按 D-M2-5 与 D-M2-6，提供无 `tokio` 依赖的延时抽象与核心共享审批语义类型，不改动 `wire::v1` 与 `schemas/v1/`。
- **实施内容**：
  1. 在 `primitives.rs` 新增 `SleepOutcome`（`Elapsed` / `Cancelled`）、`Sleeper` Trait 与 `InstantSleeper`。
  2. 新增 `approval.rs`，定义 `ApprovalMode`（`ReadOnly` / `Ask` / `AutoEdit` / `FullAuto`）、`ApprovalScope`（`tool_name` / `path_prefix` / `command_prefix`）、`ApprovalDecision`（`AllowOnce` / `AllowSession` / `AllowScope { scope }` / `Deny { reason }`）与 `ApprovalDecisionSource`（7 种来源）。
  3. 补齐完整 rustdoc 与序列化往返单测。
- **验收**：`cargo test -p hameo-protocol` 与 `cargo run -p xtask -- schemas --check` 全部通过。

#### M2-02：`hameo-llm` + `hameo-session` 对齐 23 种 v1 事件、`SessionLocked` 与摘要投影

- [x] M2-02
- **位置**：`crates/core/llm/src/types.rs`、`crates/core/session/src/{event.rs, store.rs, projection.rs, lib.rs}`（以及 `context`/`engine`/`eval` 中 `UserInput`/`TurnEnded` 模式匹配适配）
- **设计要点**：补齐 B1–B6 所需 5 种持久化事件与可选字段，同时保证历史 v1 JSONL 完全向后兼容；在 `SessionStore` 增加可选锁管理契约与 `SessionSummaryProjection`。
- **实施内容**：
  1. 在 `TokenUsage` 新增 `total_tokens()` 与 `accumulate()`。
  2. 在 `SessionEventPayload` 为 `UserInput` 增加可选 `turn_id`/`source`，为 `TurnEnded` 增加可选 `terminal`/`steps_executed`/`verification_attempts`/`usage`，并新增 `InstructionLoaded`、`ApprovalRequested`、`ApprovalDecided`、`ContextCompacted`、`ProviderRetry`。
  3. 在 `SessionError` 新增 `SessionLocked(SessionId)`（映射到 `ErrorCode::SessionLocked`），在 `SessionStore` 增加默认空实现的 `acquire_write_lock`/`release_write_lock`。
  4. 新增 `SessionSummaryProjection`（汇总时间、事件数、`head_seq`、轮数、最后状态、累计 `TokenUsage`、未结 `Effect` 列表）。
- **验收**：`cargo test -p hameo-llm -p hameo-session` 覆盖旧格式反序列化、5 种新事件与摘要/用量/未结 Effect 投影。

#### M2-03：`hameo-storage` 实现 B7 O(1) 追加与跨进程排他写锁

- [x] M2-03
- **位置**：`crates/host/storage/src/jsonl.rs`、`crates/host/storage/tests/cross_process_lock.rs`（新增）
- **设计要点**：按 D-M2-7 使用 Rust 1.89 标准库 `File::try_lock` 锁定会话独立锁文件，并缓存写文件句柄与 `next_seq`，移除每次追加的全量重读。
- **实施内容**：
  1. 用 per-session `SessionWriterHandle { _lock_file, data_file, next_seq }` 取代单把互斥锁 + `append()` 内调用 `read_and_validate()`。
  2. `create_session` 与首次写打开时通过 `File::try_lock` 持有 `<session_dir>/session.v1.lock`，争用一律返回 `SessionError::SessionLocked`（`-32006`）。
  3. 实测并校验 MSRV 1.89 下的编译与 `read_all` 修复断尾后对 `next_seq` 的同步。
  4. 增加 10,000 事件 O(1) 性能单测、双 `JsonlSessionStore` 实例锁竞争测试，以及真实双 OS 子进程锁竞争集成测试。
- **验收**：`cargo test -p hameo-storage` 全部通过（含 10,000 事件后 1,000 次均值 ≤ 前 1,000 次 2 倍与跨进程锁拦截）。

#### M2-04：`hameo-llm` + `hameo-llm-providers` 实现 B5 `Retry-After` 解析与分类

- [x] M2-04
- **位置**：`crates/core/llm/src/provider.rs`、`crates/host/llm-providers/src/transport.rs`（及集成测试调用点）
- **设计要点**：将 HTTP `Retry-After` 响应头（整数秒或 IMF-fixdate HTTP 日期）从传输层精确透传至核心 `LlmError`。
- **实施内容**：
  1. 在 `LlmError::HttpStatus` 与 `LlmError::RateLimited` 携带 `retry_after_ms: Option<u64>`，新增 `is_retryable()`、`retry_after_ms()`、`status_code()` 与结构化构造器。
  2. `HttpStreamResponse` 增加 `retry_after_ms: Option<u64>`；`ReqwestTransport` 解析 `Retry-After` 头并透传。
  3. 更新并补充 `provider_sse_integration` 验证 429 + `Retry-After` 端到端透传。
- **验收**：`cargo test -p hameo-llm -p hameo-llm-providers` 全绿。

#### M2-05：`hameo-tools` + `hameo-host-local` 实现 B3 审批策略矩阵与纯内存授权缓存

- [x] M2-05
- **位置**：`crates/core/tools/src/{capabilities.rs, pipeline.rs, lib.rs}`、`crates/host/local-env/src/{policy.rs, tools/mod.rs, lib.rs}`（及调用点）
- **设计要点**：严格落地 B3 4×3 策略表、4 种决定、边界安全的范围匹配、fail-closed 分类审计，并确保任何模式（含 `full_auto`）均不可绕过 `MonotonicGuard` 与 OS 沙箱。
- **实施内容**：
  1. `ApprovalRequest` 补全 `session_id`、`turn_id`、`step_id` 与可选 `suggested_scope`；`CapabilityError` 新增 `Disconnected`。
  2. 实现纯内存 `ApprovalGrantStore`（支持 `AllowSession` 与基于组件边界校验/防 shell 链式注入的 `AllowScope { tool_name, path_prefix, command_prefix }`，实例重建即清空）。
  3. `ToolPipeline` 新增 `evaluate_admission_with_mode` 与 `AdmissionReport`（返回完整 `ApprovalAuditRecord`），强制 `PreExecuteHook` → `ApprovalMode` 矩阵 → `ApprovalGrantStore` / `ApprovalProvider`（fail-closed）→ `MonotonicGuard` 固定顺序。
  4. `hameo-host-local` 新增 `build_local_pipeline_with_approval`。
- **验收**：单测覆盖 4×3 策略表每一格（含 `auto_edit` 工作区内/外分支）、4 种决定、`AllowSession` 跨会话隔离与重启失效、各类 fail-closed、以及 `full_auto`/授权后 `SandboxMonotonicGuard` 依然拦截越权。

---

### 阶段 M2-B：核心运行时能力闭环（B1–B6 与离线回放）

#### M2-06：B1 指令层加载、密钥脱敏、变更检测与固定顺序拼接

- [x] M2-06
- **位置**：`crates/core/context/src/{instructions.rs, assembler.rs, curator.rs, lib.rs}`、`crates/core/tools/src/pipeline.rs`、`crates/core/engine/src/{runtime.rs, loop_driver.rs, lib.rs}`、`crates/host/local-env/Cargo.toml`、`crates/host/local-env/src/{instructions.rs, lib.rs}`
- **实施要点**：按 D-M2-3 实现 `InstructionProvider` 接缝与本地发现器（系统提示 + 向上搜索至 `.git` 根的 `AGENTS.md` + 环境上下文，经 `RedactedSecrets` 脱敏、`sha256_digest` 计算摘要）；每轮仅在首次或变化时落盘 `InstructionLoaded`，并按固定顺序投影入模型请求。
- **验收**：单测覆盖顺序、变化检测与密钥脱敏；离线回放验证通过。

#### M2-07：B4 上下文预算与确定性压缩

- [x] M2-07
- **位置**：`crates/core/context/src/{compaction.rs, assembler.rs, curator.rs, lib.rs}`、`crates/core/engine/src/{runtime.rs, loop_driver.rs, turn.rs}`、`crates/core/eval/tests/agent_loop_e2e.rs`、`crates/host/server/examples/acceptance_live.rs`
- **实施要点**：按 D-M2-2 新增上下文窗口预算配置、token 估算器、`ContextCompactor` Trait 与默认本地规则摘要器；超阈值时落盘 `ContextCompacted { replaced_from_seq, replaced_to_seq, .. }`，`LinearContextAssembler` 自动跳过被替换旧消息并保留活跃指令。
- **验收**：单测验证预算触发压缩、摘要范围记录及压缩后连续多步请求重建一致性。

#### M2-08：B2 核心统一事件推送与 B3 审批审计事件落盘

- [x] M2-08
- **位置**：`crates/core/engine/src/{loop_driver.rs, tool_batch.rs, turn.rs}`
- **实施要点**：扩展 `TurnObserver`（`on_event_persisted(&SessionEventEnvelope)`、`on_stream_invalidated`），使每次 `SessionWriter::append` 同步推送；`ToolBatchExecutor` 将 `ApprovalRequested` / `ApprovalDecided` 以 `AuditOnly` 写入会话日志并支持运行时 `approval_mode` 覆盖；为 `AwaitingReconcile` 补齐携带 `WireTurnTerminal` 对等信息的 `TurnEnded` 落盘。
- **验收**：单测验证观察者收到的事件序列与持久化 store 逐条一致，且所有审批决定均有审计事件。

#### M2-09：B5 重试循环/流作废/用量汇总与 B6 Steer/多轮/恢复闭环

- [x] M2-09
- **位置**：`crates/core/engine/src/{retry.rs, steer.rs, turn.rs, loop_driver.rs, runtime.rs, lib.rs}`
- **实施要点**：接入 `RetryPolicy`（指数退避 + 抖动 + `Retry-After` + 最大次数/最大总时长 + `Sleeper`），若本步已输出增量则在重试前发出 `on_stream_invalidated` 并落盘 `ProviderRetry`；汇总 turn 级 `TokenUsage` 至 `TurnRunResult` 与 `TurnEnded`；新增 `SteerInbox` 在每个 step 边界排空插话并落盘为 `UserInput { turn_id, source: Some(Steer) }`。
- **验收**：离线单测覆盖 429/`Retry-After`/5xx 重试、流作废信号、取消中断、多轮恢复、steer 在 step 边界注入与用量累加。

#### M2-10：`hameo-eval` 扩展离线回放与引擎 E2E 校验

- [x] M2-10
- **位置**：`crates/core/eval/src/replay.rs`、`crates/core/eval/tests/agent_loop_e2e.rs`
- **实施要点**：新增覆盖指令层变更、上下文压缩、Provider 重试、审批审计与 Steer 插话的离线 `agent_loop_e2e` 用例，并确认 `DeterministicReplayChecker` 全部零差异通过。
- **验收**：`cargo test -p hameo-eval` 全绿。

---

### 阶段 M2-C：显式配置物化、装配层与扩展点（B8、B9）

#### M2-11：B8 显式 TOML/JSON + CLI 参数解析与密钥加载

- [x] M2-11
- **位置**：`Cargo.toml`、`Cargo.lock`、`crates/host/server/Cargo.toml`、`crates/host/server/src/{error.rs, config.rs, logging.rs, router.rs, transport/stdio.rs, lib.rs, main.rs}`
- **实施要点**：按 D-M2-1 实测并引入 TOML/CLI 解析依赖（MSRV 1.89 与零 `yanked` 校验）；实现 `ServerConfigRequest::resolve() -> Result<ServerConfigSpec, ServerError>`；强制密钥只能来自环境变量名或文件引用并写入 `RedactedSecrets`；支持 `--config`、`--version` 等参数。
- **验收**：单测逐一覆盖每种配置错误返回结构化错误，以及 `Debug` 输出与明文密钥拒绝测试。

#### M2-12：B8/B9 `hameo-server` 一站式装配层、自定义工具与 MCP 挂载

- [x] M2-12
- **位置**：`crates/host/server/Cargo.toml`、`crates/host/server/src/{assembly.rs, lib.rs}`
- **实施要点**：按 D-M2-4 装配 Provider、本地工具、MCP（默认 `McpEffectPolicy::DefaultNonIdempotent`）、`JsonlSessionStore`、审批策略、指令发现与上下文预算，支持 `.with_custom_tool(Arc<dyn ToolHandler>)`；保证 14 个 runtime crate 与 `xtask verify` 单向边界不被破坏。
- **验收**：单测覆盖通过装配层注册自定义工具与 stdio MCP 测试 server（配合 mock）并执行成功。

#### M2-13：≤60 行最小嵌入示例、自定义工具示例与 trace 脱敏测试

- [x] M2-13
- **位置**：`crates/host/llm-providers/src/transport.rs`、`crates/host/mcp/src/transport/http.rs`、`crates/host/server/examples/{minimal_embed.rs, custom_tool.rs}`、`crates/host/server/tests/config_assembly_e2e.rs`
- **实施要点**：新增 `minimal_embed.rs`（`wc -l <= 60`）与 `custom_tool.rs`；新增离线测试在开启 `trace` 日志级别下对 mock provider 跑完完整 turn，校验日志、stderr 与 `session.v1.jsonl` 不含测试密钥。
- **验收**：`wc -l crates/host/server/examples/minimal_embed.rs` ≤ 60，`cargo test -p hameo-server` 与 examples 编译全绿。

#### M2-18：`SessionLockFile` RAII 显式 `File::unlock()` 修复并发 `fork/exec` 锁延迟释放

- [x] M2-18
- **位置**：`crates/host/storage/src/jsonl.rs`
- **实施要点**：将 `SessionWriterHandle._lock_file` 从裸 `File` 封装为 `SessionLockFile(File)`，在 `Drop` 中显式调用 `File::unlock()`（MSRV 1.89 标准库稳定 API），避免并行测试子进程 `fork()`..`exec()` 期间继承锁文件 FD 导致 `flock(2)` 未立即释放。
- **验收**：`cargo test -p hameo-storage` 全绿，且 `HAMEO_REQUIRE_LIVE_HOST_TESTS=1 cargo test -p hameo-server --test real_provider_and_local_tools_e2e` 连续多次运行无 `SessionLocked` 偶发失败。

---

### 阶段 M2-D：`hameo-server` 异步双向协议 v1 与 Gate P 一致性验收

#### M2-14：`hameo-server` 仅 `stderr` 日志与全双工异步 `StdioTransport`

- [x] M2-14
- **位置**：`crates/host/server/src/transport/stdio.rs`、`crates/host/server/src/main.rs`
- **实施要点**：初始化仅向 `stderr` 输出的日志订阅器（支持到 `trace` 级别，P8）；重构 `StdioTransport` 为异步全双工读/写任务（`mpsc` 串行原子行写 `stdout`，并发派发入站请求并路由入站 `approval/request`/`input/request` 响应，严格遵守 `id: null` 与批量请求拒绝 `-32600`）。
- **验收**：单测与真实二进制验证 `trace` 级别下 `stdout` 仍仅输出合法 NDJSON 帧。

#### M2-15：`hameo-server` 协议 v1 全方法路由、双向审批与 EOF 5 秒优雅停机

- [x] M2-15
- **位置**：`crates/host/server/src/router.rs`、`crates/host/server/src/approval.rs`、`crates/host/server/src/main.rs`
- **实施要点**：实现 P2 握手状态机（未初始化 `-32002`、主版本 != 1 `-32003`、重复 `-32005`）、全部 11 个客户端方法（`runtime/initialize`、`runtime/ping`、`session/create`、`session/list`、`session/load` 含 `from_seq` 补发、`turn/start` 后台非阻塞、`turn/interrupt`、`turn/steer`、`turn/reconcile`、`effect/resolve`、`turn/resume`）、双向 `RpcApprovalProvider`（内存 `allow_session`/`allow_scope`，重启不恢复）与 `input/request`、`-32000..-32015` 映射，以及 stdin EOF 时 fail-close 挂起审批 + 取消活跃 turn + 落盘并在 5 秒内码 0 退出（P9）。
- **验收**：真实进程下所有协议方法与停机语义测试通过。

#### M2-16：`crates/apps/e2e` 真实进程 `conformance` 一致性套件

- [x] M2-16
- **位置**：`crates/apps/e2e/Cargo.toml`、`crates/apps/e2e/src/binary.rs`、`crates/apps/e2e/tests/conformance.rs`
- **实施要点**：启动真实 `hameo-server` 二进制 + `MockSseServer`，完整覆盖 P1–P4、P6（未知事件）、P7、P8（`trace` 日志 stdout 纯净）、P9（审批挂起关闭 stdin → 拒绝事件 + `Interrupted` + ≤5 秒码 0 退出）、B2（`session/event` 与 `session.v1.jsonl` `seq` 与 payload 逐条一致）与崩溃对账恢复链路。
- **验收**：`cargo build -p hameo-server && cargo test -p hameo-e2e --test conformance` 全部通过。

#### M2-17：CI 接入与 M2（B1–B9 & P1–P9）正式门禁验收

- [x] M2-17
- **位置**：`.github/workflows/ci.yml`、`justfile`、`docs/release/v0.1.0/acceptance-record.md`（按 release-standard §8）
- **实施要点**：在 CI 的 Linux 与 macOS 任务中接入 `cargo build -p hameo-server && cargo test -p hameo-e2e --test conformance`；全量运行 §5 命令并完成 M2 验收记录。
- **验收**：§5 全部命令与双平台 CI 全绿，M2 门禁 `B1–B9` 与 `P1–P9` 全部结项。

#### M2-19：崩溃残留 turn 受控收敛与 M2-D「位置」外支撑改动

- [x] M2-19
- **位置**：`crates/core/engine/src/{loop_driver.rs, lib.rs}`、`crates/core/eval/tests/stranded_turn_recovery.rs`、`crates/host/server/Cargo.toml`、`crates/host/server/src/{lib.rs, notify.rs, transport/mod.rs, transport/peer.rs}`、`crates/apps/e2e/{Cargo.toml, src/mock_provider.rs}`、`Cargo.lock`、`docs/{en,zh}/protocol.md`
- **实施要点**：
  - `hameo-core` 新增 `AgentRuntime::recover_stranded_turn`：上一个 server 进程在 turn 处于 `Idle`/`Running`/`Verifying` 时退出（日志无 `TurnEnded`、本进程无执行者）时，经受控 `transition_to()` 收敛——仍有未收敛 Effect 则进入 `AwaitingReconcile`（`TurnEnded` 携带未收敛 Effect 列表），否则进入 `Interrupted`；绝不重放任何 Effect（P0 Effect-First），`Dispatched` 残留交由 `turn/reconcile` 处理。
  - `hameo-server` 启用 tokio `io-std`/`io-util`；新增 `transport/peer.rs`（`ClientPeer` 无界出站帧队列 + server→client 请求挂起表，断开即 fail-closed）与 `notify.rs`（领域事件 → `wire::v1` `session/event` 映射），`lib.rs` 导出新 API。
  - `crates/apps/e2e` 新增 Responses 工具调用 SSE 构造器；协议文档补充崩溃残留 turn 在 `session/load`/`turn/start` 时的收敛语义。
- **验收**：`cargo test -p hameo-eval --test stranded_turn_recovery` 通过，且 M2-16 `conformance` 崩溃对账链路通过。

#### M2-20：M2 代码评审修复（7 个 P1 + 18 个影响上线的 P2）

- [x] M2-20
- **阶段**：M2-D 收尾
- **位置**：
  - 存储与服务端：`crates/host/storage/src/jsonl.rs`、`crates/host/storage/tests/cross_process_lock.rs`、`crates/host/server/src/{router.rs, notify.rs, config.rs, assembly.rs, transport/stdio.rs}`、`crates/host/server/tests/config_assembly_e2e.rs`、`crates/apps/e2e/tests/conformance.rs`
  - 核心层：`crates/core/session/src/{event.rs, projection.rs, store.rs}`、`crates/core/tools/src/pipeline.rs`、`crates/core/context/src/{compaction.rs, assembler.rs}`、`crates/core/engine/src/{loop_driver.rs, steer.rs, tool_batch.rs}`、`crates/core/eval/tests/{agent_loop_e2e.rs, stranded_turn_recovery.rs}`
  - Provider 与本地环境：`crates/host/llm-providers/src/{transport.rs, openai_responses.rs, anthropic.rs, openai_chat.rs}`、`crates/host/llm-providers/tests/provider_sse_integration.rs`、`crates/host/local-env/src/instructions.rs`
  - 文档：`docs/{en,zh}/protocol.md`（崩溃恢复语义）、本清单与 `acceptance-record.md`
- **设计要点**：修复 M2 评审确认的正确性与安全问题，不改变 `wire::v1` 与 `schemas/v1/`；`SessionCreated.approval_mode` 为可选的领域字段（旧日志兼容），在 `session/event` 线上映射中剔除。
- **实施内容**：
  1. **审批（B3）**：`AllowSession` 按工具授权；建议范围不再使用裸程序名或 shell/解释器，客户端返回的范围必须收窄命令；`auto_edit` 只自动批准带路径证据的 `workspace:fs` 写入；审批提示展示完整参数与 `cwd`；`turn/interrupt` 使挂起中的审批立即 fail-closed，派发前再次检查取消；会话审批模式持久化到 `SessionCreated`，重启后不回退到配置默认值。
  2. **Effect 与恢复（B6、P0）**：派发后连接断开视为 `UnknownOutcome`；`recover_stranded_turn` 将从未派发的 `Prepared` Effect 置为 `Cancelled`、为孤立工具调用补"未执行"结果、收敛修复中途停在 `VerificationFailed` 的 turn；`TurnStarted` 之后的上下文错误以 `Failed` + `TurnEnded` 结束，router 在执行出错时补做恢复；steer 在最后一个 step 边界原子关闭，已受理的消息在 `TurnEnded` 前落盘；准入期间即登记 turn，`turn/interrupt`/`turn/steer` 不再返回 `not_found`。
  3. **存储（B7）**：追加写一次写完整行，失败时截回原长度并丢弃缓存句柄；未持锁的读取不截断尾部；会话占用结束时释放跨进程写锁（`session/load` 遇他进程持锁仍返回 `-32006`）。
  4. **上下文（B1、B4）**：压缩不切入当前 turn 的请求、拒绝使请求变大的摘要；摘要以带说明的 `user` 角色发送；`AGENTS.md` 跳过指向搜索根之外的符号链接，超限或非 UTF-8 文件降级为带标注的截断/有损读取。
  5. **Provider（B5）**：流内错误事件按错误类型分类，只有限流和服务端瞬时错误可重试；HTTP 客户端构建失败与请求构建错误不可重试。
  6. **配置（B8）**：解析错误与 CLI 错误不回显配置值；`SecretRef` 位置的裸字符串视为内联密钥；默认会话目录改为 `$HOME/.hameo/sessions`（无 `HOME` 且未配置时报错）；外部嵌套配置段的未知键报错；`instructions.enabled = false` 与 `system_prompt` 同时出现时报错。
- **验收**：每项修复附带离线回归测试，且已确认在旧行为下失败；§5 全量命令（含 D3 与 `cargo package`）全部通过。

---

## 4. 阶段执行顺序

严格按 **`M2-A`（`M2-01`～`M2-05`）→ `M2-B`（`M2-06`～`M2-10`）→ `M2-C`（`M2-11`～`M2-13`）→ `M2-D`（`M2-14`～`M2-17`）** 推进，确保每阶段完成后 workspace 始终处于可编译、全测试通过、无警告且兼容 MSRV 1.89 的健康状态。

---

## 5. 全量验证命令清单

每阶段结束及 M2 整体完成后，在干净工作区依次执行以下命令，全部退出码必须为 0：

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings -W clippy::redundant_clone
HAMEO_REQUIRE_LIVE_HOST_TESTS=1 cargo test --workspace
cargo run -p xtask -- verify
cargo run -p xtask -- schemas --check
cargo run -p xtask -- check-standalone
cargo check -p hameo-protocol --features schema
cargo check --workspace --lib --bins
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps
cargo +1.89 check --workspace --all-targets
```

阶段 M2-D 额外必跑：

```sh
cargo build -p hameo-server && cargo test -p hameo-e2e --test conformance
```

附加检查：
- `cargo check --workspace --all-targets 2>&1 | rg '^warning'` 无任何输出；
- D3 缺失文档检查（排除结构体字段与枚举变体、`tests`/`examples`/`main.rs`/`xtask`/`e2e`）无任何输出；
- M2 完成后：`cargo package --workspace --exclude xtask --exclude hameo-e2e` 退出码为 0，且双平台 CI 全绿。

---

## 6. 验收记录

| ID | 完成日期 | 阶段 / 提交 | 验收输出摘要 | 验收人 |
|---|---|---|---|---|
| M2-01 | 2026-12-10 | `M2-A / d1e47c5` | `cargo test -p hameo-protocol`（19 passed；`--workspace` 含 `schema` 20 passed）与 `xtask schemas --check` 通过；覆盖 `InstantSleeper` 与审批类型序列化往返 | AI (Antigravity) |
| M2-02 | 2026-12-10 | `M2-A / d1e47c5` | `hameo-llm`（15 passed）+ `hameo-session`（8 passed）全通过；覆盖 `TokenUsage::accumulate`、旧 v1 事件兼容、5 种新事件与 `SessionSummaryProjection` | AI (Antigravity) |
| M2-03 | 2026-12-10 | `M2-A / d1e47c5` | `hameo-storage`（unit 3 + integration 2 = 5 passed）：10,000 事件 O(1) 追加耗时比（后 1,000 ≤ 前 1,000 × 2）、双实例与真实双 OS 子进程 `SessionLocked` 均通过 | AI (Antigravity) |
| M2-04 | 2026-12-10 | `M2-A / d1e47c5` | `hameo-llm`（15 passed）+ `hameo-llm-providers`（unit 15 + integration 19 = 34 passed）：覆盖 `Retry-After` 秒数与 IMF-fixdate 解析及 429/503 真实回环头提取 | AI (Antigravity) |
| M2-05 | 2026-12-10 | `M2-A / d1e47c5` | `hameo-tools`（21 passed）+ `hameo-host-local`（31 passed）：覆盖 4×3 策略矩阵全格、4 种审批决定、作用域边界校验、各类 fail-closed 及 `full_auto` 下 Guard 不可绕过 | AI (Antigravity) |
| M2-06 | 2026-12-10 | `M2-B / d1e47c5` | `hameo-context`（13 passed）+ `hameo-host-local`（34 passed）+ `hameo-eval`：覆盖 `SystemPrompt` → `.git` 根止步的 `AGENTS.md` → `Environment` 顺序、密钥脱敏与变更检测 | AI (Antigravity) |
| M2-07 | 2026-12-10 | `M2-B / d1e47c5` | `hameo-context`（13 passed）+ `hameo-eval`：覆盖 `ContextBudgetRequest::resolve()`、原子工具对保留、活跃指令穿透保留、链式二次压缩与多字节 UTF-8 截断安全 | AI (Antigravity) |
| M2-08 | 2026-12-10 | `M2-B / d1e47c5` | `hameo-core`（12 passed）+ `hameo-eval`：验证 `on_event_persisted` 与 store 逐条一致、`ApprovalRequested`/`ApprovalDecided` 全审计及 `AwaitingReconcile` 携带 `TurnEnded` | AI (Antigravity) |
| M2-09 | 2026-12-10 | `M2-B / d1e47c5` | `hameo-core`（12 passed）+ `hameo-eval`：验证 429/`Retry-After`/5xx 重试与 `on_stream_invalidated`、取消中断、多轮恢复、step 边界 `SteerInbox` 与用量累加 | AI (Antigravity) |
| M2-10 | 2026-12-10 | `M2-B / d1e47c5` | `cargo test -p hameo-eval`（unit 4 + e2e 27 = 31 passed）：覆盖指令变更、压缩、重试、审批审计与 Steer 全轨迹离线确定性回放零差异 | AI (Antigravity) |
| M2-11 | 2026-12-10 | `M2-C / d1e47c5` | `hameo-server` lib 单测（11 passed）+ `cargo package`（14 个可发布 crate 零 `yanked`）+ `+1.89` 兼容：引入 `toml 1.2.3`、`tracing-subscriber 0.3.23` 并升级 `Cargo.lock` 中 `serde*` 至 `1.0.230`，覆盖 TOML/JSON + CLI 配置错误、`Debug` 脱敏与明文密钥拒绝 | AI (Antigravity) |
| M2-12 | 2026-12-10 | `M2-C / d1e47c5` | `hameo-server`（lib 11 + `config_assembly_e2e` 3）+ `xtask verify` + `xtask check-standalone`（14 crates）：覆盖一站式装配层、`.with_custom_tool` 注册与 stdio MCP（默认 `DefaultNonIdempotent`）挂载执行 | AI (Antigravity) |
| M2-13 | 2026-12-10 | `M2-C / d1e47c5` | `wc -l crates/host/server/examples/minimal_embed.rs` = 37（≤60），`config_assembly_e2e`（3 passed）覆盖最小嵌入示例、自定义工具/MCP 轨迹回放，以及 `trace` 级别日志、`stderr`、HTTP 敏感头与 `session.v1.jsonl` 零密钥泄露 | AI (Antigravity) |
| M2-18 | 2026-12-10 | `M2-C / d1e47c5` | `hameo-storage`（unit 3 + cross_process_lock 2 = 5 passed）及 `HAMEO_REQUIRE_LIVE_HOST_TESTS=1 cargo test -p hameo-server --test real_provider_and_local_tools_e2e` 连续 3 次 16/16 全通过，零 `SessionLocked` 偶发失败 | AI (Antigravity) |
| M2-14 | 2026-12-10 | `M2-D / d1e47c5` | `hameo-server` `transport::stdio::tests`（2 passed）+ `conformance`（`p1_p2_*`、`p8_*`、`p9_*`）：验证仅 `stderr` 追踪、异步全双工、无效 UTF-8/`-32700`/`-32600`、`id: null`、流水线握手、非阻塞中断与 `BrokenPipe` 处理 | AI (Antigravity) |
| M2-15 | 2026-12-10 | `M2-D / d1e47c5` | `hameo-server` lib（20 passed：含 `router::tests` 4 + `approval::tests` 2 + `notify::tests` 1 + `peer::tests` 1）与 `conformance`（8 passed）：覆盖握手状态机、11 个客户端方法、`turn/start`/`turn/reconcile`/`effect/resolve`/`turn/resume` 锁校验、双向审批、先取消后断开与 EOF <5s 码 0 退出 | AI (Antigravity) |
| M2-16 | 2026-12-10 | `M2-D / d1e47c5` | `cargo build -p hameo-server && cargo test -p hameo-e2e`（13 passed：lib 1 + `conformance` 8 + `harness_smoke` 4）全绿；适配 Cargo 1.100 `build/<pkg>/<hash>/out` 测试目录定位并完整覆盖 P1–P4/P6/P7/P8/P9/B2/B3/B6 与 `SIGKILL` 对账链路 | AI (Antigravity) |
| M2-17 | 2026-12-10 | `M2-D / d1e47c5` | 已接入 `.github/workflows/ci.yml` 与 `justfile`；§5 本地全量流水线全绿（`fmt`/`clippy`/`HAMEO_REQUIRE_LIVE_HOST_TESTS=1 cargo test --workspace` 271 passed/`xtask verify`/`schemas --check`/`check-standalone` 14 crates/`doc`/`+1.89`/D3 零缺失/`cargo package` 14 包零 `yanked`），并完成 `acceptance-record.md`；CI run [50078907645](https://github.com/TuJinSAMA/hameo-agent-runtime/actions/runs/50078907645)：`MSRV (1.89)` 与 `Verify (ubuntu-latest)` 通过；`Verify (macos-latest)` 3 次尝试均因 GitHub macOS arm64 托管 runner 容量不足未被分配（未执行任何步骤），**macOS CI 待补**；本机 macOS arm64 已跑通 §5 全量（见 M2 清单 M2-20） | AI (Antigravity) |
| M2-19 | 2026-12-10 | `M2-D / d1e47c5` | `hameo-eval --test stranded_turn_recovery`（5 passed）+ `hameo-server` lib（20 passed）+ `conformance::p3_crash_kill9_*`（passed）：验证 `recover_stranded_turn` 受控状态流转、`ClientPeer`/`SessionEventForwarder`、SSE 工具调用构造器与 `docs/{en,zh}/protocol.md` 更新 | AI (Antigravity) |
| M2-20 | 2026-12-17 | `M2-D / d1e47c5` | 25 项修复各附回归测试（均确认旧行为下失败）；§5 全量：`fmt`/`clippy`/`HAMEO_REQUIRE_LIVE_HOST_TESTS=1 cargo test --workspace` 292 passed（含 `conformance` 8/8）/`xtask verify`/`schemas --check`/`check-standalone` 14 crates/`--features schema`/`--lib --bins`/`doc -D warnings`/`+1.89`/零 `warning`/D3 零缺失/`cargo package` 14 包校验通过（使用独立 `CARGO_TARGET_DIR`，见变更记录） | AI (Droid) |

---

## 7. 变更记录

| 日期 | 变更 |
|---|---|
| 2026-12-10 | 初版：制定 M2 四阶段执行清单（`M2-01`～`M2-17`），冻结 4 项推荐选型与跨层接口契约（`D-M2-1`～`D-M2-7`） |
| 2026-12-10 | 完成阶段 M2-A（`M2-01`～`M2-05`）实施与全量验证（`HAMEO_REQUIRE_LIVE_HOST_TESTS=1 cargo test --workspace` 218 passed、`fmt`/`clippy`/`xtask`/`doc`/`+1.89` 全绿） |
| 2026-12-10 | 完成阶段 M2-B（`M2-06`～`M2-10`）实施与全量验证（`HAMEO_REQUIRE_LIVE_HOST_TESTS=1 cargo test --workspace` 236 passed、`fmt`/`clippy`/`xtask`/`doc`/`+1.89`/D3 全绿） |
| 2026-12-10 | 完成阶段 M2-C（`M2-11`～`M2-13` 与补充项 `M2-18`）实施与全量验证（`HAMEO_REQUIRE_LIVE_HOST_TESTS=1 cargo test --workspace` 39 个测试套件 249 passed、`fmt`/`clippy`/`xtask`/`doc`/`+1.89`/D3/`cargo package` 零 `yanked` 全绿） |
| 2026-12-10 | 完成阶段 M2-D（`M2-14`～`M2-17` 与 `M2-19`）实施与本地全量验证：`HAMEO_REQUIRE_LIVE_HOST_TESTS=1 cargo test --workspace` 271 passed（含 `conformance` 8/8）、`fmt`/`clippy`/`xtask`/`doc`/`+1.89`/D3/`cargo package --allow-dirty` 全绿，接入 CI 与 `justfile` 并建立 `docs/release/v0.1.0/acceptance-record.md` |
| 2026-12-17 | 新增并完成 `M2-20`（M2 代码评审修复）；同步 `docs/{en,zh}/protocol.md` 崩溃恢复语义；§5 全量复验通过（292 passed）。注：`cargo package` 校验会复用 `target/debug` 中同版本号 registry 依赖的旧编译产物，改动跨 crate 公共类型后需用独立 `CARGO_TARGET_DIR` 校验 |
| 2026-12-17 | M2 结项：M2 全部代码于 `d1e47c5` 提交并推送，§6 与 `acceptance-record.md` 回填提交号；双平台 CI 中 Linux 与 MSRV 通过，macOS 因 GitHub runner 容量不足未执行，待补跑后在验收记录中补充（[run 50078907645](https://github.com/TuJinSAMA/hameo-agent-runtime/actions/runs/50078907645)） |
