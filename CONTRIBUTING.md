# Contributing to Hameo Agent Runtime

Thank you for your interest in contributing to **Hameo Agent Runtime**.

## Design & Clean-Room Policy

- Hameo is developed around independent interface contracts, explicit invariants, and clean-room Rust implementations.
- Studying external specifications, standards, and design patterns is encouraged; copying third-party code without compatible licensing, removing copyright notices, or pasting unreviewed external snippets is strictly prohibited.
- Any compliant reuse of Apache-2.0-compatible code must undergo license review and preserve upstream attribution and notices.

## Governance Tiers

1. **P0 Invariants** (cannot be bypassed): state machine validity, monotonic permission/approval guards, no blind retry of `UnknownOutcome` non-idempotent effects, mandatory verification gates before `VerifiedComplete`, and traceable model input provenance.
2. **P1 Engineering Contracts**: Core/Host unidirectional dependency separation, domain Newtypes for cross-boundary IDs, layered `thiserror` errors with stable codes, explicit `Request::resolve() -> Spec`, and offline unit/replay tests.
3. **P2 Evolution Guidelines**: experimental strategies (such as graph context curation, session migration layers, additional host transports, and multi-language SDKs) governed via ADRs in `docs/adr/`.

## Proposing Architectural Changes

For significant changes to P1 contracts or P2 directions, add a numbered Architecture Decision Record under `docs/adr/` explaining context, options considered, decision rationale, and consequences before modifying code.

## Verification Before Opening a PR

Run the workspace verification suite locally:

```sh
just verify
```

Or run individual steps:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings -W clippy::redundant_clone
cargo test --workspace
cargo run -p xtask -- verify
```
