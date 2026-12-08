# ADR-0015: In-Repository Reference CLI over Stdio JSON-RPC

- **Status**: Accepted
- **Date**: 2026-12-08
- **Amends**: [ADR-0001](./0001-core-host-separation-and-foundations.md), Consequences ("Downstream CLI/TUI tools remain decoupled in separate repositories communicating via JSON-RPC."). The JSON-RPC boundary is reaffirmed; only the repository placement of the reference CLI changes.

## Context

- ADR-0001 placed interactive CLI/TUI frontends in separate downstream repositories that attach to `hameo-server` over Stdio JSON-RPC 2.0. The same statement appears in `README.md:44`, `README.zh.md:44`, and `sdks/README.md:3`.
- The [v0.1.0 release standard](../release/v0.1.0/release-standard.md) requires the runtime to be proven end to end through a real client process, both offline (scripted mock provider) and against real providers. Today nothing in the repository exercises the protocol the way a product would:
  - `hameo-server` routes only `runtime/ping` and `runtime/capabilities` (`crates/host/server/src/router.rs:42`, `:49`).
  - The live acceptance suite (`crates/host/server/examples/acceptance_live.rs`) drives the Rust API directly.
- A client in a separate repository would couple releases across repositories while the protocol is still being designed. Every protocol change would need coordinated changes, versions, and CI in two places, and breakages would surface only after a runtime release.
- Embedding the runtime in-process inside the CLI would be faster to build. But then the project's own primary client would bypass the protocol, and third-party frontends and future SDKs would rely on the least-tested path.

## Decisions

```mermaid
flowchart LR
  CLI[hameo-cli / hameo] -- stdio JSON-RPC v1 --> SRV[hameo-server]
  CLI -. only workspace dependency .-> PROTO[hameo-protocol]
  SRV --> HOST[host crates]
  HOST --> CORE[core crates]
  E2E[hameo-e2e, unpublished] -- spawns --> CLI
  E2E -- spawns, conformance --> SRV
  E2E -. assertions only .-> CORE
```

1. **The reference CLI lives in this repository.**
   - Add `crates/apps/cli` (package `hameo-cli`, binary `hameo`) as a workspace member. It is versioned and released together with the runtime crates.
   - `crates/apps/` is a new group for executables that are clients of the runtime. It belongs neither to core nor to host.

2. **Stdio JSON-RPC is the CLI's only integration path.**
   - `hameo-cli` talks to the runtime only through protocol v1, over the stdio of a `hameo-server` child process.
   - Its only workspace dependency, across `[dependencies]`, `[dev-dependencies]`, and `[build-dependencies]`, is `hameo-protocol`. It must not link `hameo-core` or any host crate, and it must not read or write session logs directly.
   - This decision constrains the reference CLI, not the runtime's public API. Third-party embedders may keep using the Rust API in-process.

3. **Process model.** The CLI spawns `hameo-server` as a child process, speaks NDJSON over the child's stdin and stdout, and owns the child's lifetime.
   - **Server discovery order**: `--server <path>` flag → `HAMEO_SERVER` environment variable → a `hameo-server` executable in the same directory as the running `hameo` → `PATH`. If none is found, the CLI exits with a clear error. It never falls back to an in-process runtime.
   - **Output streams**: the server's stdout carries protocol frames only. Its stderr carries logs and diagnostics, and the CLI never parses it.
   - **Disconnect**: when the client disconnects (stdin EOF, CLI exit, or crash), the server cancels running turns and resolves every pending `approval/request` as denied. It persists both outcomes before it exits.
   - **No orphans**: the CLI terminates the child on normal exit, on Ctrl-C, and on its own errors. No `hameo-server` process may outlive the CLI that started it.

4. **Wire DTOs are separate from internal types.**
   - The protocol is defined by dedicated wire types in a versioned module of `hameo-protocol` (for example, `hameo_protocol::wire::v1`). JSON Schemas under `schemas/v1/` are generated from these types.
   - `hameo-server` maps between the wire types and the internal engine and session types.
   - Internal types such as `SessionEventPayload` and `TurnTerminal` may change during 0.x without changing the wire format. Within 0.1.x, the v1 wire format is additive-only.

5. **Requests flow in both directions, and approvals fail closed.**
   - Both peers may send requests. The server sends `approval/request` and `input/request` to the client and holds the affected tool call until a response arrives.
   - Each of the following counts as a denial: no response, a malformed response, an error response, an expired timeout (when one is configured), or a disconnect.
   - This is the same fail-closed rule the tool pipeline already applies when no approver is configured or the approver returns an error (`crates/core/tools/src/pipeline.rs:362-382`).

6. **End-to-end tests drive the real binaries.**
   - Add an unpublished workspace member `crates/apps/e2e` (package `hameo-e2e`, `publish = false`). It builds and spawns the real `hameo` and `hameo-server` binaries, serves scripted provider responses from a local mock SSE endpoint, and asserts on CLI output, exit codes, files on disk, and persisted session logs.
   - Unlike the CLI, `hameo-e2e` may depend on runtime crates (for example `hameo-session`, `hameo-storage`, `hameo-eval`) to parse logs and run `DeterministicReplayChecker`. These dependencies are for assertions only, never for driving the system under test.
   - Cargo only gives binary paths (`CARGO_BIN_EXE_<name>`) to tests of the package that owns the binary. So the harness locates `hameo` and `hameo-server` through an explicit environment variable, falling back to the cargo target directory. CI builds `-p hameo-server -p hameo-cli` before it runs the e2e tests.
   - If a scenario cannot run (for example, loopback networking is unavailable), it fails loudly. It never passes by skipping.

7. **The rules are enforced mechanically.** Extend `xtask` (`xtask/src/main.rs`) so that `cargo run -p xtask -- verify` fails when any of these holds:
   - `hameo-cli` has a workspace dependency other than `hameo-protocol`, in any dependency section;
   - a `crates/core/*` or `crates/host/*` package depends on a package under `crates/apps/`;
   - `hameo-e2e` is publishable.

## Alternatives Considered

1. **Keep the CLI in a separate repository (the ADR-0001 position).** Rejected for v0.1.0. Protocol churn during the release milestones would force lockstep changes across repositories, end-to-end failures would be found only after runtime releases, and the release standard could not be verified from a single checkout. The main benefit of a separate repository, a hard protocol boundary, is kept by Decisions 2 and 7.
2. **The CLI embeds the runtime in-process through the Rust API.** Rejected. It is the fastest to build and avoids serialization, but the project's primary client would bypass the protocol. That would leave `hameo-server` and the protocol under-tested, and approval, interrupt, and disconnect semantics would have to be implemented twice.
3. **One multi-purpose binary (for example, a `hameo serve` subcommand).** Rejected. The client binary would have to link the whole runtime, which breaks the dependency boundary of Decision 2 and makes it impossible to check mechanically. A separate `hameo-server` binary can also be reused unchanged by other frontends.
4. **Hybrid: in-process by default, stdio JSON-RPC as an option.** Rejected. Two integration paths double the test matrix, and the in-process path would inevitably become the better-tested one.

## Consequences

- **Positive**: Every release is validated end to end from one checkout: CLI → stdio JSON-RPC → server → runtime → mock or real provider.
- **Positive**: The protocol is designed and tested against a real client before third-party frontends or SDKs depend on it. `schemas/v1/` and the protocol documentation become release artifacts.
- **Positive**: The CLI's dependency boundary serves as a working example of how external frontends should integrate.
- **Negative / Trade-off**: The workspace grows by two members, and CI must build both binaries before the e2e tests. The repository now also carries user-facing CLI code and its UX issues.
- **Negative / Trade-off**: Every CLI interaction pays for serialization and a process spawn. Startup and per-event latency must stay acceptable; this is checked during dogfooding.
- **Negative / Trade-off**: Any feature the CLI needs must first be expressed in the protocol. This slows CLI iteration, which is the intended pressure.

## Risks and Mitigations

- **The protocol gets shaped around a single client.** Conformance tests drive `hameo-server` with raw NDJSON independently of `hameo-cli`, and the protocol documentation is written for third-party clients.
- **The dependency boundary erodes** (for example, "just one type from `hameo-core`"). Decision 7 turns this into a verification failure, and changing the boundary requires a new ADR.
- **Orphaned server processes.** The CLI owns the child lifecycle, and the e2e tests assert that no `hameo-server` process survives the CLI, including after Ctrl-C.
- **Stdout pollution corrupts the stream.** The server writes only protocol frames to stdout, and conformance tests assert that every stdout line parses as a JSON-RPC 2.0 message.

## Follow-up Documentation Updates

When `crates/apps/cli` lands, update the statements that still describe frontends in separate repositories:

- `README.md:44`
- `README.zh.md:44`
- `sdks/README.md:3`
- `schemas/README.md:3` (schemas are consumed by "external CLI/TUI repositories")
- `docs/en/architecture.md:30` and `docs/zh/architecture.md:30` (`hameo-server` described as serving external CLI/TUI clients)
- ADR-0001, Consequences: add a pointer to this ADR
- The local, untracked contributor guidelines (`AGENTS.md`, §6 workspace layout): add `crates/apps/`

## Re-evaluation Triggers

Revisit this decision if any of the following happens:

- A second first-party frontend (for example, a full-screen TUI or an IDE extension) needs a release cadence different from the runtime's.
- Measured protocol overhead becomes visible to users during dogfooding and cannot be fixed within the protocol.
- Multi-language SDKs need the protocol to be versioned independently of runtime releases.
- CLI code comes to dominate the repository's maintenance load.

## References

- [ADR-0001: Core/Host Separation, Three-Tier Governance, and v0.1 Foundations](./0001-core-host-separation-and-foundations.md)
- [v0.1.0 release standard](../release/v0.1.0/release-standard.md): gates P1–P9 (protocol) and C1–C7 (reference CLI)
- [v0.1.0 M0 build and engineering-health fix list](../release/v0.1.0/todo-build-fixes.md)
