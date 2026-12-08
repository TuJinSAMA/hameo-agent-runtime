# ADR-0006: Structured JSON Schema Output, Mid-Conversation Dynamic Effort Markers, and Server-Side Thread Continuation

- **Status**: Accepted
- **Date**: 2026-12-02

## Context

[ADR-0005](./0005-extensible-model-call-options-and-reasoning-controls.md) introduced vendor-neutral `ModelCallOptions` for reasoning effort/budgets, sampling parameters, tool selection, operational hints, and guarded raw extensions. Three high-value request/session capabilities deliberately deferred from ADR-0005 remain needed to complete Hameo's model interaction layer:

1. **Structured JSON Schema output (`response_format` / `text.format` / `output_config.format`)**: Callers need deterministic JSON or schema-constrained model responses across OpenAI Chat Completions, OpenAI Responses, and Anthropic Messages endpoints, including optional strict schema normalization, refusal stream capture, and opt-in completion verification.
2. **Mid-conversation dynamic effort changes**: Modifying top-level reasoning effort mid-session breaks provider prompt-cache prefixes for protocols that treat top-level request configuration as part of the cache key. At the same time, models and compatibility dialects vary in whether they accept inline mid-conversation effort control items versus requiring all effort changes to collapse into top-level parameters.
3. **Server-side thread / response continuation (`previous_response_id` / `conversation`)**: Multi-step OpenAI Responses loops resend growing input histories on every step when run purely statelessly, whereas stateful server continuation sends incremental deltas while preserving full-history recovery, multi-session isolation, and deterministic offline JSONL replay.

## Decisions

### 1. Vendor-Neutral Structured Output (`OutputFormat`) & `StructuredOutputVerifier`

1. **Core types in `hameo-llm`**:
   - Add `OutputFormat` (`Text`, `JsonObject`, `JsonSchema(JsonSchemaOutputSpec)`) to `ModelCallOptions`, along with fluent builders on `ModelCallRequest` (`.with_output_format`, `.with_json_object_output`, `.with_json_schema_output`).
   - `JsonSchemaOutputSpec` carries `name`, optional `description`, JSON `schema`, optional `strict`, and opt-in `normalize_for_strict` (default `false`).
   - Provide `normalize_strict_json_schema(&Value) -> Result<Value, LlmError>`: rejects unsupported strict keywords (`$ref`, `$defs`, `definitions`, `allOf`, `oneOf`, `patternProperties`, `dependentSchemas`, `dependencies`, `unevaluatedProperties`, `propertyNames`, `contains`, `prefixItems`, `not`, `if`, `then`, `else`), requires root `type: "object"`, enforces `additionalProperties: false`, makes non-required object properties nullable via `anyOf`, and lists all property keys in `required`.
   - When `normalize_for_strict` is `true`, normalization materializes during `resolve_call()` so `ModelRequestDispatched.call_spec` always logs the exact resolved wire schema (`AGENTS.md` P0 3.5).
   - Add `StreamChunk::RefusalDelta { delta }` and `ModelResponse::refusal` (also persisted optionally on `SessionEventPayload::AssistantOutput`) so schema/policy refusals are never conflated with empty text.
2. **Host protocol compatibility & lowering (`hameo-llm-providers`)**:
   - Add `ChatStructuredOutputMode` (`JsonSchema`, `JsonObjectOnly`, `Unsupported`) on `OpenAiChatCompatSpec` (`OpenAi` and `OpenAiCompatible` default to `JsonSchema`; `DeepSeek` defaults to `JsonObjectOnly`), and `supports_structured_output` on `AnthropicCompatSpec` (default `true`).
   - Wire lowering:
     - OpenAI Chat Completions: `response_format` (`json_schema` nested `{ "type": "json_schema", "json_schema": { ... } }`, `json_object`, or `text`), capturing `delta.refusal`.
     - OpenAI Responses: `text.format` (`{ "type": "json_schema", "name", "description"?, "schema", "strict" }`), deep-merging cleanly with user `extra_body.text` (e.g. `verbosity`), capturing `response.refusal.delta`.
     - Anthropic Messages: `output_config.format` (`{ "type": "json_schema", "schema" }`), combined cleanly into a single `output_config` object alongside `output_config.effort`. Under `UnsupportedOptionPolicy::Strict`, unsupported `OutputFormat::JsonObject` or unsupported `JsonSchema` profiles fail fast in `resolve_call()`.
3. **Optional verification (`hameo-verify`)**:
   - Add opt-in `StructuredOutputVerifier` (`structured_output_v1`, not included in default `VerificationGate::with_default_invariants()` so existing turns remain unaffected). When the turn's last `ModelRequestDispatched` requested `JsonObject` or `JsonSchema`, it fails verification if a refusal occurred or if final assistant text is not valid JSON (or not a JSON object when required), enabling Verification-First self-repair.

### 2. Mid-Conversation Dynamic Effort Markers (`ContentPart::EffortChange` & `StepCallPolicy`)

1. **Core IR, Session Log, and Context Assembly**:
   - Add `ContentPart::EffortChange { previous, effort }` (plus `Message::effort_change` / `Message::as_effort_change`) in `hameo-llm`.
   - Add `SessionEventPayload::ReasoningEffortChanged { turn_id, origin, previous, effort }` (`SchemaVersion(1)` backwards-compatible) in `hameo-session`.
   - `LinearContextAssembler` projects `ReasoningEffortChanged` to `Message::effort_change` only when `target_model` is unset or matches `origin`; cross-model switches isolate and suppress foreign effort markers.
2. **Engine Tracking & Per-Step Policy (`hameo-core`)**:
   - Add `AgentRuntime::record_effort_change` for explicit session-level switches, plus `StepCallPolicy` (`AgentRuntimeBuilder::with_step_policy`) allowing callers/hosts to adjust `ModelCallRequest` per step (for instance raising effort during verification self-repair).
   - Before each step's `ModelRequestDispatched`, `AgentRuntime` checks the prior effort recorded for the same `ModelIdentity` and automatically appends `ReasoningEffortChanged` when effort changes across turns or steps.
3. **Cache-Preserving Host Wire Lowering (`hameo-llm-providers`)**:
   - Add `supports_mid_conversation_effort: Option<bool>` on `AnthropicCompatSpec` and `OpenAiResponsesCompatSpec` (conservative default: `false` unless explicitly enabled via `Some(true)` or matching future model heuristics, preventing HTTP 400s on current Claude 4.x / GPT-5 endpoints).
   - Shared `resolve_effort_markers` planner:
     - When inline updates are supported and the trailing marker matches current target effort: freeze top-level effort at the first marker's `previous` and emit inline markers in message order — Anthropic `{ "role": "system", "content": [], "output_config": { "effort" } }` (with comma-merged `anthropic-beta: mid-conversation-output-config-2026-07-01`), Responses coalesced `{ "type": "configuration_update", "reasoning": { "effort" } }`.
     - Otherwise (non-supporting endpoints, Anthropic thinking disabled, Chat Completions, or diverged/reverted history): strip all inline markers cleanly and send the current target effort at top level.

### 3. Server-Side Thread Continuation (`ContinuationConfig`)

1. **Core Continuation Configuration & Response IDs (`hameo-llm`, `hameo-session`)**:
   - Add `ContinuationMode` (`Stateless` default, `AutoChain`, `ResumeFrom { response_id }`, `Conversation { conversation_id }`) and `ContinuationConfig { mode, fallback_to_full, scope_key }` on `ModelCallOptions`, with `.with_continuation` / `.with_auto_chain` / `.with_resume_from_response` / `.with_conversation_id` builders.
   - Add `StreamChunk::ResponseMetadata { response_id }`, `ModelResponse::provider_response_id`, and optional `provider_response_id` on `SessionEventPayload::AssistantOutput`; all three SSE parsers capture their native response IDs (`resp_...`, `msg_...`, `chatcmpl-...`).
   - `AgentRuntime` automatically binds `scope_key` to `session_id` for `AutoChain` when unset so concurrent sessions never collide.
2. **Transport-Agnostic Store & HTTP SSE Adapter (`hameo-llm-providers`)**:
   - Extract `ResponsesContinuationStore` into `crates/host/llm-providers/src/continuation.rs` (bounded to 256 `(scope_key, model)` entries) so future WebSocket continuation ADRs can reuse it directly.
   - `resolve_call_with_defaults()` ALWAYS rejects non-`Stateless` continuation on `OpenAiResponses` when `responses_compat.store == Some(false)`, and gates unsupported protocols cleanly under `UnsupportedOptionPolicy`.
   - Under `AutoChain`, `OpenAiResponsesProvider` sends `previous_response_id` + trailing delta `input` only when non-input invariant request properties match canonically and `full_input` extends the stored baseline `[previous_input..., normalized_server_output...]`. Otherwise it falls back cleanly to full `input`.
   - If an incremental HTTP SSE request fails before yielding model output (HTTP 400/404 or `previous_response_not_found`) and `fallback_to_full` is `true`, `OpenAiResponsesProvider` invalidates the stale checkpoint and retries once transparently with the full canonical `input`.
   - Because `SessionStore` (`session.v1.jsonl`) continues recording complete messages and resolved specs, `DeterministicReplayChecker` remains 100% self-contained and offline-reproducible regardless of server-side chaining.
   - **Deferred scope**: Persistent WebSocket transport for OpenAI Responses remains deferred to a future ADR.

## Consequences

- **Positive**: Structured schema decoding, cache-friendly mid-session effort shifts, and bandwidth-saving Responses chaining work seamlessly under Hameo's existing `ModelProvider` seam, Verification-First gate, and offline replay guarantees.
- **Positive**: Conservative capability defaults (`supports_mid_conversation_effort` default off, `normalize_for_strict` opt-in, `ContinuationMode::Stateless` default, `StructuredOutputVerifier` opt-in) guarantee zero breaking changes for existing endpoints and callers.
- **Negative / Trade-off**: Adding optional fields to `AssistantOutput` and `ReasoningEffortChanged` to `SessionEventPayload` slightly expands wire schema surface; all new event fields default cleanly when absent so existing `session.v1.jsonl` logs deserialize without migration.
