# Hameo Agent Runtime

[English](README.md) | 中文

**Hameo Agent Runtime** 是一个开源、可复用的 Rust Agent 运行时底座，专注于**可验证完成（Verification-First）**、**副作用优先恢复（Effect-First）**与**确定性回放审计**。

## 四大架构支柱

1. **Core / Host 严格单向隔离**
   - `crates/core/*` 纯核心层保持环境无关，不包含本机文件系统、子进程、OS 沙箱、网络或数据库驱动依赖。
   - `crates/host/*` 宿主层承载版本化持久化、多厂商模型协议适配、本地/远程执行环境与标准协议服务。
2. **可审计的事件溯源 Session**
   - Turn、Step、工具调用、副作用账本与已发出的模型请求元数据均以 Append-only 日志记录；通过 `VisibilityScope` 严格区分“审计日志可见”与“模型上下文可见”，并支持脱敏占位与可寻址 `EvidenceRef`。
   - `hameo-eval` 支持完全离线的请求重建与一致性校验。
3. **Effect-First（副作用先于重试）**
   - 每个工具显式声明 `EffectClass`（`ReadOnly` / `IdempotentWrite` / `NonIdempotentExternal`）。
   - 当非幂等外部调用进入 `UnknownOutcome`（如超时或中断），系统严禁静默重放，必须先执行状态对账（Reconcile）或回传结构化证据。
4. **Verification-First（完成态门禁）**
   - 模型停止调用工具不代表任务结束；Turn 必须经过 `Verifying` 阶段并通过 `VerificationGate`（内置 `EffectSettledVerifier` 等检查器）后，才允许进入 `VerifiedComplete`。

## 目录结构

```text
crates/
├── core/
│   ├── protocol/        # 领域语义 ID、稳定错误码、JSON-RPC 协议类型
│   ├── llm/             # 多厂商统一消息/流抽象、EvidenceRef、ModelProvider
│   ├── session/         # Append-only 事件模型、可见性边界、Projection
│   ├── context/         # 可插拔上下文策展与来源追踪
│   ├── tools/           # Effect 账本与状态机、Capability Traits、单调守卫管道
│   ├── verify/          # VerificationGate 与副作用收敛验证器
│   ├── engine/          # TurnState 状态机与 hameo-core 门面
│   └── eval/            # 离线确定性回放校验
└── host/
    ├── storage/         # 版本化 Append-only JSONL 持久化
    ├── llm-providers/   # OpenAI Responses / Chat Completions + Anthropic Messages
    ├── local-env/       # 工作区受限的本地 FS / Process / Sandbox 与默认策略
    └── server/          # 标准化宿主服务（优先 Stdio JSON-RPC 2.0）
xtask/                   # 依赖边界检查与仓库门禁任务
schemas/                 # 预留协议 JSON Schema 导出目录
sdks/                    # 预留多语言 SDK 目录
```

交互式 CLI 与 TUI 客户端由独立的下游项目实现，并通过 Stdio JSON-RPC 2.0 挂载到 `hameo-server`。

## 文档索引

- [中文架构设计文档](docs/zh/architecture.md)
- [English Architecture Guide](docs/en/architecture.md)
- [ADR-0001：Core/Host 分层与基础决策](docs/adr/0001-core-host-separation-and-foundations.md)
- [贡献指南](CONTRIBUTING.md)

## 本地验证

需要 Rust 1.89+（Edition 2024）与 `just`：

```sh
just verify
```

## 开源协议

基于 [Apache License 2.0](LICENSE) 开源。
