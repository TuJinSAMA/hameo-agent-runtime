# ADR-0013: Multimodal `view_image` and Host MCP Adapter (`hameo-mcp`)

- **Status**: Accepted
- **Date**: 2026-12-04

## Context

In [ADR-0008](./0008-multimodal-tool-output-and-evidence-spill.md) and [ADR-0011](./0011-tool-catalog-deferred-discovery-and-activation-projection.md), Hameo's core layers delivered two foundational capabilities that did not yet have flagship host implementations:

1. **Multimodal Tool Outputs Without a Built-In Image Reader**: Provider adapters (`OpenAiResponsesProvider` and `AnthropicMessagesProvider`) already lower `ToolResultPart::ImageBase64` onto wire image content blocks, yet `hameo-host-local` lacked a workspace-confined image inspection tool.
2. **Deferred `ToolCatalog` Without an External MCP Client**: `ToolCatalog`, namespace metadata, `ToolExposure::Deferred`, and built-in `tool_search` were designed to prevent prompt bloat when dozens or hundreds of external tools are attached, yet no host MCP client adapter existed to connect external Stdio or Streamable HTTP tool servers.

## Decisions

### 1. Confined `view_image` Built-In Tool (`hameo-host-local`)

- **Size & Format Bounds**: Add `DEFAULT_MAX_IMAGE_BYTES = 3_750_000` (keeping Base64 expansion safely below 5 MB provider payload ceilings) and `enable_view_image` (default `true`) to `LocalEnvRequest` / `LocalEnvSpec`.
- **Magic-Byte Validation & Header Dimension Parsing**: Identify MIME type exclusively via magic bytes in pure safe Rust — supporting `image/png`, `image/jpeg`, `image/gif`, and `image/webp` — and extract pixel `(width, height)` metadata where present. Unrecognized or active formats (such as SVG, HTML, PDF, or disguised text) are rejected.
- **Multimodal + Evidence Output**: `view_image` (`EffectClass::ReadOnly`, concurrency-safe) emits three `ToolResultPart` entries:
  1. Readable summary text (`Text`, also serving as a descriptive fallback on text-only chat endpoints);
  2. Inline image payload (`ImageBase64`);
  3. Content-addressed `EvidenceRef` (`sha256_digest`, workspace-relative locator, `media_type`, `byte_len`) entering `ContextItemSource::Evidence` audit provenance.

### 2. Independent Host MCP Client Crate (`crates/host/mcp` -> `hameo-mcp`)

- **Clean-Room Protocol & Dual Transports**:
  - Implement JSON-RPC 2.0 MCP client lifecycle (`initialize`, `notifications/initialized`, cursor-paginated `tools/list` with cycle guard and `max_tools_per_server`, `tools/call`, and `notifications/cancelled`) without touching `crates/core/*`.
  - Provide `StdioMcpTransport` (bounded frame reading, `kill_on_drop(true)`, scrubbed child env, optional `OsSandboxSpec` confinement, bounded stderr audit buffer) and `HttpMcpTransport` (Streamable HTTP supporting `Mcp-Session-Id`, `application/json` and `text/event-stream` SSE responses, byte limits, and `DELETE` session teardown) behind an injectable `McpTransport` seam.
- **Fail-Safe Side-Effect Classification (`McpEffectPolicy`)**:
  - Default strictly to `McpEffectPolicy::DefaultNonIdempotent` so every external MCP tool declares `EffectClass::NonIdempotentExternal` and undergoes exclusive serialization, approval gating, and `UnknownOutcome` protection rather than trusting unverified remote annotations.
  - Provide opt-in `TrustReadOnlyHint` / `TrustReadOnlyAndIdempotentHints` and per-tool `tool_effect_overrides` when operators explicitly trust a specific server.
- **Deferred Discovery & Wire Name Safety**:
  - Normalize wire names as `mcp_{server_id}__{sanitized}` capped at 64 characters (appending an 8-hex SHA-256 suffix whenever truncated or sanitized) to satisfy provider `^[a-zA-Z0-9_-]{1,64}$` constraints collision-free.
  - Register tools via `mount_mcp_server_into_catalog` using `ToolExposure::Deferred` under namespace `mcp:{server_id}` by default (with allow/deny filters and optional `always_loaded_tools` overrides), integrating directly with `tool_search` and `DeterministicReplayChecker::verify_requests_with_catalog`.
- **P0 `UnknownOutcome` Escalation**:
  - Transport timeouts or mid-flight stream/pipe disconnects after sending a `NonIdempotentExternal` `tools/call` map strictly to `ToolError::UnknownOutcome`, blocking automatic replay and gating completion until reconciled.

## Consequences

- **Positive**: Local screenshots/diagrams and external MCP ecosystems become first-class participants in Hameo's multimodal, deferred-catalog, guarded pipeline, and replay-verified architecture.
- **Positive**: Untrusted MCP servers cannot self-promote into auto-approved concurrent `ReadOnly` execution unless explicitly opted in by host configuration.
- **Negative / Trade-off**: Adding `hameo-mcp` introduces a dedicated host crate; operators configuring `Stdio` MCP servers outside `OsSandboxSpec` must still explicitly vet server binaries and arguments.
