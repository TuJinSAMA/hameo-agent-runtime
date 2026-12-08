# Hameo Agent Runtime

English | [中文](https://github.com/TuJinSAMA/hameo-agent-runtime/blob/main/README.zh.md)

**Hameo Agent Runtime** is an open-source, reusable Rust runtime engine for building verifiable, recoverable, and auditable AI agents.

## Architectural Pillars

1. **Strict Core / Host Separation**
   - `crates/core/*` contains pure state machines, protocol definitions, session event models, context orchestration seams, tool pipelines, and verification gates with zero direct local filesystem, subprocess, network, or database dependencies.
   - `crates/host/*` owns concrete persistence, multi-vendor LLM wire adapters, local/remote execution environments, and transport servers.
2. **Auditable Event-Sourced Sessions**
   - Every turn, step, tool invocation, side effect, and model dispatch is captured in an append-only versioned session log (`VisibilityScope` cleanly distinguishes audit-only records from model-eligible inputs, while supporting redacted or addressable `EvidenceRef` artifacts).
   - `hameo-eval` reconstructs historical model inputs deterministically offline without live API calls.
3. **Effect-First Execution & Safe Resume**
   - Every tool declares an explicit `EffectDeclaration` (`ReadOnly`, `IdempotentWrite`, `NonIdempotentExternal`).
   - Non-idempotent external effects in `UnknownOutcome` (e.g., after a timeout or crash) are never blindly retried; recovery flows through explicit reconciliation and evidence reporting.
4. **Verification-First Completion**
   - A model stopping tool calls never implies task completion. Turns must pass through `Verifying` and satisfy registered `Verifier` checks inside `VerificationGate` (including `EffectSettledVerifier`) before reaching `VerifiedComplete`.

## Workspace Layout

```text
crates/
├── core/
│   ├── protocol/        # Domain identifiers, error codes, JSON-RPC wire types
│   ├── llm/             # Vendor-neutral messages, streaming chunks, ModelProvider seam
│   ├── session/         # Event-sourced log, visibility scopes, projections
│   ├── context/         # Pluggable context curation & provenance assembly
│   ├── tools/           # Effect ledger, capability traits, monotonic guard pipeline
│   ├── verify/          # VerificationGate & built-in effect-settlement checks
│   ├── engine/          # TurnState machine & hameo-core facade
│   └── eval/            # Offline deterministic replay verification
└── host/
    ├── storage/         # Versioned append-only JSONL persistence
    ├── llm-providers/   # OpenAI Responses, OpenAI Chat Completions, Anthropic Messages
    ├── local-env/       # Root-confined local FS, process, sandbox, fail-closed guards
    └── server/          # Standardized Host Daemon (Stdio JSON-RPC 2.0)
xtask/                   # Architectural boundary & repository verification gates
schemas/                 # Reserved for generated protocol JSON Schemas
sdks/                    # Reserved for future multi-language SDKs
```

Interactive CLI and TUI frontends live in separate downstream repositories and attach to `hameo-server` over Stdio JSON-RPC 2.0.

## Documentation

- [Architecture Guide (English)](https://github.com/TuJinSAMA/hameo-agent-runtime/blob/main/docs/en/architecture.md)
- [架构设计文档 (中文)](https://github.com/TuJinSAMA/hameo-agent-runtime/blob/main/docs/zh/architecture.md)
- [ADR-0001: Core/Host Separation & Foundations](https://github.com/TuJinSAMA/hameo-agent-runtime/blob/main/docs/adr/0001-core-host-separation-and-foundations.md)
- [Contributing Guide](https://github.com/TuJinSAMA/hameo-agent-runtime/blob/main/CONTRIBUTING.md)

## Quick Verification

Requires Rust 1.89+ (Edition 2024) and [`just`](https://github.com/casey/just):

```sh
just verify
```

## License

Licensed under the [Apache License, Version 2.0](https://github.com/TuJinSAMA/hameo-agent-runtime/blob/main/LICENSE).
