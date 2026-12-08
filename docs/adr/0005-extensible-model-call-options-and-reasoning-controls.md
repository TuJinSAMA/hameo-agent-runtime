# ADR-0005: Extensible Model Call Options, Request-Side Reasoning Controls, and Boundary Inheritance

- **Status**: Accepted
- **Date**: 2026-12-01

## Context

[ADR-0004](./0004-provider-compatibility-and-reasoning-replay.md) established three-tier protocol compatibility profiles and provenance-aware replay for assistant reasoning outputs. However, the request side of `ModelCallRequest` and `ModelCallSpec` remained limited to `max_output_tokens` and a single top-level `temperature` field.

Across OpenAI Chat Completions, OpenAI Responses, and Anthropic Messages endpoints (as well as compatible self-hosted or aggregator gateways), callers routinely need request-side control over:

1. **Reasoning / thinking activation and effort/budget tuning**: e.g., boolean thinking toggles (`thinking.type = "enabled" | "disabled"`, `enable_thinking`), `reasoning_effort`, nested `reasoning` objects, or custom budget fields.
2. **Sampling and decoding knobs**: `temperature`, `top_p`, `top_k`, `seed`, `stop_sequences`, `presence_penalty`, `frequency_penalty`.
3. **Tool selection and concurrency controls**: `tool_choice` (`auto`, `none`, `required`, or named tool) and `parallel_tool_calls`.
4. **Operational hints and caching**: `prompt_cache_key`, `cache_retention` (including protocol cache-control markers), `service_tier`, and call `metadata`.
5. **Endpoint defaults and guarded raw extensions**: default options and secret headers configured once at `ProviderEndpointRequest`, plus bounded per-call `extra_body` / `extra_headers` escapes without compromising security or deterministic replay.

At the same time, Hameo's architecture enforces strict invariants (`AGENTS.md` P0 3.5 & P1 4.1–4.4):

- `crates/core/*` must stay vendor-neutral and environment-agnostic: no wire-specific JSON keys, no provider SDK names, and no secret HTTP credentials inside core event payloads.
- All effective request parameters sent to a model call must be explicitly resolved in `ModelProvider::resolve_call()` into an auditable `ModelCallSpec` before execution and logged in `ModelRequestDispatched` for deterministic replay.
- Secret endpoint headers (`api_key`, `default_headers`) must remain in host-side `ProviderEndpointSpec` with redacted `Debug` formatting and must never leak into `session.v1.jsonl`.

## Decisions

### 1. Vendor-Neutral `ModelCallOptions` Surface in `hameo-llm`

1. Introduce structured, vendor-neutral option types in `hameo-llm`:
   - `SamplingOptions`: `temperature`, `top_p`, `top_k`, `seed`, `stop_sequences`, `presence_penalty`, `frequency_penalty`.
   - `ReasoningConfig`: `enabled: Option<bool>`, `effort: Option<ReasoningEffort>` (`None`, `Minimal`, `Low`, `Medium`, `High`, `XHigh`, `Max`, `Custom(String)`), `budget_tokens: Option<u32>`, and `summary: Option<ReasoningSummaryMode>` (`Auto`, `Concise`, `Detailed`, `Off`, `Custom(String)`).
   - `ToolCallOptions`: `choice: Option<ToolChoice>` (`Auto`, `None`, `Required`, `Named { name }`) and `parallel_tool_calls: Option<bool>`.
   - `RequestHints`: `prompt_cache_key`, `cache_retention: Option<CacheRetention>` (`None`, `Short`, `Long`, `Custom(String)`), `service_tier: Option<ServiceTier>` (`Auto`, `Default`, `Flex`, `Priority`, `Custom(String)`), and `metadata: BTreeMap<String, String>`.
   - `ProviderExtensions`: `extra_body: BTreeMap<String, Value>` and `extra_headers: BTreeMap<String, String>`.
   - `ModelCallOptions`: container bundling `sampling`, `reasoning`, `tools`, `hints`, and `extensions`, with `.is_empty()`, `.merge()`, and `.validate_portable()`.
2. Consolidate top-level `temperature` from `ModelCallRequest` and `ModelCallSpec` into `options.sampling.temperature`.
   - `ModelCallRequest` derives `Default` and provides fluent builders (`::new`, `::for_provider`, `.with_*`), including `.with_temperature(...)` and `.with_options(...)`.
   - `ModelCallSpec` provides a `.temperature()` convenience accessor while keeping no `Default` implementation (always materialized via `resolve_call`).
   - Existing `session.v1.jsonl` event logs remain backwards-compatible during deserialization when historical `ModelRequestDispatched.call_spec` entries contain a top-level `"temperature"` field.

### 2. Two-Stage Resolution, Protected Boundaries, and `UnsupportedOptionPolicy`

1. `ProviderEndpointRequest` gains:
   - `default_options: ModelCallOptions`: inherited by every call resolved through that provider instance and deep-merged with per-call `request.options` (per-call values override endpoint defaults; `metadata`, `extra_headers`, and `extra_body` merge recursively on object keys).
   - `default_headers: BTreeMap<String, String>`: host-only headers validated at `ProviderEndpointRequest::resolve()` and redacted in `ProviderEndpointSpec`'s manual `fmt::Debug` implementation (never placed into `ModelCallSpec` or `session.v1.jsonl`).
   - `unsupported_option_policy: UnsupportedOptionPolicy`: `Ignore` (default) or `Strict`.
2. Invariant rejections ALWAYS fail fast in `resolve_call()` (and `ProviderEndpointRequest::resolve()` for defaults), regardless of `UnsupportedOptionPolicy`:
   - Protected wire body keys (`PROTECTED_WIRE_BODY_FIELDS`: `model`, `messages`, `input`, `system`, `tools`, `stream`, `stream_options`) in `extra_body`.
   - Forbidden credential or protocol-managed headers (`FORBIDDEN_CALL_EXTENSION_HEADERS`: `authorization`, `x-api-key`, `api-key`, `proxy-authorization`, `cookie`, `set-cookie`, `content-type`, `accept`, `host`, `content-length`, `transfer-encoding`) in per-call `extra_headers` (and `default_headers`), plus host-level protocol headers reserved per adapter (e.g., `anthropic-version` for Anthropic Messages).
   - Numeric/structural validity bounds (finite non-negative/bounded sampling values, `top_k >= 1`, non-empty `stop_sequences` entries, non-blank custom enum strings or named tool names, and Anthropic `temperature` within `[0.0, 1.0]`).
   - Anthropic explicit `ReasoningConfig::budget_tokens` violations (`< 1024` or `>= max_output_tokens`).
3. Protocol-unsupported portable option conflicts follow `UnsupportedOptionPolicy`:
   - Under `Ignore` (default), unsupported portable options for the resolved target protocol/profile (such as `top_k` on standard OpenAI Chat endpoints without `supports_top_k`, or `temperature`/`top_p` when Anthropic thinking is enabled) are omitted from the wire payload rather than failing the call.
   - Under `Strict`, unsupported portable options and Anthropic thinking + `temperature`/`top_p` conflicts return `LlmError::InvalidRequest` from `resolve_call()`.

### 3. Protocol Lowering and Compatibility Extensions in `hameo-llm-providers`

1. **OpenAI Chat Compat (`OpenAiChatCompatSpec`)**:
   - Adds `thinking_format: ThinkingRequestFormat` (supporting standard `reasoning_effort`, thinking-object toggles, flat boolean thinking flags, nested `reasoning` objects, or disabled) and `thinking_budget_field: Option<String>` (validated non-blank and outside protected fields).
   - Adds capability flags `supports_top_k`, `supports_service_tier`, `supports_prompt_cache_key`, and `supports_metadata` auto-populated per preset profile with explicit `ValidatedChatCompatOverrides` overrides.
2. **Anthropic Messages Compat (`AnthropicCompatSpec`)**:
   - Adds `thinking_mode: AnthropicThinkingMode` (`Auto`, `Budget`, `Adaptive`) and `enable_prompt_cache_markers: bool`.
   - Effort-derived thinking budgets (when `budget_tokens` is unset in `Budget` mode) use a deterministic mapping (`Minimal => 1024`, `Low => 2048`, `Medium => 8192`, `High | XHigh | Max | Custom(_) => 16384`, `None => 8192`) clamped to `max_output_tokens - 1024`, failing fast if `max_output_tokens <= 1024`.
   - When Anthropic extended thinking is active, `temperature` and `top_p` are omitted under `Ignore` or rejected under `Strict`.
   - When `enable_prompt_cache_markers` is enabled and `cache_retention` is set (`Short`/`Long`), emits ephemeral `cache_control` markers cleanly without mutating domain session events.
3. **OpenAI Responses Compat (`OpenAiResponsesCompatSpec`)**:
   - Adds `include_encrypted_reasoning: bool` and `store: Option<bool>`, mapping `ReasoningConfig` to the structured `reasoning` parameter (`effort`, `summary`) alongside `prompt_cache_key`, `service_tier`, `metadata`, `tool_choice`, and `parallel_tool_calls`.
4. **Shared Protocol Invariants**:
   - Never emit `tool_choice` or `parallel_tool_calls` when `ModelRequest.tools` is empty across all three protocols.
   - On Anthropic Messages, never emit `disable_parallel_tool_use` when `tool_choice` is `none`.
   - Validate `ToolChoice::Named { name }` against `ModelRequest.tools` before dispatching wire requests.
   - Apply recursive `deep_merge_json_object` of `extra_body` last after built-in wire fields are serialized, and merge HTTP headers (`default_headers` then `extra_headers`) without permitting overrides of protocol-managed auth/content headers.

### 4. Deferred Out of Scope

- Structured JSON Schema output formatting (`response_format`, `text.format`, `output_config.format`) and server-side thread / mid-conversation dynamic effort state transitions remain out of scope for ADR-0005 and will be addressed in dedicated future ADRs if needed.

## Consequences

- **Positive**: Callers and host applications obtain a single type-safe, builder-friendly, auditable request parameter API supporting multi-protocol reasoning controls, sampling, tool selection, caching/tier hints, endpoint defaults, and safe extension hooks without introducing vendor leakage into `crates/core/*`.
- **Positive**: Deterministic JSONL replay remains complete for resolved call options while secret headers stay isolated and redacted inside `ProviderEndpointSpec`.
- **Negative / Trade-off**: Moving `temperature` into `ModelCallOptions.sampling.temperature` changes struct literal construction sites for `ModelCallRequest` and `ModelCallSpec`; mitigated by `ModelCallRequest` fluent builders (`::new`, `.with_temperature`), `ModelCallSpec::temperature()`, and non-breaking JSONL deserialization.
