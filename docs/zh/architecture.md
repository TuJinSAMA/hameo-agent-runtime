# Hameo 架构设计文档

[English Version](../en/architecture.md)

## 1. 设计理念

Hameo 将**核心状态机与安全策略**（`crates/core/*`）与**具体宿主 IO 及协议实现**（`crates/host/*`）彻底解耦，并围绕三条核心主轴构建运行时：

1. **输入可追溯与可见性隔离**：任何影响模型输入的运行时信息都具备明确来源，已发出的模型请求支持离线审计重建。同时明确区分**日志可见**与**模型可见**：通过 `VisibilityScope` 隔离 `AuditOnly` 诊断或受限事件，并通过 `EvidenceRef` 支持脱敏与可寻址外部资源引用。
2. **Effect-First（副作用优先与安全续跑）**：每个工具在调用前声明 `EffectClass`，执行全程记录 `Prepared -> Dispatched -> Succeeded | Failed | Cancelled | UnknownOutcome` 状态账本。处于 `UnknownOutcome` 的非幂等外部副作用绝不盲目自动重放，必须先走对账（Reconcile）或交由显式决策处理。
3. **Verification-First（验证门禁驱动完成）**：模型停止发起工具调用仅进入 `TurnState::Verifying`，绝不允许跳过门禁直接进入 `VerifiedComplete`。`VerificationGate` 聚合所有已注册 `Verifier`（含内置的 `EffectSettledVerifier`）的裁决。

## 2. Crate 职责与单向依赖图

依赖严格保持单向无环，`crates/core/*` 绝对禁止反向依赖 `crates/host/*`：

- `hameo-protocol`：跨域强类型 ID（`SessionId`、`RunId`、`TurnId`、`StepId`、`EffectId`、`ToolCallId`、`IdempotencyKey`、`EventSeq`）、稳定 `ErrorCode` 与 JSON-RPC 2.0 线缆类型。
- `hameo-llm`：多厂商统一消息/流式模型、`ModelIdentity`、`ReasoningMeta`、`EvidenceRef`、`ModelCallOptions`（含结构化输出、推理、续传）、`ModelCallRequest`/`ModelCallSpec` 与 `ModelProvider` Trait。
- `hameo-session`：Append-only 事件封装、`VisibilityScope`、`SessionStore` 与 `SessionProjection`。
- `hameo-context`：可插拔的 `ContextCurator`（规则策展或独立模型策展）与支持来源感知推理投影的 `ContextAssembler` 接缝（支持未来通过实验比较图上下文与线性策略）。
- `hameo-tools`：`EffectRecord` 状态机、环境无关能力 Trait（`SandboxPolicy`、`ApprovalProvider`）、`ToolCatalog` 命名空间与延迟发现机制（`tool_search`）及固定顺序的多段守卫管道。
- `hameo-verify`：`Verifier`、`EffectSettledVerifier`、按需挂载的 `StructuredOutputVerifier` 与 `VerificationGate`。
- `hameo-core`：`TurnState` 状态机、`RuntimeConfigRequest::resolve()`、可插拔 `StepCallPolicy` 与对外门面 `RuntimeFacade`。
- `hameo-eval`：`DeterministicReplayChecker` 离线回放与请求一致性校验。
- `hameo-storage`：版本化 `session.v1.jsonl` 追加日志与崩溃截断尾行修复。
- `hameo-llm-providers`：脱敏配置校验（含端点默认选项、受控扩展、请求侧推理开关与结构化输出门控）、三层显式协议兼容画像、Responses 增量续传状态机与 OpenAI Responses、OpenAI Chat Completions、Anthropic Messages 适配器。
- `hameo-host-local`：严格限制在工作区根目录内的本地文件系统与 9 个核心工作区工具（`list_dir`、`glob_files`、`search_files`、`read_file`、`write_file`、`edit_file`、`apply_patch`、`view_image`、`run_command`）、按需延迟挂载的 5 个后台/PTY 托管进程工具（`start_process`、`read_process_output`、`write_process_input`、`stop_process`、`list_processes`）、macOS/Linux OS 级进程沙箱、脱敏落盘溢出（`EvidenceRef`）及默认拒绝审批/单调守卫实现。
- `hameo-mcp`：支持 Stdio 与 Streamable HTTP（JSON + SSE）的宿主 MCP 客户端适配器、安全降级的 `McpEffectPolicy`（默认全量按非幂等外部工具处理）、64 字符防碰撞 wire 命名规范化与 `ToolCatalog` 延迟注册。
- `hameo-host-web`：具备 SSRF 私有网段/IPv4-mapped IPv6 拦截、DNS pinning、逐跳重定向重校验、流式字节上限与 HTML 提取能力的受控 `web_fetch` 工具及 `NetworkMonotonicGuard` 单调网络守卫。
- `hameo-server`：面向独立 CLI/TUI 与 SDK 的 JSON-RPC 路由及 `StdioTransport` 服务。

`xtask verify` 会机械校验上述 Core/Host 边界，并阻止任何 `crates/core/*` crate 引入网络/数据库库或开启 `tokio` 的 `fs`/`process`/`net`/`io-std`/`signal`/`full` 特性。
