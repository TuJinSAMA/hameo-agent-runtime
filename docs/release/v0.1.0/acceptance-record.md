# Hameo Agent Runtime v0.1.0 验收记录

> 本文件依据 [v0.1.0 发布标准](release-standard.md) §8 模板记录各阶段门禁的正式验收证据。
> 详细执行明细与阶段记录见：[M0 清单](todo-build-fixes.md)、[M1 清单](todo-m1-protocol.md)、[M2 清单](todo-m2-runtime-and-server.md)。

| ID | 结果（通过/失败） | 日期 | 提交 | 证据（命令输出摘要、CI 链接、日志路径） | 验收人 |
|---|---|---|---|---|---|
| A1–A7 | 通过 | 2026-12-08 | `13c77a2` | 见 [todo-build-fixes.md §6](todo-build-fixes.md#6-%E9%AA%8C%E6%94%B6%E8%AE%B0%E5%BD%95)；CI `Verify (macos-latest)` / `Verify (ubuntu-latest)` / `MSRV (1.89)` 全绿：<https://github.com/TuJinSAMA/hameo-agent-runtime/actions/runs/48012293876>；M2-D 完成后已复验 `xtask check-standalone`（14 包全 ok）、`cargo doc`、`+1.89`、`cargo package` 零警告/零 `yanked` | AI (Antigravity) |
| B1 | 通过 | 2026-12-10 | `d1e47c5` | `hameo-context`（13 passed）、`hameo-host-local`（34 passed）、`hameo-eval`（`agent_loop_e2e` 27 passed）与 `hameo-server config_assembly_e2e`（3 passed）验证 `SystemPrompt` → `.git` 根止步 `AGENTS.md` → `Environment` 顺序、密钥脱敏、变化检测与回放重建（CLI 场景 S12 待 M4）；2026-12-17 经 M2-20 评审修复后复验通过：`AGENTS.md` 符号链接越界跳过、超限/非 UTF-8 降级读取（`skips_symlinks_*`） | AI (Antigravity) |
| B2 | 通过 | 2026-12-10 | `d1e47c5` | `hameo-core`（12 passed）+ `hameo-server`（20 passed）+ `hameo-e2e conformance::p3_b2_b6_full_lifecycle_steer_replay_and_jsonl_exact_parity`（passed）验证 `session/event` 通知与 `session.v1.jsonl` 逐条 `seq`/payload 完全一致、无间隔递增、`stream_delta` 带 `turn_id`/`step_id` 及 `session/load` `from_seq` 补发 | AI (Antigravity) |
| B3 | 通过 | 2026-12-10 | `d1e47c5` | `hameo-tools`（21 passed）+ `hameo-host-local`（34 passed）+ `hameo-server`（20 passed）+ `hameo-e2e conformance::p3_b3_bidirectional_approval_modes_grants_and_restart_reset` 验证 4×3 策略表、4 种决定、fail-closed、`ApprovalRequested`/`ApprovalDecided` 审计落盘、重启不恢复内存授权及 Guard 不可绕过（CLI 场景 S3 待 M4）；2026-12-17 经 M2-20 评审修复后复验通过：`AllowSession` 按工具授权、审批范围必须收窄、`auto_edit` 仅限带路径的文件写入、提示展示参数与 `cwd`、中断时审批 fail-closed、审批模式持久化（`approval_scopes_must_narrow_*`、`e2e_interrupt_during_approval_*`、`session_approval_mode_survives_router_restart`） | AI (Antigravity) |
| B4 | 通过 | 2026-12-10 | `d1e47c5` | `hameo-context`（13 passed）+ `hameo-eval`（`agent_loop_e2e` 27 passed）验证 Token 预算阈值触发压缩、`ContextCompacted` 范围记录与确定性回放零差异（CLI 场景 S7 待 M4）；2026-12-17 经 M2-20 评审修复后复验通过：压缩不切入当前请求、拒绝使请求变大的摘要、摘要改为带说明的 `user` 角色（`plan_compaction_never_summarizes_*`、`plan_compaction_rejects_*`） | AI (Antigravity) |
| B5 | 通过 | 2026-12-10 | `d1e47c5` | `hameo-llm`（15 passed）+ `hameo-llm-providers`（15 unit + 19 integration）+ `hameo-core`（12 passed）+ `hameo-eval`（27 passed）+ `hameo-e2e conformance::p3_b2_b6_full_lifecycle_steer_replay_and_jsonl_exact_parity` 验证 `Retry-After`、指数退避与抖动、`ProviderRetry` 落盘、`on_stream_invalidated` 与 turn/会话用量汇总（CLI 场景 S10 待 M4）；2026-12-17 经 M2-20 评审修复后复验通过：流内错误按类型分类，永久错误不再重试（`in_stream_provider_errors_are_retryable_only_for_transient_kinds`） | AI (Antigravity) |
| B6 | 通过 | 2026-12-10 | `d1e47c5` | `hameo-core`（12 passed）+ `hameo-eval`（`agent_loop_e2e` 27 passed + `stranded_turn_recovery` 5 passed）+ `hameo-e2e conformance`（`p1_p2_*`、`p3_b2_b6_*`、`p3_crash_kill9_*`）验证多轮对话、重启后 `session/load` 恢复、`turn/interrupt` 与 `turn/steer` step 边界注入（CLI 场景 S5/S9/S11 待 M4）；2026-12-17 经 M2-20 评审修复后复验通过：steer 不丢失、恢复时取消 `Prepared`、补齐孤立工具调用结果、收敛 `VerificationFailed`、上下文错误以 `Failed` 结束、准入期间可中断（`e2e_steer_accepted_*`、`recover_cancels_*`、`recover_closes_*`、`e2e_context_errors_*`、`interrupt_and_steer_reach_*`） | AI (Antigravity) |
| B7 | 通过 | 2026-12-10 | `d1e47c5` | `hameo-storage`（3 unit + 2 `cross_process_lock`）+ `hameo-e2e conformance::p4_error_code_mapping_live_and_contract` 验证 10,000 事件 O(1) 追加、RAII `SessionLockFile::unlock()` 及跨进程 `SessionLocked`（`-32006`）拦截；2026-12-17 经 M2-20 评审修复后复验通过：写入失败可恢复、未持锁读取不截断、会话占用结束释放写锁（`failed_append_*`、`reader_without_lock_*`、`finished_requests_release_session_write_lock`） | AI (Antigravity) |
| B8 | 通过 | 2026-12-10 | `d1e47c5` | `hameo-server`（20 lib + 3 `config_assembly_e2e`）验证 TOML/JSON + CLI `Request::resolve()`、一站式 `RuntimeAssembler`、结构化配置错误、trace 级别日志/stderr/`session.v1.jsonl` 零密钥泄露，以及 `wc -l crates/host/server/examples/minimal_embed.rs` = 37（≤60）；2026-12-17 经 M2-20 评审修复后复验通过：解析/CLI 错误不回显配置值、默认会话目录移出工作区、嵌套未知键报错（`parse_and_cli_errors_never_echo_config_values`、`default_session_dir_*`、`rejects_unknown_nested_*`） | AI (Antigravity) |
| B9 | 通过 | 2026-12-10 | `d1e47c5` | `hameo-server config_assembly_e2e`（3 passed）+ `hameo-e2e conformance::p3_crash_kill9_reconcile_resolve_resume_never_replays_effect` 验证自定义 `ToolHandler` 与 stdio MCP server（默认 `McpEffectPolicy::DefaultNonIdempotent`）挂载执行（CLI 场景 S8 待 M4） | AI (Antigravity) |
| P1 | 通过 | 2026-12-10 | `d1e47c5` | `hameo-protocol`（20 passed）+ `hameo-server`（`transport::stdio::tests`）+ `hameo-e2e conformance::p1_p2_handshake_framing_null_ids_batches_and_concurrent_interrupt` 验证 NDJSON、双向通信、并发中断不阻塞、`"id": null` 与批请求拒绝 `-32600` | AI (Antigravity) |
| P2 | 通过 | 2026-12-10 | `d1e47c5` | `hameo-server`（`router::tests::handshake_gates_methods_until_initialized`）+ `hameo-e2e conformance::p1_p2_handshake_framing_null_ids_batches_and_concurrent_interrupt` 验证强制 `runtime/initialize`、未初始化 `-32002`、主版本不匹配 `-32003`、重复 `-32005` 及能力协商 | AI (Antigravity) |
| P3 | 通过 | 2026-12-10 | `d1e47c5` | `hameo-server`（`router::tests::*`）+ `hameo-e2e conformance`（8/8 passed）覆盖全部 11 个客户端方法、`session/event`、`approval/request`（`input/request` 单测在 `approval::tests` 覆盖）、`turn/start` 非阻塞及 `SIGKILL` → `turn/reconcile` → `effect/resolve` → `turn/resume` 零重放链路（CLI 场景 S6 待 M4）；2026-12-17 经 M2-20 评审修复后复验通过：`conformance` 8/8；`-32006` 用例改为由测试进程持有锁文件 | AI (Antigravity) |
| P4 | 通过 | 2026-12-10 | `d1e47c5` | `hameo-protocol`（20 passed）+ `hameo-e2e conformance::p4_error_code_mapping_live_and_contract` 验证 `-32700..-32603` 与全部 16 个应用错误码 `-32000..-32015` 映射及 `error.data`（`code` + `kind`） | AI (Antigravity) |
| P5 | 通过 | 2026-12-10 | `d1e47c5` | `cargo run -p xtask -- schemas --check`（4 schema files up to date）+ `cargo check -p hameo-protocol --features schema` 退出码 0 | AI (Antigravity) |
| P6 | 通过 | 2026-12-10 | `d1e47c5` | `docs/{en,zh}/protocol.md` 同步更新（含崩溃残留 turn 收敛语义）+ `hameo-e2e conformance::p6_unknown_server_event_and_unknown_fields_tolerated` 验证未知事件与未知增量字段容忍 | AI (Antigravity) |
| P7 | 通过 | 2026-12-10 | `d1e47c5` | `cargo build -p hameo-server && cargo test -p hameo-e2e --test conformance`（8/8 passed）；已接入 `.github/workflows/ci.yml` 与 `justfile`；CI run [50078907645](https://github.com/TuJinSAMA/hameo-agent-runtime/actions/runs/50078907645)：`MSRV (1.89)` 与 `Verify (ubuntu-latest)` 通过；`Verify (macos-latest)` 3 次尝试均因 GitHub macOS arm64 托管 runner 容量不足未被分配（未执行任何步骤），**macOS CI 待补**；本机 macOS arm64 已跑通 §5 全量（见 M2 清单 M2-20） | AI (Antigravity) |
| P8 | 通过 | 2026-12-10 | `d1e47c5` | `hameo-e2e conformance::p8_trace_level_stdout_purity_secret_redaction_and_version_flag` + `JsonRpcTestClient` 全套严格帧校验验证 `trace` 级别下 `stdout` 零非协议输出且 `stderr`/JSONL 密钥脱敏 | AI (Antigravity) |
| P9 | 通过 | 2026-12-10 | `d1e47c5` | `hameo-server`（`transport::stdio::tests`）+ `hameo-e2e conformance::p9_eof_during_pending_approval_fails_closed_interrupts_and_exits_within_5s` 验证审批挂起关闭 `stdin` 后记录 `FailClosedDisconnect` 拒绝与 `Interrupted` 并在 <5s 码 0 退出；2026-12-17 经 M2-20 评审修复后复验通过：审批挂起时中断立即 fail-closed（`e2e_interrupt_during_approval_fails_closed_without_dispatch`） | AI (Antigravity) |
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
