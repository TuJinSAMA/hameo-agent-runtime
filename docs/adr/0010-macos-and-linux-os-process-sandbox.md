# ADR-0010: macOS & Linux OS-Level Process Sandboxing (`hameo-host-local`)

- **Status**: Accepted
- **Date**: 2026-12-03

## Context

Across Phases 1–3, `hameo-agent-runtime` enforced path containment inside `LocalFileSystem` and `SandboxMonotonicGuard`, scrubbed sensitive credentials from subprocess environments in `LocalProcessRunner`, and bounded timeouts, cancellation, and stream output sizes. However, when `run_command` was permitted to spawn an arbitrary child process inside the workspace, nothing confined that child at the operating-system kernel level: a command such as `sh -c "curl ..."` or `cp /workspace/file /outside/file` could still reach network sockets or paths outside the configured `SandboxMode` boundaries.

## Decisions

### 1. Explicit Enforcement & Monotonic Network Clamping (`hameo-host-local`)

1. **`OsSandboxEnforcement` (`Disabled` | `Enforced`)**:
   - Defaults to `OsSandboxEnforcement::Disabled` in `LocalEnvRequest::for_workspace(...)` so existing embedded tests and nested-sandbox CI environments remain deterministic and explicit opt-in stays backward compatible.
   - When configured as `OsSandboxEnforcement::Enforced` (for any non-`Unrestricted` `SandboxMode`), `LocalEnvRequest::resolve()` validates and resolves the host OS sandbox backend eagerly and **fails closed** (`CapabilityError::PermissionDenied` / `InvalidPath`) if no supported sandbox launcher executable exists. During execution, spawn failures in `SandboxedProcessExecutor` map to `CapabilityError::PermissionDenied` and **never** fall back silently to unconfined execution.
2. **`NetworkAccess` (`Denied` | `Allowed`) with Monotonic Clamping**:
   - Defaults to `NetworkAccess::Denied`.
   - `effective_network_access(mode, requested)` monotonically clamps `NetworkAccess` to `Denied` whenever `SandboxMode` is `ReadOnly` or `RestrictedNetwork`.

### 2. Dual-Platform Host Sandbox Builders Compiled Everywhere

To guarantee full type-checking, linting, and deterministic argv/profile test coverage on all targets, **both** platform builders compile unconditionally under `crates/host/local-env/src/os_sandbox/` with `#![forbid(unsafe_code)]` and zero new external dependencies (`host/local-env` remains self-contained while `crates/core/*` stays unchanged):

1. **macOS Seatbelt (`os_sandbox/macos.rs`)**:
   - Uses `/usr/bin/sandbox-exec` (or an explicitly configured launcher path for controlled testing) with `-p <profile>`, parameterized `-D KEY=VALUE` bindings, and the `--` option terminator before the target command and arguments.
   - Never interpolates raw filesystem paths into the SBPL policy source string, preventing policy injection from special characters or quotes in paths.
   - Confines default permissions via `(deny default)`, allows read access and self-process/essential Mach logging services, allows `/dev/null` and `/dev/zero`, permits writes strictly inside `(subpath (param "WRITABLE_ROOT_i"))` roots when `mode != ReadOnly`, and places `(deny file-write* (subpath (param "PROTECTED_SUBPATH_j")))` rules **after** allows (protecting `.git/hooks` and `.git/config`, taking advantage of Seatbelt's last-matching-rule precedence). Network rules are emitted if and only if `effective_network_access == NetworkAccess::Allowed`.
2. **Linux Bubblewrap (`os_sandbox/linux.rs`)**:
   - Detects `bwrap` at `/usr/bin/bwrap`, `/bin/bwrap`, or on `PATH` (or uses an explicitly configured launcher path).
   - Launches commands inside isolated namespaces (`--unshare-user`, `--unshare-pid`, `--unshare-ipc`, `--unshare-uts`, `--die-with-parent`, `--new-session`), adding `--unshare-net` whenever `effective_network_access == NetworkAccess::Denied`.
   - Mounts `/` read-only (`--ro-bind / /`), sets up `--dev /dev` and `--proc /proc`, re-binds canonical writable roots via `--bind` when `mode != ReadOnly`, protects `.git/hooks` and `.git/config` read-only via `--ro-bind-try`, sets `--chdir`, and terminates options with `--`.

### 3. Shared Execution Pipeline (`SandboxedProcessExecutor`)

- Extract common spec validation, confined `cwd` canonicalization, credential environment scrubbing, async pipe capture, timeout killing, and cancellation cleanup into `process.rs` (`pub(crate)` helpers).
- Implement `SandboxedProcessExecutor` against `AsyncProcessExecutor` reusing those helpers, and wire `build_local_tool_registry(spec)` to select `SandboxedProcessExecutor` automatically whenever `LocalEnvSpec::resolved_os_sandbox` is `Some`.

## Consequences

- **Positive**: `run_command` gains genuine kernel-level filesystem write confinement, `.git/hooks`/`.git/config` tampering protection, and network namespace/seatbelt isolation on macOS and Linux with zero `unsafe_code` and zero core-layer coupling.
- **Positive**: Deterministic profile/argv unit suites + executable shim-launcher integration tests validate both platforms reliably even inside nested CI sandboxes where recursive `sandbox_apply` is disallowed by the host kernel.
- **Negative / Trade-off**: Windows OS sandboxing is deferred to a future phase; running directly inside an already-sandboxed macOS parent process prevents `sandbox-exec` recursion, which is cleanly handled by explicit `OsSandboxEnforcement::Disabled` default and probe-guarded host tests.
