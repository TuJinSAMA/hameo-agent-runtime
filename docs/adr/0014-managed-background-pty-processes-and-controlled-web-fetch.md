# ADR-0014: Managed Background / PTY Processes (`hameo-host-local`) and Controlled `web_fetch` (`hameo-host-web`)

- **Status**: Accepted
- **Date**: 2026-12-04

## Context

With Tier 1 ([ADR-0012](./0012-tier1-workspace-discovery-and-transactional-patch.md)) and Tier 2 ([ADR-0013](./0013-multimodal-view-image-and-host-mcp-adapter.md)) in place, two operational capabilities remained absent from the host ecosystem:

1. **Long-Lived & Interactive Subprocess Sessions**: `run_command` executes one-shot non-interactive subprocesses (`stdin = null`) up to a short timeout, preventing workflows such as starting a dev server, polling incremental logs, driving an interactive REPL over a PTY, and shutting down cleanly.
2. **Controlled Web Content Retrieval**: Agents referencing online documentation or specifications had no safe, host-level `web_fetch` tool protected against SSRF, DNS rebinding, redirect smuggling, oversized payloads, or network policy bypasses.

## Decisions

### 1. Managed Background & PTY Process Sessions (`hameo-host-local`)

- **Dual Execution Modes (`Pipe` and `Pty`)**:
  - `LocalProcessSessionManager` tracks per-session long-lived child processes using bounded per-stream/terminal ring buffers (`ByteRingBuffer` with monotonic `total_written` and exact `dropped_bytes` reporting) and `tokio::sync::Notify` wakeups without polling loops or holding `std::sync::Mutex` guards across `.await`.
  - **Zero-`unsafe` Process Isolation & Cleanup**:
    - `Pipe` mode places Unix children into their own process group via safe `std::os::unix::process::CommandExt::process_group(0)` and terminates groups gracefully via `nix::sys::signal::killpg` (`SIGTERM` -> grace wait -> `SIGKILL`), preventing orphaned grandchild servers.
    - `Pty` mode uses `portable-pty` with blocking reader/writer channels offloaded to `tokio::task::spawn_blocking` and `mpsc` channels so Tokio runtime threads never stall.
    - `Drop` on `LocalProcessSessionManager` terminates all remaining running children.
- **OS Sandbox PTY Compatibility**:
  - Preserve existing non-PTY `run_command` sandbox profiles byte-for-byte.
  - Add `OsSandboxSpec::wrap_command_for_pty`: macOS Seatbelt permits `/dev/tty` / `/dev/ttys*` I/O and `file-ioctl` solely when `allow_pty == true`; Linux Bubblewrap omits `--new-session` solely when `allow_pty == true` while preserving all namespace, read-only mount, network, and `.git` protections.
- **Session Ownership, Quotas & Deferred Exposure**:
  - Bind every `ManagedProcessId` to `ToolCallContext.session_id`, rejecting cross-session reads, writes, or stops, and enforce `max_managed_processes`, `process_output_buffer_bytes`, and `max_process_lifetime_ms` TTL cleanup.
  - Expose five tools (`start_process`, `read_process_output`, `write_process_input`, `stop_process`, `list_processes`) compatible with `prefer_strict`.
  - Introduce `build_local_tool_catalog(spec)` keeping the 9 core workspace tools `AlwaysLoaded` (namespace `"workspace"`) and registering the 5 managed process tools as `ToolExposure::Deferred` (namespace `"process"`), while preserving `build_local_tool_registry` backward compatibility.

### 2. Controlled `web_fetch` Crate (`crates/host/web` -> `hameo-host-web`)

- **SSRF & DNS Rebinding Defense in Depth**:
  - Allow strictly `http` / `https` URLs without embedded credentials (`user:pass@host`) and validate against optional `allowed_domains` / `blocked_domains` policies in `WebFetchConfigRequest::resolve()`.
  - Reject all non-public IPv4 (loopback, RFC1918, link-local/metadata `169.254/16`, CGNAT, unspecified, multicast, broadcast, documentation) and IPv6 (`::1`, `::`, ULA `fc00::/7`, link-local `fe80::/10`, multicast, documentation, plus unpacked IPv4-mapped `::ffff:0:0/96`) ranges.
  - Resolve DNS upfront and pin validated `SocketAddr`s onto `reqwest::ClientBuilder::resolve_to_addrs` per request to defeat DNS rebinding.
  - Disable automatic HTTP redirects; manually follow up to `max_redirects` while re-validating every hop's scheme, domain, and resolved IPs and stripping `Authorization`/`Cookie` headers across cross-origin redirects.
- **Bounded Streaming & Pure-Rust Extraction**:
  - Stream response bodies incrementally with `max_response_bytes` enforcement and extract readable `markdown`, `text`, or `raw` output from HTML (stripping `<script>`, `<style>`, `<noscript>`, `<svg>`, comments, and decoding HTML entities).
- **Non-Bypassable Network Monotonic Enforcement**:
  - `web_fetch` declares `EffectClass::ReadOnly` (`resource_scope: "network:http:read"`).
  - Both `NetworkMonotonicGuard` (`hameo-host-web`) and `SandboxMonotonicGuard` (`hameo-host-local`) unconditionally deny `network:` tools whenever `effective_network_access(mode, network_access) == NetworkAccess::Denied` (including `SandboxMode::RestrictedNetwork` and `SandboxMode::ReadOnly`).

## Consequences

- **Positive**: Long-running servers/REPLs and external HTTP documentation fetching are supported under strict OS/network/SSRF/session isolation without modifying `crates/core/*`.
- **Positive**: Deferring managed process tools into `ToolCatalog` namespace `"process"` keeps default model prompt prefixes compact until background execution is actually needed.
- **Negative / Trade-off**: `portable-pty` and `nix` expand host-layer compile dependencies inside `hameo-host-local` only (`xtask` prevents these crates from entering `crates/core/*`).
