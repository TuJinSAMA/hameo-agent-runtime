# ADR-0001: Core/Host Separation, Three-Tier Governance, and v0.1 Foundations

- **Status**: Accepted
- **Date**: 2026-11-29

## Context

`hameo-agent-runtime` aims to be an open-source, reusable Rust agent runtime emphasizing auditable execution, Effect-First recovery after interruptions or timeouts, and Verification-First completion gates, while supporting downstream standalone CLI/TUI applications and future multi-language SDKs.

## Decisions

1. **Strict Core / Host Separation (P1)**
   - Split the Cargo workspace into `crates/core/*` (pure domain logic, Edition 2024, `#![forbid(unsafe_code)]`, zero direct local IO/network/database crates) and `crates/host/*` (storage, LLM protocol adapters, local execution capabilities, and RPC server).
   - Enforce this boundary mechanically in CI/local verification via `xtask check-deps`.

2. **Three-Tier Normative Governance (P0 / P1 / P2)**
   - **P0 Invariants** guard safety and correctness (legal state transitions, fail-closed monotonic guards, never auto-retrying `UnknownOutcome` non-idempotent effects, mandatory verification gates, traceable model input provenance with separate audit/model visibility, and clean-room licensing compliance).
   - **P1 Engineering Contracts** govern Rust lint tiers (keeping `redundant_clone` advisory, enabling `await_holding_invalid_type` only after concrete resource guards exist), semantic domain Newtypes, layered `thiserror` error mapping, and explicit `Request::resolve() -> Spec`.
   - **P2 Evolution Guidelines** keep experimental designs reversible without blocking v0.1 iteration.

3. **v0.1 Concrete Scope Choices (P2)**
   - **Session Persistence**: `InMemorySessionStore` + versioned append-only `session.v1.jsonl` (`hameo-storage`), deferring SQLite metadata indexing until query scale requires it.
   - **Host Transport**: Prioritize Stdio JSON-RPC 2.0 (`hameo-server`) so separate CLI/TUI clients can attach cleanly while preserving router/transport decoupling for future HTTP/WebSocket servers.
   - **Multi-Provider LLM Surface**: Model vendor-neutral contracts around three concrete wire families from day one (OpenAI Responses, OpenAI Chat Completions, Anthropic Messages).
   - **Context Orchestration**: Establish `ContextCurator` and `ContextAssembler` traits with a linear deterministic baseline so graph-based context curation and curator-model experiments can be benchmarked objectively via `hameo-eval`.

## Consequences

- Downstream CLI/TUI tools remain decoupled in separate repositories communicating via JSON-RPC.
- New capabilities can swap host implementations (local, containerized, remote) without touching core state machines.
- Experimental context strategies can be evaluated against deterministic replay baselines before locking in a single representation.
