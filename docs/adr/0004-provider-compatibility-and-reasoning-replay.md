# ADR-0004: Data-Driven Provider Compatibility Profiles and Provenance-Aware Reasoning Replay

- **Status**: Accepted
- **Date**: 2026-12-01

## Context

Multi-turn tool-calling agents rely on vendor-specific wire behavior around assistant reasoning traces and role/parameter dialects. Initial v0.1 adapters normalized incoming reasoning deltas into `ModelResponse.reasoning: Option<String>` and unconditionally re-emitted `ContentPart::Reasoning` as `reasoning_content` inside `OpenAiChatCompletionsProvider`. While sufficient for basic smoke tests, this ad-hoc approach exposes several architectural defects:

1. **Core/Host Responsibility Leakage**: `LinearContextAssembler` unconditionally re-injected `AssistantOutput.reasoning` while `OpenAiChatCompletionsProvider` unconditionally emitted `reasoning_content`, forcing a specific endpoint's wire requirement onto every OpenAI Chat Completions endpoint.
2. **Missing Explicit Boundary Resolution (P1 4.4)**: `ProviderEndpointRequest` / `ProviderEndpointSpec` lacked a resolved protocol compatibility specification, while flattening single-protocol options (`include_stream_usage`, `anthropic_version`) at the top level.
3. **Incomplete Wire Semantics**:
   - Reasoning-required OpenAI-compatible endpoints reject multi-turn requests if an assistant message without reasoning text omits the reasoning field rather than sending an empty string (`""`).
   - Verification repair turns inject `Role::Developer`, which non-OpenAI chat endpoints commonly reject with HTTP 400 unless lowered to `"system"`.
   - Hardcoding `"reasoning_content"` ignores endpoints that stream `"reasoning"` or `"reasoning_text"`, and drops model-native opaque continuation artifacts (`reasoning_opaque`, `reasoning_details`, or signed thinking blocks).
4. **Missing Model Provenance & Cross-Model Isolation (P0 3.5)**: `AssistantOutput` did not record the originating model identity (`provider_id`, `protocol_family`, `model`), allowing heterogeneous reasoning traces to be replayed across model switches without provenance tracking or offline replay assertions.
5. **Multi-Model Gateways**: A single OpenAI-compatible gateway endpoint can serve multiple models per session via `ModelCallRequest.model`, so wire compatibility must be resolvable per target model as well as per endpoint.

### Alternatives Considered

- **Scattered Conditional Branches**: Adding `if model.contains(...)` checks inside wire serialization violates P1 explicit resolution and scatters fragile assumptions across adapters.
- **Monolithic Embedded Model Catalog**: Maintaining a comprehensive catalog of every hosted model ID inside the runtime creates constant maintenance churn and couples the runtime to external provider release schedules.
- **3-Tier Data-Driven Compatibility Profiles + Vendor-Neutral Provenance (Chosen)**: Keep `crates/core/*` 100% vendor-neutral with structured origin identity and opaque continuation metadata, and resolve host wire behavior deterministically in three tiers (`Explicit Override > Profile / Auto Host+Model Inference > Protocol Default`).

## Decisions

1. **Vendor-Neutral Provenance & Reasoning Metadata in `crates/core/*`**
   - Add `ModelIdentity`, `OpaqueReasoning`, `ReasoningMeta`, `CrossModelReasoningPolicy`, and `StreamChunk::ReasoningMetadata` to `hameo-llm`, and attach `protocol_family` + `.identity()` to `ModelCallSpec`.
   - Extend `ContentPart::Reasoning { text, meta }` and `ModelResponse.reasoning_meta` using `Option` and verbatim `payload_json: String` so `Eq` and exact byte-level round-trip fidelity remain intact.
   - Extend `SessionEventPayload::AssistantOutput` (`reasoning_meta`, `origin`) and `SessionEventPayload::ModelRequestDispatched` (`cross_model_reasoning`, `reasoning_message_count`) additively using `#[serde(default, skip_serializing_if = "Option::is_none")]`, preserving `SchemaVersion(1)` backwards compatibility for existing `session.v1.jsonl` logs.

2. **Target-Aware Context Assembly & Deterministic Replay Verification**
   - Add `ContextAssemblyOptions { target_model, cross_model_reasoning }` and `ContextAssembler::assemble_with_options(...)` in `hameo-context`, while keeping `assemble(...)` as a compatibility wrapper.
   - Materialize `RuntimeConfigSpec.cross_model_reasoning` explicitly via `RuntimeConfigRequest::resolve()`, defaulting to `CrossModelReasoningPolicy::Drop` (with `CrossModelReasoningPolicy::ReadableTextOnly` as an explicit alternative).
   - `LinearContextAssembler` preserves full `text` and `reasoning_meta` (including opaque-only continuation items) for same-model turns, drops or strips reasoning on cross-model switches per policy, and strips `opaque` proofs on legacy untagged events (`origin: None`).
   - `DeterministicReplayChecker` reconstructs every `ModelRequestDispatched` checkpoint via `assemble_with_options` and verifies both `message_count` and `reasoning_message_count`.

3. **3-Tier Compatibility Specification in `hameo-llm-providers`**
   - Introduce `ProviderProfile` (`Auto`, `OpenAi`, `DeepSeek`, `OpenAiCompatible`), `OpenAiChatCompatRequest`/`Spec`, `AnthropicCompatRequest`/`Spec`, and `OpenAiResponsesCompatRequest`/`Spec`.
   - Consolidate `include_stream_usage` into `chat_compat` and `anthropic_version` into `anthropic_compat` on `ProviderEndpointRequest` / `ProviderEndpointSpec`.
   - `ProviderEndpointRequest::resolve()` validates explicit overrides (such as non-blank custom `reasoning_field` and `anthropic_version`) and materializes `default_chat_compat`, while `ProviderEndpointSpec::resolve_chat_compat(model)` supports per-model resolution on multi-model endpoints using strict precedence: explicit override > profile/auto inference > protocol baseline.
   - `OpenAiChatCompletionsProvider` probes configured inbound reasoning fields, locks onto the first observed field per stream to avoid double-counting, captures `reasoning_opaque` and coalesced `reasoning_details`, lowers `Role::Developer` and `max_tokens`/`max_completion_tokens` per compat spec, and emits empty-string `reasoning_content: ""` (or configured field) when `ReasoningReplayPolicy::RequireField` is active.
   - `AnthropicMessagesProvider` captures `thinking` + `signature_delta` and `redacted_thinking` blocks and replays only blocks carrying valid signatures or redacted payloads; unsigned `ContentPart::Reasoning` is always omitted. `OpenAiResponsesProvider` continues dropping plain reasoning summaries safely with a dedicated compat seam for future encrypted reasoning items.
   - Request-side thinking/effort toggle parameters (`reasoning_effort`, thinking budgets) remain deferred to a separate ADR so payload-level reasoning parameter validation can be designed independently.

## Consequences

- `crates/core/*` stays strictly vendor-neutral, deterministic, and offline-testable; `xtask verify` continues enforcing Core/Host isolation.
- Cross-model safety and target wire requirements compose orthogonally: when switching from any model to a reasoning-required endpoint under `CrossModelReasoningPolicy::Drop`, Core strips heterogeneous reasoning while Host emits the required empty reasoning field on wire.
- Existing `session.v1.jsonl` event logs remain readable without schema migration.
- Adding future provider quirks or request-side thinking toggles requires only extending compatibility specs and wire adapters without changing core state machines.
