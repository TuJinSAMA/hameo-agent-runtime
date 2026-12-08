# ADR-0008: Multimodal `ToolOutput` and Secret-Redacted Spill-to-Disk `EvidenceRef`

- **Status**: Accepted
- **Date**: 2026-12-03

## Context

In [ADR-0007](./0007-tool-subsystem-v2-architecture.md), Phase 1 cleaned up early tool contract scaffolding, added `ToolCallContext`, shifted argument validation pre-WAL, and governed tool schemas. However, tool execution outputs in v0.1 still suffered from three structural limitations:

1. **Coupled Model Text and Audit Telemetry**:
   - `ToolExecutionOutput` carried a single `content: String` plus an ignored `metadata: Option<Value>`. Tool handlers could not attach structured audit-only summaries separately from model-visible content, and structured `metadata` never reached the WAL or evidence ledger cleanly.
2. **Text-Only `ToolSettled` and `ContentPart::ToolResult`**:
   - Both `ContentPart::ToolResult` and `SessionEventPayload::ToolSettled` could represent only a flat string, preventing tools from returning multimodal payloads (inline base64 images, image URLs, or addressable `EvidenceRef` pointers) and causing `VisibilityScope::RedactedEvidence` and `ContextItemSource::Evidence` to go unused on tool results.
3. **Destructive Head-Only Output Truncation Without Disk Spilling**:
   - `OutputTruncationPostHook` sliced oversized tool text from byte 0 (`output.content.truncate(end)`) and discarded both the tail (where compiler diagnostics, stack traces, and command exit summaries frequently appear) and the full payload without persisting an addressable artifact.

## Decisions

### 1. Canonical `(content, parts)` Representation and `EvidenceRef::byte_len` (`hameo-llm`, `hameo-session`, `hameo-context`)

1. **Extended `EvidenceRef` and New `ToolResultPart`**:
   - Add `#[serde(default, skip_serializing_if = "Option::is_none")] pub byte_len: Option<u64>` to `hameo_llm::EvidenceRef`, together with a canonical `to_placeholder_text()` formatter including digest, byte length when known, and redaction flag.
   - Introduce `ToolResultPart` (`Text { text }`, `ImageBase64 { media_type, data }`, `ImageUrl { url }`, `Evidence(EvidenceRef)`), plus helpers `split_tool_result_parts`, `resolve_tool_result_parts`, and `render_tool_result_plain_text`.
2. **100% `session.v1.jsonl` Backward Compatibility & Zero Text Duplication**:
   - Extend both `ContentPart::ToolResult` and `SessionEventPayload::ToolSettled` with `#[serde(default)] content: String` and `#[serde(default, skip_serializing_if = "Vec::is_empty")] parts: Vec<ToolResultPart>`.
   - Single plain-text results store text exclusively in `content` (`parts: []`) so legacy v1 JSONL serialization and replay stay byte-compatible and non-duplicative; multimodal or multi-part results store parts in `parts` (`content: ""`). Legacy logs omitting `parts` deserialize identically.
3. **Context Projection & Evidence Provenance**:
   - `LinearContextAssembler` preserves `parts` onto `ContentPart::ToolResult` and emits explicit `ContextSelectionRecord { source: ContextItemSource::Evidence(ev), included: true, .. }` audit provenance entries for every `ToolResultPart::Evidence` reference admitted from a `ToolSettled` event.

### 2. Decoupled `ToolExecutionOutput`, Async `PostExecuteHook`, and Core Persistence (`hameo-tools`, `hameo-core`)

1. **Decoupled Tool Result Model (`crates/core/tools/src/output.rs`)**:
   - Redefine `ToolExecutionOutput` to carry `parts: Vec<ToolResultPart>`, `is_error: bool`, audit-only `audit_summary: Option<String>`, `metadata: Option<Value>`, and `redacted: bool`.
   - Provide UTF-8-safe head+tail preview truncation (`truncate_head_tail_utf8`) and a dependency-free pure-Rust FIPS 180-4 SHA-256 digester (`sha256_digest`) inside `hameo-tools` so digest and preview computation obey `crates/core/*` zero-IO constraints.
2. **Async `PostExecuteHook`**:
   - Upgrade `PostExecuteHook::after_execute` and `ToolPipeline::run_post_hooks` to async (`BoxFuture`) to support asynchronous host artifact spilling without blocking runtime threads.
3. **Engine Visibility Isolation (`hameo-core`)**:
   - Record `final_output.effective_audit_note()` (combining `audit_summary` and concise `EvidenceRef` summaries) solely on `EffectTransitioned.evidence_note` under `VisibilityScope::AuditOnly`.
   - Emit `SessionEventPayload::ToolSettled` under `VisibilityScope::RedactedEvidence` whenever `final_output.has_redacted_evidence()` is `true`, and `VisibilityScope::ModelEligible` otherwise.

### 3. Provider Wire Lowering (`hameo-llm-providers`)

- **`OpenAiResponsesProvider`**: Lower `Role::Tool` plain-text results as string `"output"` and multimodal image-bearing results as JSON arrays of `input_text` / `input_image` blocks.
- **`AnthropicMessagesProvider`**: Lower single-text `ToolResult` as string `"content"` and multi-part or image-bearing results as JSON arrays of `text` / `image` blocks (`source.type = "base64"` or `"url"`).
- **`OpenAiChatCompletionsProvider`**: Preserve broad OpenAI-compatible dialect interoperability by rendering `role: "tool"` `"content"` via `render_tool_result_plain_text`.

### 4. Host Secret-Redacted Spill-to-Disk (`hameo-host-local`)

1. **Explicit Artifact Spill Directory & Atomic Writes**:
   - Add optional `spill_dir: Option<PathBuf>` to `LocalEnvRequest` / `LocalEnvSpec` and introduce `LocalArtifactSpiller`, sanitizing `session_id` and `call_id` into collision-safe path segments, computing SHA-256 digests, writing atomically via temporary file + `fs::rename`, and restricting file permissions to `0o600` on Unix.
2. **Defense-in-Depth Redaction Before Spill (`OutputSpillPostHook`)**:
   - Replace `OutputTruncationPostHook` with `OutputSpillPostHook`, which runs secret scrubbing across `parts`, `audit_summary`, and recursive `metadata` string leaves *before* persisting oversized text parts to disk.
   - Replace oversized text parts with a UTF-8-safe head+tail omission preview `Text` part plus a `ToolResultPart::Evidence(EvidenceRef)` pointer (`redacted` inherited accurately, `byte_len` populated). If spilling fails, degrade gracefully to in-memory head+tail truncation and record the warning in `audit_summary` without failing an already-executed tool effect.

## Consequences

- **Positive**: Model context receives focused head+tail previews, structured images, and `EvidenceRef` pointers while raw audit summaries and metadata stay strictly `AuditOnly`; disk artifacts are pre-redacted and `0o600`-protected; offline deterministic replay and v1 JSONL compatibility remain intact.
- **Positive**: All SHA-256 computation, UTF-8 head+tail windowing, and schema/output normalization run in pure safe Rust with zero new external dependencies.
- **Negative / Trade-off**: `ToolExecutionOutput`, `PostExecuteHook`, `ContentPart::ToolResult`, and `SessionEventPayload::ToolSettled` struct/signature changes require coordinated updates across internal crates at `0.1.0`.
