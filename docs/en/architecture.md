# Hameo Architecture Guide

[中文版本](../zh/architecture.md)

## 1. Design Philosophy

Hameo separates **what an agent turn is allowed to do** (`crates/core/*`) from **how a host machine or remote environment performs IO** (`crates/host/*`). Every runtime decision is anchored around three principles:

1. **Auditable Inputs, Bounded Visibility**: Any runtime fact influencing a model call must have traceable provenance, and sent model requests must be auditable or reconstructable offline. At the same time, *logged != model-visible*: `VisibilityScope` isolates `AuditOnly` runtime diagnostics and restricted records from `ModelEligible` context, while `EvidenceRef` keeps secrets and large binary artifacts out of inline logs.
2. **Effect-First Recovery**: Side effects are declared up front (`EffectClass`) and tracked across `Prepared -> Dispatched -> Succeeded | Failed | Cancelled | UnknownOutcome`. A `NonIdempotentExternal` effect in `UnknownOutcome` never triggers automatic replay without reconciliation.
3. **Verification-First Completion**: Stopping tool emission enters `TurnState::Verifying`, never `VerifiedComplete` directly. `VerificationGate` requires every registered `Verifier` (including `EffectSettledVerifier`) to pass.

## 2. Crate Dependency DAG

Dependencies flow strictly downward within `crates/core/*`, and `crates/host/*` depends on `crates/core/*` — never the reverse:

- `hameo-protocol`: domain Newtype IDs, stable `ErrorCode`, `FailureKind`, JSON-RPC 2.0 wire types.
- `hameo-llm`: vendor-neutral messages, `ModelIdentity`, `ReasoningMeta`, `EvidenceRef`, `ModelCallOptions` (structured output, reasoning, continuation), `ModelCallRequest`/`ModelCallSpec`, `ModelProvider`.
- `hameo-session`: `SessionEventEnvelope`, `VisibilityScope`, `SessionStore`, `SessionProjection`.
- `hameo-context`: pluggable `ContextCurator` (rule-based or curator-model) and provenance-aware `ContextAssembler`.
- `hameo-tools`: `EffectRecord` state machine, pure `SandboxPolicy` / `ApprovalProvider` capability traits, namespace-aware `ToolCatalog` with deferred `tool_search`, and the monotonic `ToolPipeline` (`pre-execute` -> fail-closed `approval` -> `MonotonicGuard`s).
- `hameo-verify`: `Verifier`, `EffectSettledVerifier`, opt-in `StructuredOutputVerifier`, `VerificationGate`.
- `hameo-core`: `TurnState` state machine, `RuntimeConfigRequest::resolve()`, pluggable `StepCallPolicy`, `RuntimeFacade`.
- `hameo-eval`: `DeterministicReplayChecker` verifying offline request reconstruction and active tool-plan replay.
- `hameo-storage`: append-only `session.v1.jsonl` persistence with optional truncated-tail repair.
- `hameo-llm-providers`: endpoint validation with redacted secrets, endpoint default options, request-side reasoning/structured-output/extension controls, Responses continuation state machine, 3-tier compatibility profiles, and OpenAI Responses, OpenAI Chat Completions, and Anthropic Messages adapters.
- `hameo-host-local`: root-confined `.gitignore`-aware workspace filesystem and 9 always-loaded core workspace tools (`list_dir`, `glob_files`, `search_files`, `read_file`, `write_file`, `edit_file`, `apply_patch`, `view_image`, `run_command`), 5 deferred managed background/PTY process tools (`start_process`, `read_process_output`, `write_process_input`, `stop_process`, `list_processes`), macOS/Linux OS-level process sandboxing, secret-redacted spill-to-disk (`EvidenceRef`), and fail-closed defaults/monotonic guards.
- `hameo-mcp`: host MCP client supporting Stdio and Streamable HTTP (JSON + SSE) transports, fail-safe `McpEffectPolicy` defaulting remote tools to `NonIdempotentExternal`, collision-resistant wire naming, and deferred `ToolCatalog` mounting.
- `hameo-host-web`: SSRF-hardened `web_fetch` tool (private/loopback/metadata/IPv4-mapped IPv6 blocking, DNS pinning, per-hop redirect validation, bounded streaming, pure-Rust HTML extraction) paired with `NetworkMonotonicGuard`.
- `hameo-server`: JSON-RPC `RpcRouter` and `StdioTransport` daemon for external CLI/TUI and SDK clients.

The `xtask verify` command mechanically enforces Core/Host isolation and prevents `tokio` IO features (`fs`, `process`, `net`, `io-std`, `signal`, `full`) from entering `crates/core/*`.
