use std::collections::BTreeMap;
use std::fmt;

use hameo_llm::ContinuationMode;
use hameo_llm::FORBIDDEN_CALL_EXTENSION_HEADERS;
use hameo_llm::LlmError;
use hameo_llm::Message;
use hameo_llm::ModelCallOptions;
use hameo_llm::ModelCallRequest;
use hameo_llm::ModelCallSpec;
use hameo_llm::ModelProtocolFamily;
use hameo_llm::OutputFormat;
use hameo_llm::ReasoningConfig;
use hameo_llm::ReasoningEffort;
use hameo_llm::ServiceTier;
use hameo_llm::ToolChoice;
use hameo_llm::ToolSchema;
use hameo_llm::normalize_strict_json_schema;
use thiserror::Error;

use crate::compat::AnthropicCompatRequest;
use crate::compat::AnthropicCompatSpec;
use crate::compat::ChatStructuredOutputMode;
use crate::compat::OpenAiChatCompatRequest;
use crate::compat::OpenAiChatCompatSpec;
use crate::compat::OpenAiResponsesCompatRequest;
use crate::compat::OpenAiResponsesCompatSpec;
use crate::compat::ProviderProfile;
use crate::compat::ResolvedAnthropicThinkingMode;
use crate::compat::ThinkingRequestFormat;
use crate::compat::UnsupportedOptionPolicy;
use crate::compat::ValidatedChatCompatOverrides;
use crate::compat::resolve_anthropic_compat;
use crate::compat::resolve_openai_chat_compat;
use crate::compat::resolve_responses_compat;

/// Redacted wrapper preventing secret credentials from appearing in `Debug` output.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretToken(String);

impl SecretToken {
    /// Wraps a raw secret token after validating non-emptiness.
    ///
    /// # Errors
    /// Returns [`ProviderConfigError::BlankField`] if `raw` is blank.
    pub fn new(raw: impl Into<String>) -> Result<Self, ProviderConfigError> {
        let value = raw.into();
        if value.trim().is_empty() {
            return Err(ProviderConfigError::BlankField("api_key"));
        }
        Ok(Self(value))
    }

    /// Exposes the raw token strictly for authenticated transport construction.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretToken([REDACTED])")
    }
}

/// Configuration validation errors for host model providers.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ProviderConfigError {
    #[error("required provider field `{0}` must not be blank")]
    BlankField(&'static str),

    #[error("invalid provider base URL `{0}`")]
    InvalidUrl(String),

    #[error("default_max_output_tokens must be greater than zero")]
    ZeroMaxOutputTokens,

    #[error("{0} must be greater than zero")]
    ZeroTimeout(&'static str),

    #[error(
        "unknown provider profile `{0}` (expected auto, openai, deepseek, or openai_compatible)"
    )]
    InvalidProfile(String),

    #[error("invalid endpoint default call options or headers: {0}")]
    InvalidCallOptions(String),

    #[error("wire field `{0}` in {1} is reserved by protocol adapters")]
    ReservedWireField(String, &'static str),
}

/// Default HTTP connect timeout in milliseconds.
pub const DEFAULT_CONNECT_TIMEOUT_MS: u64 = 10_000;
/// Default HTTP response-header and SSE inter-chunk idle timeout in milliseconds.
pub const DEFAULT_STREAM_IDLE_TIMEOUT_MS: u64 = 60_000;
/// Default Anthropic API version header value.
pub const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
const HOST_RESERVED_PROTOCOL_HEADERS: &[&str] = &["anthropic-version"];

/// Unvalidated host provider configuration proposal.
#[derive(Clone, Debug)]
pub struct ProviderEndpointRequest {
    pub base_url: String,
    pub default_model: String,
    pub api_key: String,
    pub default_max_output_tokens: Option<u32>,
    pub connect_timeout_ms: Option<u64>,
    pub stream_idle_timeout_ms: Option<u64>,
    pub profile: ProviderProfile,
    pub chat_compat: OpenAiChatCompatRequest,
    pub anthropic_compat: AnthropicCompatRequest,
    pub responses_compat: OpenAiResponsesCompatRequest,
    pub default_options: ModelCallOptions,
    pub default_headers: BTreeMap<String, String>,
    pub unsupported_option_policy: UnsupportedOptionPolicy,
}

/// Explicitly resolved provider endpoint configuration.
#[derive(Clone)]
pub struct ProviderEndpointSpec {
    pub base_url: String,
    pub default_model: String,
    pub api_key: SecretToken,
    pub default_max_output_tokens: u32,
    pub connect_timeout_ms: u64,
    pub stream_idle_timeout_ms: u64,
    pub profile: ProviderProfile,
    pub default_chat_compat: OpenAiChatCompatSpec,
    pub anthropic_compat: AnthropicCompatSpec,
    pub responses_compat: OpenAiResponsesCompatSpec,
    pub default_options: ModelCallOptions,
    pub default_headers: BTreeMap<String, String>,
    pub unsupported_option_policy: UnsupportedOptionPolicy,
    pub(crate) chat_compat_overrides: ValidatedChatCompatOverrides,
}

struct RedactedHeaders<'a>(&'a BTreeMap<String, String>);

impl fmt::Debug for RedactedHeaders<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut map = f.debug_map();
        for key in self.0.keys() {
            map.entry(key, &"[REDACTED]");
        }
        map.finish()
    }
}

impl fmt::Debug for ProviderEndpointSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderEndpointSpec")
            .field("base_url", &self.base_url)
            .field("default_model", &self.default_model)
            .field("api_key", &self.api_key)
            .field("default_max_output_tokens", &self.default_max_output_tokens)
            .field("connect_timeout_ms", &self.connect_timeout_ms)
            .field("stream_idle_timeout_ms", &self.stream_idle_timeout_ms)
            .field("profile", &self.profile)
            .field("default_chat_compat", &self.default_chat_compat)
            .field("anthropic_compat", &self.anthropic_compat)
            .field("responses_compat", &self.responses_compat)
            .field("default_options", &self.default_options)
            .field("default_headers", &RedactedHeaders(&self.default_headers))
            .field("unsupported_option_policy", &self.unsupported_option_policy)
            .field("chat_compat_overrides", &self.chat_compat_overrides)
            .finish()
    }
}

impl ProviderEndpointSpec {
    /// Materializes the OpenAI Chat Completions compatibility spec for a specific target `model`.
    ///
    /// When `model` is blank or matches `default_model`, returns [`Self::default_chat_compat`];
    /// otherwise resolves per-model compatibility for multi-model gateway endpoints while
    /// preserving validated endpoint-level overrides.
    #[must_use]
    pub fn resolve_chat_compat(&self, model: &str) -> OpenAiChatCompatSpec {
        let target = model.trim();
        if target.is_empty() || target == self.default_model {
            return self.default_chat_compat.clone();
        }
        resolve_openai_chat_compat(
            &self.base_url,
            target,
            self.profile,
            &self.chat_compat_overrides,
        )
    }
}

impl ProviderEndpointRequest {
    /// Creates a request with required endpoint fields and all optional defaults unset.
    #[must_use]
    pub fn new(
        base_url: impl Into<String>,
        default_model: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            default_model: default_model.into(),
            api_key: api_key.into(),
            default_max_output_tokens: None,
            connect_timeout_ms: None,
            stream_idle_timeout_ms: None,
            profile: ProviderProfile::Auto,
            chat_compat: OpenAiChatCompatRequest::default(),
            anthropic_compat: AnthropicCompatRequest::default(),
            responses_compat: OpenAiResponsesCompatRequest::default(),
            default_options: ModelCallOptions::default(),
            default_headers: BTreeMap::new(),
            unsupported_option_policy: UnsupportedOptionPolicy::Ignore,
        }
    }

    /// Validates and materializes explicit defaults and compatibility profiles for a host provider.
    ///
    /// # Errors
    /// Returns [`ProviderConfigError`] on blank fields, unsupported URL schemes,
    /// zero token limits, zero timeouts, or invalid default call options/headers.
    pub fn resolve(self) -> Result<ProviderEndpointSpec, ProviderConfigError> {
        let base_url = self.base_url.trim().trim_end_matches('/').to_owned();
        if base_url.is_empty() {
            return Err(ProviderConfigError::BlankField("base_url"));
        }
        if !base_url.starts_with("https://") && !base_url.starts_with("http://") {
            return Err(ProviderConfigError::InvalidUrl(base_url));
        }

        let default_model = self.default_model.trim().to_owned();
        if default_model.is_empty() {
            return Err(ProviderConfigError::BlankField("default_model"));
        }

        let api_key = SecretToken::new(self.api_key)?;
        let default_max_output_tokens = self.default_max_output_tokens.unwrap_or(4096);
        if default_max_output_tokens == 0 {
            return Err(ProviderConfigError::ZeroMaxOutputTokens);
        }

        let connect_timeout_ms = self
            .connect_timeout_ms
            .unwrap_or(DEFAULT_CONNECT_TIMEOUT_MS);
        if connect_timeout_ms == 0 {
            return Err(ProviderConfigError::ZeroTimeout("connect_timeout_ms"));
        }

        let stream_idle_timeout_ms = self
            .stream_idle_timeout_ms
            .unwrap_or(DEFAULT_STREAM_IDLE_TIMEOUT_MS);
        if stream_idle_timeout_ms == 0 {
            return Err(ProviderConfigError::ZeroTimeout("stream_idle_timeout_ms"));
        }

        self.default_options
            .validate_portable()
            .map_err(|err| ProviderConfigError::InvalidCallOptions(err.to_string()))?;
        let default_headers = validate_default_headers(self.default_headers)?;

        let chat_compat_overrides = ValidatedChatCompatOverrides::validate(self.chat_compat)?;
        let default_chat_compat = resolve_openai_chat_compat(
            &base_url,
            &default_model,
            self.profile,
            &chat_compat_overrides,
        );
        let anthropic_compat = resolve_anthropic_compat(self.anthropic_compat)?;
        let responses_compat = resolve_responses_compat(self.responses_compat);

        Ok(ProviderEndpointSpec {
            base_url,
            default_model,
            api_key,
            default_max_output_tokens,
            connect_timeout_ms,
            stream_idle_timeout_ms,
            profile: self.profile,
            default_chat_compat,
            anthropic_compat,
            responses_compat,
            default_options: self.default_options,
            default_headers,
            unsupported_option_policy: self.unsupported_option_policy,
            chat_compat_overrides,
        })
    }
}

fn validate_default_headers(
    headers: BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, ProviderConfigError> {
    let mut normalized: BTreeMap<String, String> = BTreeMap::new();
    for (name, value) in headers {
        let trimmed = name.trim();
        if trimmed.is_empty()
            || trimmed != name
            || name.contains(':')
            || name.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(ProviderConfigError::InvalidCallOptions(format!(
                "invalid default HTTP header name '{name}'"
            )));
        }
        if value.chars().any(|c| c == '\r' || c == '\n' || c == '\0') {
            return Err(ProviderConfigError::InvalidCallOptions(format!(
                "default HTTP header '{name}' contains disallowed control characters"
            )));
        }
        let lower = trimmed.to_ascii_lowercase();
        if FORBIDDEN_CALL_EXTENSION_HEADERS.contains(&lower.as_str())
            || HOST_RESERVED_PROTOCOL_HEADERS.contains(&lower.as_str())
        {
            return Err(ProviderConfigError::InvalidCallOptions(format!(
                "default HTTP header '{name}' is reserved for authentication or protocol framing"
            )));
        }
        normalized.retain(|existing_k, _| existing_k.to_ascii_lowercase() != lower);
        normalized.insert(name, value);
    }
    Ok(normalized)
}

pub(crate) fn resolve_call_with_defaults(
    provider_id: &str,
    protocol_family: ModelProtocolFamily,
    spec: &ProviderEndpointSpec,
    request: ModelCallRequest,
) -> Result<ModelCallSpec, LlmError> {
    if !request.provider_id.trim().is_empty() && request.provider_id != provider_id {
        return Err(LlmError::InvalidRequest(format!(
            "provider mismatch: expected `{provider_id}`, got `{}`",
            request.provider_id
        )));
    }
    let model = if request.model.trim().is_empty() {
        spec.default_model.clone()
    } else {
        request.model
    };
    let max_output_tokens = request
        .max_output_tokens
        .unwrap_or(spec.default_max_output_tokens);
    if max_output_tokens == 0 {
        return Err(LlmError::InvalidRequest(
            "max_output_tokens must be greater than zero".to_owned(),
        ));
    }

    request.options.validate_portable()?;
    let mut options = spec.default_options.merge(&request.options);
    options.validate_portable()?;
    if let Some(OutputFormat::JsonSchema(ref mut schema_spec)) = options.output_format
        && schema_spec.normalize_for_strict
    {
        schema_spec.schema = normalize_strict_json_schema(&schema_spec.schema)?;
    }
    validate_protocol_options(&protocol_family, spec, &model, max_output_tokens, &options)?;

    Ok(ModelCallSpec {
        provider_id: provider_id.to_owned(),
        protocol_family: Some(protocol_family),
        model,
        max_output_tokens,
        options,
    })
}

pub(crate) fn is_reasoning_active(reasoning: Option<&ReasoningConfig>) -> bool {
    let Some(cfg) = reasoning else {
        return false;
    };
    cfg.enabled == Some(true)
        || cfg.budget_tokens.is_some()
        || matches!(
            cfg.effort.as_ref(),
            Some(effort) if *effort != ReasoningEffort::None
        )
}

pub(crate) fn is_reasoning_disabled(reasoning: Option<&ReasoningConfig>) -> bool {
    let Some(cfg) = reasoning else {
        return false;
    };
    cfg.enabled == Some(false) || cfg.effort == Some(ReasoningEffort::None)
}

pub(crate) fn resolve_anthropic_budget_tokens(
    reasoning: &ReasoningConfig,
    max_output_tokens: u32,
) -> Result<u32, LlmError> {
    if let Some(explicit) = reasoning.budget_tokens {
        if explicit < 1024 || explicit >= max_output_tokens {
            return Err(LlmError::InvalidRequest(format!(
                "Anthropic reasoning.budget_tokens ({explicit}) must be >= 1024 and < max_output_tokens ({max_output_tokens})"
            )));
        }
        return Ok(explicit);
    }

    if max_output_tokens <= 1024 {
        return Err(LlmError::InvalidRequest(format!(
            "Anthropic budget thinking requires max_output_tokens > 1024, got {max_output_tokens}"
        )));
    }
    let effort_budget = match reasoning.effort.as_ref() {
        Some(ReasoningEffort::Minimal) => 1024,
        Some(ReasoningEffort::Low) => 2048,
        Some(ReasoningEffort::Medium) | None => 8192,
        Some(
            ReasoningEffort::High
            | ReasoningEffort::XHigh
            | ReasoningEffort::Max
            | ReasoningEffort::Custom(_),
        ) => 16_384,
        Some(ReasoningEffort::None) => {
            return Err(LlmError::InvalidRequest(
                "cannot derive Anthropic thinking budget for reasoning.effort = 'none'".to_owned(),
            ));
        }
    };
    Ok(effort_budget.min((max_output_tokens - 1024).max(1024)))
}

fn validate_protocol_options(
    protocol_family: &ModelProtocolFamily,
    spec: &ProviderEndpointSpec,
    model: &str,
    max_output_tokens: u32,
    options: &ModelCallOptions,
) -> Result<(), LlmError> {
    let strict = spec.unsupported_option_policy == UnsupportedOptionPolicy::Strict;

    match protocol_family {
        ModelProtocolFamily::OpenAiChatCompletions => {
            let compat = spec.resolve_chat_compat(model);
            if strict {
                if options.sampling.top_k.is_some() && !compat.supports_top_k {
                    return Err(LlmError::InvalidRequest(
                        "sampling.top_k is not supported on this Chat Completions profile"
                            .to_owned(),
                    ));
                }
                if options.hints.service_tier.is_some() && !compat.supports_service_tier {
                    return Err(LlmError::InvalidRequest(
                        "hints.service_tier is not supported on this Chat Completions profile"
                            .to_owned(),
                    ));
                }
                if options.hints.prompt_cache_key.is_some() && !compat.supports_prompt_cache_key {
                    return Err(LlmError::InvalidRequest(
                        "hints.prompt_cache_key is not supported on this Chat Completions profile"
                            .to_owned(),
                    ));
                }
                if !options.hints.metadata.is_empty() && !compat.supports_metadata {
                    return Err(LlmError::InvalidRequest(
                        "hints.metadata is not supported on this Chat Completions profile"
                            .to_owned(),
                    ));
                }
                if options.hints.cache_retention.is_some() {
                    return Err(LlmError::InvalidRequest(
                        "hints.cache_retention is not supported on Chat Completions endpoints"
                            .to_owned(),
                    ));
                }
                if let Some(reasoning) = &options.reasoning
                    && !reasoning.is_empty()
                {
                    let has_budget_field = compat.thinking_budget_field.is_some();
                    if compat.thinking_format == ThinkingRequestFormat::None
                        && !(reasoning.budget_tokens.is_some()
                            && has_budget_field
                            && reasoning.enabled.is_none()
                            && reasoning.effort.is_none())
                    {
                        return Err(LlmError::InvalidRequest(
                                "request-side reasoning controls are unsupported when thinking_format is none"
                                    .to_owned(),
                            ));
                    }
                    if reasoning.summary.is_some() {
                        return Err(LlmError::InvalidRequest(
                            "reasoning.summary is not supported on Chat Completions endpoints"
                                .to_owned(),
                        ));
                    }
                    let format_supports_budget = matches!(
                        compat.thinking_format,
                        ThinkingRequestFormat::OpenRouterReasoning
                            | ThinkingRequestFormat::ThinkingWithBudgetObject
                    );
                    if reasoning.budget_tokens.is_some()
                        && !has_budget_field
                        && !format_supports_budget
                    {
                        return Err(LlmError::InvalidRequest(
                                "reasoning.budget_tokens is not supported by this Chat Completions thinking_format without thinking_budget_field"
                                    .to_owned(),
                            ));
                    }
                }
                if let Some(output_format) = &options.output_format {
                    match output_format {
                        OutputFormat::Text => {}
                        OutputFormat::JsonObject => {
                            if compat.structured_output_mode
                                == ChatStructuredOutputMode::Unsupported
                            {
                                return Err(LlmError::InvalidRequest(
                                    "output_format json_object is not supported on this Chat Completions profile"
                                        .to_owned(),
                                ));
                            }
                        }
                        OutputFormat::JsonSchema(_) => {
                            if compat.structured_output_mode != ChatStructuredOutputMode::JsonSchema
                            {
                                return Err(LlmError::InvalidRequest(
                                    "output_format json_schema is not supported on this Chat Completions profile"
                                        .to_owned(),
                                ));
                            }
                        }
                    }
                }
                if options
                    .continuation
                    .as_ref()
                    .is_some_and(|c| c.mode != ContinuationMode::Stateless)
                {
                    return Err(LlmError::InvalidRequest(
                        "server-side continuation is not supported on OpenAI Chat Completions"
                            .to_owned(),
                    ));
                }
            }
        }
        ModelProtocolFamily::OpenAiResponses => {
            if spec.responses_compat.store == Some(false)
                && options
                    .continuation
                    .as_ref()
                    .is_some_and(|c| c.mode != ContinuationMode::Stateless)
            {
                return Err(LlmError::InvalidRequest(
                    "OpenAI Responses continuation requires responses_compat.store != false"
                        .to_owned(),
                ));
            }
            if strict {
                if options.sampling.top_k.is_some() {
                    return Err(LlmError::InvalidRequest(
                        "sampling.top_k is not supported on OpenAI Responses".to_owned(),
                    ));
                }
                if options.sampling.seed.is_some() {
                    return Err(LlmError::InvalidRequest(
                        "sampling.seed is not supported on OpenAI Responses".to_owned(),
                    ));
                }
                if !options.sampling.stop_sequences.is_empty() {
                    return Err(LlmError::InvalidRequest(
                        "sampling.stop_sequences is not supported on OpenAI Responses".to_owned(),
                    ));
                }
                if options.sampling.presence_penalty.is_some()
                    || options.sampling.frequency_penalty.is_some()
                {
                    return Err(LlmError::InvalidRequest(
                        "sampling presence/frequency penalties are not supported on OpenAI Responses"
                            .to_owned(),
                    ));
                }
                if options
                    .reasoning
                    .as_ref()
                    .and_then(|r| r.budget_tokens)
                    .is_some()
                {
                    return Err(LlmError::InvalidRequest(
                        "reasoning.budget_tokens is not supported on OpenAI Responses; use reasoning.effort"
                            .to_owned(),
                    ));
                }
            }
        }
        ModelProtocolFamily::AnthropicMessages => {
            if let Some(bad_header) = options.extensions.extra_headers.keys().find(|name| {
                HOST_RESERVED_PROTOCOL_HEADERS.contains(&name.trim().to_ascii_lowercase().as_str())
            }) {
                return Err(LlmError::InvalidRequest(format!(
                    "HTTP header '{bad_header}' is reserved by the Anthropic adapter"
                )));
            }
            if let Some(temp) = options.sampling.temperature
                && temp > 1.0
            {
                return Err(LlmError::InvalidRequest(format!(
                    "Anthropic sampling.temperature must be within [0.0, 1.0], got {temp}"
                )));
            }
            if let Some(reasoning) = &options.reasoning {
                if let Some(explicit_budget) = reasoning.budget_tokens
                    && (explicit_budget < 1024 || explicit_budget >= max_output_tokens)
                {
                    return Err(LlmError::InvalidRequest(format!(
                        "Anthropic reasoning.budget_tokens ({explicit_budget}) must be >= 1024 and < max_output_tokens ({max_output_tokens})"
                    )));
                }
                if is_reasoning_active(Some(reasoning)) {
                    match spec.anthropic_compat.resolve_thinking_mode(model) {
                        ResolvedAnthropicThinkingMode::Budget => {
                            let _ = resolve_anthropic_budget_tokens(reasoning, max_output_tokens)?;
                        }
                        ResolvedAnthropicThinkingMode::Adaptive => {
                            if strict && reasoning.budget_tokens.is_some() {
                                return Err(LlmError::InvalidRequest(
                                    "Anthropic adaptive thinking does not use budget_tokens; set anthropic_compat.thinking_mode = Budget or omit budget_tokens"
                                        .to_owned(),
                                ));
                            }
                        }
                    }
                    if strict
                        && (options.sampling.temperature.is_some()
                            || options.sampling.top_p.is_some())
                    {
                        return Err(LlmError::InvalidRequest(
                            "Anthropic extended thinking conflicts with sampling.temperature and sampling.top_p"
                                .to_owned(),
                        ));
                    }
                }
                if strict && reasoning.summary.is_some() {
                    return Err(LlmError::InvalidRequest(
                        "reasoning.summary is not supported on Anthropic Messages".to_owned(),
                    ));
                }
            }
            if strict {
                if options.sampling.seed.is_some() {
                    return Err(LlmError::InvalidRequest(
                        "sampling.seed is not supported on Anthropic Messages".to_owned(),
                    ));
                }
                if options.sampling.presence_penalty.is_some()
                    || options.sampling.frequency_penalty.is_some()
                {
                    return Err(LlmError::InvalidRequest(
                        "sampling presence/frequency penalties are not supported on Anthropic Messages"
                            .to_owned(),
                    ));
                }
                if options.hints.prompt_cache_key.is_some() {
                    return Err(LlmError::InvalidRequest(
                        "hints.prompt_cache_key is not supported on Anthropic Messages".to_owned(),
                    ));
                }
                if options.hints.metadata.keys().any(|k| k != "user_id") {
                    return Err(LlmError::InvalidRequest(
                        "Anthropic Messages hints.metadata only supports key 'user_id'".to_owned(),
                    ));
                }
                if let Some(tier) = &options.hints.service_tier {
                    let supported = matches!(tier, ServiceTier::Auto)
                        || matches!(tier, ServiceTier::Custom(raw) if raw == "standard_only");
                    if !supported {
                        return Err(LlmError::InvalidRequest(format!(
                            "Anthropic Messages does not support service_tier '{}'",
                            tier.as_str()
                        )));
                    }
                }
                if let Some(output_format) = &options.output_format {
                    match output_format {
                        OutputFormat::Text => {}
                        OutputFormat::JsonObject => {
                            return Err(LlmError::InvalidRequest(
                                "output_format json_object is not supported on Anthropic Messages; use json_schema"
                                    .to_owned(),
                            ));
                        }
                        OutputFormat::JsonSchema(_) => {
                            if !spec.anthropic_compat.supports_structured_output {
                                return Err(LlmError::InvalidRequest(
                                    "output_format json_schema is disabled by anthropic_compat.supports_structured_output"
                                        .to_owned(),
                                ));
                            }
                        }
                    }
                }
                if options
                    .continuation
                    .as_ref()
                    .is_some_and(|c| c.mode != ContinuationMode::Stateless)
                {
                    return Err(LlmError::InvalidRequest(
                        "server-side continuation is not supported on Anthropic Messages"
                            .to_owned(),
                    ));
                }
            }
        }
        ModelProtocolFamily::Custom(_) => {}
    }

    Ok(())
}

pub(crate) fn validate_tool_choice_against_tools(
    options: &ModelCallOptions,
    tools: &[ToolSchema],
) -> Result<(), LlmError> {
    if let Some(ToolChoice::Named { name }) = &options.tools.choice
        && !tools.iter().any(|tool| tool.name == *name)
    {
        return Err(LlmError::InvalidRequest(format!(
            "tools.choice requested tool '{name}', which is absent from request.tools"
        )));
    }
    Ok(())
}

pub(crate) fn validate_strict_tools_support(
    policy: UnsupportedOptionPolicy,
    supports_strict_tools: bool,
    tools: &[ToolSchema],
    protocol_label: &str,
) -> Result<(), LlmError> {
    if policy == UnsupportedOptionPolicy::Strict
        && !supports_strict_tools
        && tools.iter().any(|tool| tool.strict == Some(true))
    {
        return Err(LlmError::InvalidRequest(format!(
            "strict tool schemas are not supported on {protocol_label} for this endpoint profile"
        )));
    }
    Ok(())
}

pub(crate) fn merge_http_headers(
    default_headers: &BTreeMap<String, String>,
    extra_headers: &BTreeMap<String, String>,
) -> Vec<(String, String)> {
    let mut merged: BTreeMap<String, (String, String)> = BTreeMap::new();
    for (name, value) in default_headers.iter().chain(extra_headers.iter()) {
        let lower = name.to_ascii_lowercase();
        if FORBIDDEN_CALL_EXTENSION_HEADERS.contains(&lower.as_str())
            || HOST_RESERVED_PROTOCOL_HEADERS.contains(&lower.as_str())
        {
            continue;
        }
        merged.insert(lower, (name.clone(), value.clone()));
    }
    merged.into_values().collect()
}

pub(crate) fn apply_extra_body(
    body: &mut serde_json::Map<String, serde_json::Value>,
    extra_body: &BTreeMap<String, serde_json::Value>,
) {
    if extra_body.is_empty() {
        return;
    }
    let mut overlay = serde_json::Map::new();
    for (key, value) in extra_body {
        let trimmed = key.trim();
        let lower = trimmed.to_ascii_lowercase();
        if trimmed.is_empty() || hameo_llm::PROTECTED_WIRE_BODY_FIELDS.contains(&lower.as_str()) {
            continue;
        }
        overlay.insert(key.clone(), value.clone());
    }
    hameo_llm::deep_merge_json_object(body, &overlay);
}

pub(crate) const ANTHROPIC_MID_CONVERSATION_EFFORT_BETA: &str =
    "mid-conversation-output-config-2026-07-01";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedEffortPlan {
    pub top_level_effort: Option<ReasoningEffort>,
    pub keep_inline_markers: bool,
}

pub(crate) fn resolve_effort_markers(
    messages: &[Message],
    current_effort: Option<&ReasoningEffort>,
    supports_inline: bool,
) -> ResolvedEffortPlan {
    let markers: Vec<(Option<&ReasoningEffort>, Option<&ReasoningEffort>)> = messages
        .iter()
        .filter_map(Message::as_effort_change)
        .collect();
    if !supports_inline
        || markers.is_empty()
        || markers.iter().any(|(_, next)| next.is_none())
        || markers.last().and_then(|(_, next)| *next) != current_effort
    {
        return ResolvedEffortPlan {
            top_level_effort: current_effort.cloned(),
            keep_inline_markers: false,
        };
    }
    ResolvedEffortPlan {
        top_level_effort: markers[0].0.cloned(),
        keep_inline_markers: true,
    }
}

pub(crate) fn merge_anthropic_beta_header(headers: &mut Vec<(String, String)>, beta_token: &str) {
    let trimmed_token = beta_token.trim();
    if trimmed_token.is_empty() {
        return;
    }
    if let Some((_, existing_value)) = headers
        .iter_mut()
        .find(|(name, _)| name.eq_ignore_ascii_case("anthropic-beta"))
    {
        let already_present = existing_value
            .split(',')
            .map(str::trim)
            .any(|part| part == trimmed_token);
        if !already_present {
            if !existing_value.trim().is_empty() {
                existing_value.push(',');
            }
            existing_value.push_str(trimmed_token);
        }
    } else {
        headers.push(("anthropic-beta".to_owned(), trimmed_token.to_owned()));
    }
}

#[cfg(test)]
mod tests {
    use super::ProviderConfigError;
    use super::ProviderEndpointRequest;
    use crate::compat::ReasoningReplayPolicy;
    use crate::compat::ResolvedProviderProfile;

    #[test]
    fn redacts_secret_in_debug_and_validates_url() {
        let spec = ProviderEndpointRequest::new(
            "https://api.example.com/v1/",
            "model-a",
            "sk-very-secret-value",
        )
        .resolve()
        .expect("resolve endpoint");

        let debug_str = format!("{spec:?}");
        assert!(!debug_str.contains("sk-very-secret-value"));
        assert!(debug_str.contains("[REDACTED]"));
        assert_eq!(spec.base_url, "https://api.example.com/v1");
        assert_eq!(spec.default_max_output_tokens, 4096);
        assert_eq!(spec.connect_timeout_ms, 10_000);
        assert_eq!(spec.stream_idle_timeout_ms, 60_000);
        assert!(spec.default_chat_compat.include_stream_usage);
        assert_eq!(
            spec.default_chat_compat.resolved_profile,
            ResolvedProviderProfile::OpenAiCompatible
        );
        assert_eq!(spec.anthropic_compat.anthropic_version, "2023-06-01");

        // Multi-model gateway switches from default generic model to a deepseek-* model cleanly.
        let per_model = spec.resolve_chat_compat("deepseek/deepseek-r1");
        assert_eq!(
            per_model.resolved_profile,
            ResolvedProviderProfile::DeepSeek
        );
        assert_eq!(
            per_model.reasoning_replay,
            ReasoningReplayPolicy::RequireField
        );

        let mut bad_url =
            ProviderEndpointRequest::new("ftp://invalid.example.com", "model-a", "sk-key");
        bad_url.default_max_output_tokens = Some(1024);
        let err = bad_url.resolve().expect_err("reject non-http scheme");
        assert!(matches!(err, ProviderConfigError::InvalidUrl(_)));

        let mut zero_timeout =
            ProviderEndpointRequest::new("https://api.example.com/v1", "model-a", "sk-key");
        zero_timeout.stream_idle_timeout_ms = Some(0);
        let err = zero_timeout.resolve().expect_err("reject zero timeout");
        assert_eq!(
            err,
            ProviderConfigError::ZeroTimeout("stream_idle_timeout_ms")
        );

        let mut blank_field =
            ProviderEndpointRequest::new("https://api.example.com/v1", "model-a", "sk-key");
        blank_field.chat_compat.reasoning_field = Some("   ".to_owned());
        let err = blank_field
            .resolve()
            .expect_err("reject blank reasoning field");
        assert_eq!(
            err,
            ProviderConfigError::BlankField("chat_compat.reasoning_field")
        );
    }

    #[test]
    fn redacts_default_headers_and_validates_inheritance_and_anthropic_thinking_rules() {
        use std::collections::BTreeMap;

        use hameo_llm::LlmError;
        use hameo_llm::ModelCallRequest;
        use hameo_llm::ModelProtocolFamily;
        use hameo_llm::ReasoningConfig;
        use hameo_llm::ReasoningEffort;
        use hameo_llm::ToolSchema;

        use super::merge_http_headers;
        use super::resolve_call_with_defaults;
        use super::validate_tool_choice_against_tools;
        use crate::compat::AnthropicThinkingMode;
        use crate::compat::UnsupportedOptionPolicy;

        let mut req = ProviderEndpointRequest::new(
            "https://api.example.com/v1",
            "claude-sonnet-4-5-20250929",
            "sk-secret-key",
        );
        req.default_headers
            .insert("X-Gateway-Secret".to_owned(), "super-secret-hdr".to_owned());
        req.default_options.reasoning = Some(ReasoningConfig {
            enabled: Some(true),
            effort: Some(ReasoningEffort::High),
            ..Default::default()
        });
        req.default_options.sampling.temperature = Some(0.4);
        req.anthropic_compat.thinking_mode = Some(AnthropicThinkingMode::Auto);

        let spec = req.resolve().expect("resolve valid endpoint");
        let debug_str = format!("{spec:?}");
        assert!(!debug_str.contains("super-secret-hdr"));
        assert!(debug_str.contains("X-Gateway-Secret"));
        assert!(debug_str.contains("[REDACTED]"));

        // Default Ignore allows Anthropic thinking + temperature in resolve_call().
        let resolved_ignore = resolve_call_with_defaults(
            "anthropic",
            ModelProtocolFamily::AnthropicMessages,
            &spec,
            ModelCallRequest::default(),
        )
        .expect("ignore policy resolves");
        assert_eq!(resolved_ignore.temperature(), Some(0.4));

        // Explicit Anthropic budget_tokens < 1024 ALWAYS fails fast.
        let low_budget = resolve_call_with_defaults(
            "anthropic",
            ModelProtocolFamily::AnthropicMessages,
            &spec,
            ModelCallRequest::default().with_reasoning(ReasoningConfig {
                enabled: Some(true),
                budget_tokens: Some(512),
                ..Default::default()
            }),
        );
        assert!(matches!(low_budget, Err(LlmError::InvalidRequest(_))));

        // Anthropic temperature > 1.0 ALWAYS fails fast.
        let bad_temp = resolve_call_with_defaults(
            "anthropic",
            ModelProtocolFamily::AnthropicMessages,
            &spec,
            ModelCallRequest::default().with_temperature(1.5),
        );
        assert!(matches!(bad_temp, Err(LlmError::InvalidRequest(_))));

        // Strict policy rejects thinking + temperature conflict and unsupported OpenAI Chat top_k.
        let mut strict_req = ProviderEndpointRequest::new(
            "https://api.anthropic.com",
            "claude-sonnet-4-5-20250929",
            "sk-key",
        );
        strict_req.unsupported_option_policy = UnsupportedOptionPolicy::Strict;
        strict_req.default_options.reasoning = Some(ReasoningConfig {
            enabled: Some(true),
            effort: Some(ReasoningEffort::Medium),
            ..Default::default()
        });
        strict_req.default_options.sampling.temperature = Some(0.5);
        let strict_spec = strict_req.resolve().expect("strict spec");
        assert!(matches!(
            resolve_call_with_defaults(
                "anthropic",
                ModelProtocolFamily::AnthropicMessages,
                &strict_spec,
                ModelCallRequest::default(),
            ),
            Err(LlmError::InvalidRequest(_))
        ));

        let mut strict_chat =
            ProviderEndpointRequest::new("https://api.openai.com/v1", "gpt-5", "sk-key");
        strict_chat.unsupported_option_policy = UnsupportedOptionPolicy::Strict;
        let strict_chat_spec = strict_chat.resolve().expect("strict chat spec");
        assert!(matches!(
            resolve_call_with_defaults(
                "openai",
                ModelProtocolFamily::OpenAiChatCompletions,
                &strict_chat_spec,
                ModelCallRequest::default().with_top_k(20),
            ),
            Err(LlmError::InvalidRequest(_))
        ));

        // ToolChoice::Named missing from tools fails validation.
        let call_with_named = ModelCallRequest::default()
            .with_tool_choice(hameo_llm::ToolChoice::Named {
                name: "missing_tool".to_owned(),
            })
            .options;
        assert!(matches!(
            validate_tool_choice_against_tools(
                &call_with_named,
                &[ToolSchema {
                    name: "other".to_owned(),
                    description: "other".to_owned(),
                    parameters_schema: serde_json::json!({}),
                    strict: None,
                }]
            ),
            Err(LlmError::InvalidRequest(_))
        ));

        // Header merging preserves custom case-insensitivity and blocks reserved auth headers.
        let merged = merge_http_headers(
            &BTreeMap::from([("X-Trace".to_owned(), "1".to_owned())]),
            &BTreeMap::from([
                ("x-trace".to_owned(), "2".to_owned()),
                ("anthropic-version".to_owned(), "2099-01-01".to_owned()),
            ]),
        );
        assert_eq!(merged, vec![("x-trace".to_owned(), "2".to_owned())]);

        // Anthropic reserved header cannot bypass adapter version management.
        assert!(matches!(
            resolve_call_with_defaults(
                "anthropic",
                ModelProtocolFamily::AnthropicMessages,
                &spec,
                ModelCallRequest::default().with_extra_header("Anthropic-Version", "2099-01-01"),
            ),
            Err(LlmError::InvalidRequest(_))
        ));

        // 1024 < max_output_tokens < 2048 clamps effort budget safely to 1024 (< max_output_tokens).
        let derived_1500 = super::resolve_anthropic_budget_tokens(
            &ReasoningConfig {
                enabled: Some(true),
                effort: Some(ReasoningEffort::Medium),
                ..Default::default()
            },
            1500,
        )
        .expect("1500 clamps cleanly to 1024");
        assert_eq!(derived_1500, 1024);

        // Strict Adaptive mode rejects explicit budget_tokens.
        let mut strict_adaptive =
            ProviderEndpointRequest::new("https://api.anthropic.com", "claude-opus-4-6", "sk-key");
        strict_adaptive.unsupported_option_policy = UnsupportedOptionPolicy::Strict;
        let strict_adaptive_spec = strict_adaptive.resolve().expect("strict adaptive");
        assert!(matches!(
            resolve_call_with_defaults(
                "anthropic",
                ModelProtocolFamily::AnthropicMessages,
                &strict_adaptive_spec,
                ModelCallRequest::default()
                    .with_max_output_tokens(4096)
                    .with_reasoning(ReasoningConfig {
                        enabled: Some(true),
                        budget_tokens: Some(2048),
                        ..Default::default()
                    }),
            ),
            Err(LlmError::InvalidRequest(_))
        ));
    }

    #[test]
    fn validates_structured_output_continuation_effort_markers_and_betas() {
        use hameo_llm::ContinuationConfig;
        use hameo_llm::ContinuationMode;
        use hameo_llm::JsonSchemaOutputSpec;
        use hameo_llm::LlmError;
        use hameo_llm::Message;
        use hameo_llm::ModelCallRequest;
        use hameo_llm::ModelProtocolFamily;
        use hameo_llm::OutputFormat;
        use hameo_llm::ReasoningEffort;
        use hameo_llm::Role;

        use super::ANTHROPIC_MID_CONVERSATION_EFFORT_BETA;
        use super::ResolvedEffortPlan;
        use super::merge_anthropic_beta_header;
        use super::resolve_call_with_defaults;
        use super::resolve_effort_markers;
        use crate::compat::ProviderProfile;
        use crate::compat::UnsupportedOptionPolicy;

        // normalize_for_strict materializes into ModelCallSpec at resolve_call time.
        let generic_spec =
            ProviderEndpointRequest::new("https://api.openai.com/v1", "gpt-5", "sk-key")
                .resolve()
                .expect("resolve");
        let resolved = resolve_call_with_defaults(
            "openai",
            ModelProtocolFamily::OpenAiResponses,
            &generic_spec,
            ModelCallRequest::default().with_output_format(OutputFormat::JsonSchema(
                JsonSchemaOutputSpec {
                    name: "answer".to_owned(),
                    description: None,
                    schema: serde_json::json!({
                        "type": "object",
                        "properties": {
                            "req": { "type": "string" },
                            "opt": { "type": "integer" }
                        },
                        "required": ["req"]
                    }),
                    strict: Some(true),
                    normalize_for_strict: true,
                },
            )),
        )
        .expect("normalize schema");
        let Some(OutputFormat::JsonSchema(schema_spec)) = resolved.options.output_format else {
            panic!("expected JsonSchema");
        };
        assert_eq!(schema_spec.schema["additionalProperties"], false);
        assert_eq!(
            schema_spec.schema["properties"]["opt"],
            serde_json::json!({ "anyOf": [{ "type": "integer" }, { "type": "null" }] })
        );

        // Strict policy rejects JsonSchema on DeepSeek (JsonObjectOnly) and JsonObject on Anthropic.
        let mut ds_strict =
            ProviderEndpointRequest::new("https://api.deepseek.com/v1", "deepseek-chat", "sk-key");
        ds_strict.profile = ProviderProfile::DeepSeek;
        ds_strict.unsupported_option_policy = UnsupportedOptionPolicy::Strict;
        let ds_spec = ds_strict.resolve().expect("ds resolve");
        assert!(matches!(
            resolve_call_with_defaults(
                "deepseek",
                ModelProtocolFamily::OpenAiChatCompletions,
                &ds_spec,
                ModelCallRequest::default()
                    .with_json_schema_output("out", serde_json::json!({"type": "object"})),
            ),
            Err(LlmError::InvalidRequest(_))
        ));
        assert!(matches!(
            resolve_call_with_defaults(
                "deepseek",
                ModelProtocolFamily::OpenAiChatCompletions,
                &ds_spec,
                ModelCallRequest::default().with_auto_chain(None),
            ),
            Err(LlmError::InvalidRequest(_))
        ));

        let mut ant_strict =
            ProviderEndpointRequest::new("https://api.anthropic.com", "claude-opus-4-6", "sk-key");
        ant_strict.unsupported_option_policy = UnsupportedOptionPolicy::Strict;
        let ant_spec = ant_strict.resolve().expect("ant resolve");
        assert!(matches!(
            resolve_call_with_defaults(
                "anthropic",
                ModelProtocolFamily::AnthropicMessages,
                &ant_spec,
                ModelCallRequest::default().with_json_object_output(),
            ),
            Err(LlmError::InvalidRequest(_))
        ));

        // OpenAI Responses ALWAYS rejects non-stateless continuation when store == Some(false),
        // even under UnsupportedOptionPolicy::Ignore.
        let mut no_store =
            ProviderEndpointRequest::new("https://api.openai.com/v1", "gpt-5", "sk-key");
        no_store.responses_compat.store = Some(false);
        no_store.unsupported_option_policy = UnsupportedOptionPolicy::Ignore;
        let no_store_spec = no_store.resolve().expect("no store spec");
        assert!(matches!(
            resolve_call_with_defaults(
                "responses",
                ModelProtocolFamily::OpenAiResponses,
                &no_store_spec,
                ModelCallRequest::default().with_continuation(ContinuationConfig {
                    mode: ContinuationMode::AutoChain,
                    ..Default::default()
                }),
            ),
            Err(LlmError::InvalidRequest(_))
        ));

        // resolve_effort_markers freezes top-level at first.previous when supported & matching,
        // and strips otherwise (unsupported, mismatch, or None marker).
        let messages = vec![
            Message::text(Role::User, "hi"),
            Message::effort_change(Some(ReasoningEffort::Medium), Some(ReasoningEffort::High)),
            Message::text(Role::User, "next"),
        ];
        assert_eq!(
            resolve_effort_markers(&messages, Some(&ReasoningEffort::High), true),
            ResolvedEffortPlan {
                top_level_effort: Some(ReasoningEffort::Medium),
                keep_inline_markers: true,
            }
        );
        assert_eq!(
            resolve_effort_markers(&messages, Some(&ReasoningEffort::High), false),
            ResolvedEffortPlan {
                top_level_effort: Some(ReasoningEffort::High),
                keep_inline_markers: false,
            }
        );
        assert_eq!(
            resolve_effort_markers(&messages, Some(&ReasoningEffort::Low), true),
            ResolvedEffortPlan {
                top_level_effort: Some(ReasoningEffort::Low),
                keep_inline_markers: false,
            }
        );
        let with_none_marker = vec![Message::effort_change(Some(ReasoningEffort::High), None)];
        assert_eq!(
            resolve_effort_markers(&with_none_marker, None, true),
            ResolvedEffortPlan {
                top_level_effort: None,
                keep_inline_markers: false,
            }
        );

        // merge_anthropic_beta_header adds, merges comma-separated, and avoids duplicates case-insensitively.
        let mut headers = Vec::new();
        merge_anthropic_beta_header(&mut headers, ANTHROPIC_MID_CONVERSATION_EFFORT_BETA);
        assert_eq!(
            headers,
            vec![(
                "anthropic-beta".to_owned(),
                ANTHROPIC_MID_CONVERSATION_EFFORT_BETA.to_owned()
            )]
        );
        let mut existing = vec![(
            "Anthropic-Beta".to_owned(),
            "interleaved-thinking-2025-05-14".to_owned(),
        )];
        merge_anthropic_beta_header(&mut existing, ANTHROPIC_MID_CONVERSATION_EFFORT_BETA);
        merge_anthropic_beta_header(&mut existing, ANTHROPIC_MID_CONVERSATION_EFFORT_BETA);
        assert_eq!(
            existing,
            vec![(
                "Anthropic-Beta".to_owned(),
                format!("interleaved-thinking-2025-05-14,{ANTHROPIC_MID_CONVERSATION_EFFORT_BETA}")
            )]
        );
    }
}
