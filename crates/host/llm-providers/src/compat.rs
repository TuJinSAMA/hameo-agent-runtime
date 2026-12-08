use std::str::FromStr;

use hameo_llm::PROTECTED_WIRE_BODY_FIELDS;
use serde::Deserialize;
use serde::Serialize;

use crate::config::DEFAULT_ANTHROPIC_VERSION;
use crate::config::ProviderConfigError;

/// Default wire JSON key for textual assistant reasoning on Chat Completions endpoints.
pub const DEFAULT_REASONING_FIELD: &str = "reasoning_content";
/// Protocol-scoped opaque format tag for structured `reasoning_details` arrays.
pub const CHAT_REASONING_DETAILS_FORMAT: &str = "chat_reasoning_details";
/// Protocol-scoped opaque format tag for `reasoning_opaque` continuation payloads.
pub const CHAT_REASONING_OPAQUE_FORMAT: &str = "chat_reasoning_opaque";
/// Protocol-scoped opaque format tag for Anthropic signed `thinking` blocks.
pub const ANTHROPIC_THINKING_BLOCK_FORMAT: &str = "anthropic_thinking_block";
/// Protocol-scoped opaque format tag for Anthropic `redacted_thinking` blocks.
pub const ANTHROPIC_REDACTED_THINKING_FORMAT: &str = "anthropic_redacted_thinking";

/// High-level endpoint compatibility profile selector.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderProfile {
    /// Infers the compatibility profile deterministically from base URL host and target model.
    #[default]
    Auto,
    /// Strict OpenAI API dialect (`developer` role, `max_completion_tokens` for reasoning models,
    /// no `reasoning_content` replay).
    OpenAi,
    /// DeepSeek Chat Completions dialect (mandatory `reasoning_content` replay including `""`,
    /// `system` role lowering for `Role::Developer`, `max_tokens`).
    DeepSeek,
    /// Generic OpenAI-compatible gateway/proxy dialect (replays observed textual/structured
    /// reasoning when present without injecting empty strings, `system` role lowering).
    OpenAiCompatible,
}

impl FromStr for ProviderProfile {
    type Err = ProviderConfigError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "openai" => Ok(Self::OpenAi),
            "deepseek" => Ok(Self::DeepSeek),
            "openai_compatible" | "openai-compatible" => Ok(Self::OpenAiCompatible),
            _ => Err(ProviderConfigError::InvalidProfile(raw.trim().to_owned())),
        }
    }
}

/// Policy governing portable [`hameo_llm::ModelCallOptions`] unsupported by an endpoint/protocol.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnsupportedOptionPolicy {
    /// Silently omit protocol-unsupported portable knobs on wire (invariant bounds/guards still fail).
    #[default]
    Ignore,
    /// Fail `resolve_call()` when a portable option or combination is unsupported on the target protocol.
    Strict,
}

/// Request-side thinking / reasoning wire encoding for OpenAI Chat Completions endpoints.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingRequestFormat {
    /// Do not emit native request-side thinking control fields.
    None,
    /// Standard `reasoning_effort` top-level string field.
    #[default]
    OpenAiReasoningEffort,
    /// Object toggle `thinking: { "type": "enabled" | "disabled" }`.
    ThinkingObject,
    /// Object toggle with optional token budget `thinking: { "type": "enabled" | "disabled", "budget_tokens"?: u32 }`.
    ThinkingWithBudgetObject,
    /// Top-level boolean flag `enable_thinking: true | false`.
    EnableThinkingFlag,
    /// Chat template object flag `chat_template_kwargs: { "enable_thinking": true | false }`.
    ChatTemplateEnableThinking,
    /// Unified gateway object `reasoning: { "enabled"?: bool, "effort"?: string, "max_tokens"?: u32 }`.
    OpenRouterReasoning,
}

/// Extended thinking payload strategy for Anthropic Messages endpoints.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnthropicThinkingMode {
    /// Uses `Adaptive` for Claude 4.6+ models and `Budget` otherwise.
    #[default]
    Auto,
    /// Always emits `thinking: { "type": "enabled", "budget_tokens": ... }`.
    Budget,
    /// Always emits `thinking: { "type": "adaptive" }` alongside `output_config.effort`.
    Adaptive,
}

/// Materialized Anthropic thinking mode for a specific target model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ResolvedAnthropicThinkingMode {
    Budget,
    Adaptive,
}

/// Concrete resolved profile after eliminating [`ProviderProfile::Auto`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolvedProviderProfile {
    OpenAi,
    DeepSeek,
    OpenAiCompatible,
}

/// Controls how historical assistant reasoning is serialized back onto Chat Completions wire payloads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningReplayPolicy {
    /// Never emits reasoning fields on assistant messages.
    Disabled,
    /// Emits reasoning fields only when non-empty reasoning or structured metadata is present.
    IfPresent,
    /// Always emits the configured/observed reasoning field on assistant messages (using `""` if absent).
    RequireField,
}

/// Wire JSON field used for output token limits in Chat Completions payloads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaxTokensField {
    MaxTokens,
    MaxCompletionTokens,
}

/// Wire JSON role emitted for [`hameo_llm::Role::Developer`] messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeveloperRoleMode {
    Developer,
    System,
}

/// Wire JSON value for `assistant.content` when `tool_calls` are present and text is empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmptyAssistantContentMode {
    Null,
    EmptyString,
}

/// Structured output wire support level on OpenAI Chat Completions endpoints.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatStructuredOutputMode {
    #[default]
    JsonSchema,
    JsonObjectOnly,
    Unsupported,
}

/// Unvalidated per-field compatibility overrides for OpenAI Chat Completions endpoints.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenAiChatCompatRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_replay: Option<ReasoningReplayPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_format: Option<ThinkingRequestFormat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_budget_field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens_field: Option<MaxTokensField>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub developer_role: Option<DeveloperRoleMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub empty_assistant_tool_content: Option<EmptyAssistantContentMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output_mode: Option<ChatStructuredOutputMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_stream_usage: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_structured_reasoning: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_top_k: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_service_tier: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_prompt_cache_key: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_metadata: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_strict_tools: Option<bool>,
}

/// Validated compatibility overrides materialized by [`crate::ProviderEndpointRequest::resolve`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ValidatedChatCompatOverrides {
    pub reasoning_replay: Option<ReasoningReplayPolicy>,
    pub reasoning_field: Option<String>,
    pub thinking_format: Option<ThinkingRequestFormat>,
    pub thinking_budget_field: Option<String>,
    pub max_tokens_field: Option<MaxTokensField>,
    pub developer_role: Option<DeveloperRoleMode>,
    pub empty_assistant_tool_content: Option<EmptyAssistantContentMode>,
    pub structured_output_mode: Option<ChatStructuredOutputMode>,
    pub include_stream_usage: Option<bool>,
    pub replay_structured_reasoning: Option<bool>,
    pub supports_top_k: Option<bool>,
    pub supports_service_tier: Option<bool>,
    pub supports_prompt_cache_key: Option<bool>,
    pub supports_metadata: Option<bool>,
    pub supports_strict_tools: Option<bool>,
}

fn validate_wire_field_override(
    raw: Option<String>,
    source_name: &'static str,
) -> Result<Option<String>, ProviderConfigError> {
    match raw {
        Some(value) => {
            let trimmed = value.trim().to_owned();
            if trimmed.is_empty() {
                return Err(ProviderConfigError::BlankField(source_name));
            }
            let lower = trimmed.to_ascii_lowercase();
            if PROTECTED_WIRE_BODY_FIELDS.contains(&lower.as_str()) {
                return Err(ProviderConfigError::ReservedWireField(trimmed, source_name));
            }
            Ok(Some(trimmed))
        }
        None => Ok(None),
    }
}

impl ValidatedChatCompatOverrides {
    pub(crate) fn validate(req: OpenAiChatCompatRequest) -> Result<Self, ProviderConfigError> {
        let reasoning_field =
            validate_wire_field_override(req.reasoning_field, "chat_compat.reasoning_field")?;
        let thinking_budget_field = validate_wire_field_override(
            req.thinking_budget_field,
            "chat_compat.thinking_budget_field",
        )?;
        Ok(Self {
            reasoning_replay: req.reasoning_replay,
            reasoning_field,
            thinking_format: req.thinking_format,
            thinking_budget_field,
            max_tokens_field: req.max_tokens_field,
            developer_role: req.developer_role,
            empty_assistant_tool_content: req.empty_assistant_tool_content,
            structured_output_mode: req.structured_output_mode,
            include_stream_usage: req.include_stream_usage,
            replay_structured_reasoning: req.replay_structured_reasoning,
            supports_top_k: req.supports_top_k,
            supports_service_tier: req.supports_service_tier,
            supports_prompt_cache_key: req.supports_prompt_cache_key,
            supports_metadata: req.supports_metadata,
            supports_strict_tools: req.supports_strict_tools,
        })
    }
}

/// Explicitly resolved OpenAI Chat Completions compatibility specification for a target model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenAiChatCompatSpec {
    pub resolved_profile: ResolvedProviderProfile,
    pub reasoning_replay: ReasoningReplayPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_field_override: Option<String>,
    pub default_reasoning_field: String,
    pub thinking_format: ThinkingRequestFormat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_budget_field: Option<String>,
    pub max_tokens_field: MaxTokensField,
    pub developer_role: DeveloperRoleMode,
    pub empty_assistant_tool_content: EmptyAssistantContentMode,
    pub structured_output_mode: ChatStructuredOutputMode,
    pub include_stream_usage: bool,
    pub replay_structured_reasoning: bool,
    pub supports_top_k: bool,
    pub supports_service_tier: bool,
    pub supports_prompt_cache_key: bool,
    pub supports_metadata: bool,
    #[serde(default)]
    pub supports_strict_tools: bool,
}

impl OpenAiChatCompatSpec {
    /// Returns the prioritized, deduplicated list of SSE delta JSON keys probed for textual reasoning.
    #[must_use]
    pub fn inbound_reasoning_fields(&self) -> Vec<&str> {
        let mut fields = Vec::with_capacity(5);
        if let Some(override_field) = self.reasoning_field_override.as_deref() {
            push_unique_field(&mut fields, override_field);
        }
        push_unique_field(&mut fields, &self.default_reasoning_field);
        push_unique_field(&mut fields, "reasoning_content");
        push_unique_field(&mut fields, "reasoning");
        push_unique_field(&mut fields, "reasoning_text");
        fields
    }

    /// Chooses the outbound JSON key for assistant reasoning with priority:
    /// `explicit override > stream-observed field > profile default`.
    #[must_use]
    pub fn outbound_reasoning_field<'a>(&'a self, observed: Option<&'a str>) -> &'a str {
        if let Some(override_field) = self.reasoning_field_override.as_deref() {
            return override_field;
        }
        if let Some(observed_field) = observed.filter(|s| !s.trim().is_empty()) {
            return observed_field;
        }
        &self.default_reasoning_field
    }
}

fn push_unique_field<'a>(fields: &mut Vec<&'a str>, candidate: &'a str) {
    if !candidate.trim().is_empty() && !fields.contains(&candidate) {
        fields.push(candidate);
    }
}

/// Unvalidated Anthropic Messages compatibility proposal.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnthropicCompatRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_signed_thinking: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_mode: Option<AnthropicThinkingMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_prompt_cache_markers: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_structured_output: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_mid_conversation_effort: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_strict_tools: Option<bool>,
}

/// Explicitly resolved Anthropic Messages compatibility specification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnthropicCompatSpec {
    pub anthropic_version: String,
    pub replay_signed_thinking: bool,
    pub thinking_mode: AnthropicThinkingMode,
    pub enable_prompt_cache_markers: bool,
    pub supports_structured_output: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_mid_conversation_effort: Option<bool>,
    #[serde(default)]
    pub supports_strict_tools: bool,
}

impl AnthropicCompatSpec {
    /// Materializes the concrete thinking mode for `model`.
    #[must_use]
    pub fn resolve_thinking_mode(&self, model: &str) -> ResolvedAnthropicThinkingMode {
        match self.thinking_mode {
            AnthropicThinkingMode::Budget => ResolvedAnthropicThinkingMode::Budget,
            AnthropicThinkingMode::Adaptive => ResolvedAnthropicThinkingMode::Adaptive,
            AnthropicThinkingMode::Auto => {
                if is_anthropic_adaptive_model(model) {
                    ResolvedAnthropicThinkingMode::Adaptive
                } else {
                    ResolvedAnthropicThinkingMode::Budget
                }
            }
        }
    }

    /// Returns whether inline mid-conversation effort control items should be emitted for `model`.
    ///
    /// Defaults conservatively to `false` on Claude 4.x and unknown models unless explicitly
    /// enabled via `supports_mid_conversation_effort = Some(true)` or matching Claude 5+.
    #[must_use]
    pub fn supports_mid_conversation_effort(&self, model: &str) -> bool {
        if let Some(explicit) = self.supports_mid_conversation_effort {
            return explicit;
        }
        let leaf = normalize_model_leaf(model);
        ["claude-5", "opus-5", "sonnet-5", "haiku-5"]
            .iter()
            .any(|marker| leaf.contains(marker))
    }
}

/// Unvalidated OpenAI Responses compatibility proposal.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenAiResponsesCompatRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_encrypted_reasoning: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_encrypted_reasoning: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_mid_conversation_effort: Option<bool>,
}

/// Explicitly resolved OpenAI Responses compatibility specification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenAiResponsesCompatSpec {
    pub replay_encrypted_reasoning: bool,
    pub include_encrypted_reasoning: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_mid_conversation_effort: Option<bool>,
}

impl OpenAiResponsesCompatSpec {
    /// Returns whether inline `configuration_update` effort items should be emitted for `model`.
    ///
    /// Defaults conservatively to `false` on GPT-5 and unknown models unless explicitly enabled
    /// via `supports_mid_conversation_effort = Some(true)` or matching future GPT-6+ models.
    #[must_use]
    pub fn supports_mid_conversation_effort(&self, model: &str) -> bool {
        if let Some(explicit) = self.supports_mid_conversation_effort {
            return explicit;
        }
        let leaf = normalize_model_leaf(model);
        leaf.strip_prefix("gpt-6")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['-', '_', '.']))
    }
}

pub(crate) fn resolve_anthropic_compat(
    req: AnthropicCompatRequest,
) -> Result<AnthropicCompatSpec, ProviderConfigError> {
    let anthropic_version = match req.anthropic_version {
        Some(ver) => {
            let trimmed = ver.trim().to_owned();
            if trimmed.is_empty() {
                return Err(ProviderConfigError::BlankField("anthropic_version"));
            }
            trimmed
        }
        None => DEFAULT_ANTHROPIC_VERSION.to_owned(),
    };
    Ok(AnthropicCompatSpec {
        anthropic_version,
        replay_signed_thinking: req.replay_signed_thinking.unwrap_or(true),
        thinking_mode: req.thinking_mode.unwrap_or_default(),
        enable_prompt_cache_markers: req.enable_prompt_cache_markers.unwrap_or(true),
        supports_structured_output: req.supports_structured_output.unwrap_or(true),
        supports_mid_conversation_effort: req.supports_mid_conversation_effort,
        supports_strict_tools: req.supports_strict_tools.unwrap_or(false),
    })
}

pub(crate) fn resolve_responses_compat(
    req: OpenAiResponsesCompatRequest,
) -> OpenAiResponsesCompatSpec {
    OpenAiResponsesCompatSpec {
        replay_encrypted_reasoning: req.replay_encrypted_reasoning.unwrap_or(false),
        include_encrypted_reasoning: req.include_encrypted_reasoning.unwrap_or(false),
        store: req.store,
        supports_mid_conversation_effort: req.supports_mid_conversation_effort,
    }
}

fn is_anthropic_adaptive_model(model: &str) -> bool {
    let leaf = normalize_model_leaf(model);
    ["4-6", "4.6", "4-7", "4.7", "claude-5", "opus-5", "sonnet-5"]
        .iter()
        .any(|marker| leaf.contains(marker))
}

pub(crate) fn resolve_openai_chat_compat(
    base_url: &str,
    model: &str,
    profile: ProviderProfile,
    overrides: &ValidatedChatCompatOverrides,
) -> OpenAiChatCompatSpec {
    let resolved_profile = match profile {
        ProviderProfile::Auto => infer_profile(base_url, model),
        ProviderProfile::OpenAi => ResolvedProviderProfile::OpenAi,
        ProviderProfile::DeepSeek => ResolvedProviderProfile::DeepSeek,
        ProviderProfile::OpenAiCompatible => ResolvedProviderProfile::OpenAiCompatible,
    };

    let mut spec = match resolved_profile {
        ResolvedProviderProfile::DeepSeek => OpenAiChatCompatSpec {
            resolved_profile,
            reasoning_replay: ReasoningReplayPolicy::RequireField,
            reasoning_field_override: None,
            default_reasoning_field: DEFAULT_REASONING_FIELD.to_owned(),
            thinking_format: ThinkingRequestFormat::ThinkingObject,
            thinking_budget_field: None,
            max_tokens_field: MaxTokensField::MaxTokens,
            developer_role: DeveloperRoleMode::System,
            empty_assistant_tool_content: EmptyAssistantContentMode::Null,
            structured_output_mode: ChatStructuredOutputMode::JsonObjectOnly,
            include_stream_usage: true,
            replay_structured_reasoning: true,
            supports_top_k: false,
            supports_service_tier: false,
            supports_prompt_cache_key: false,
            supports_metadata: false,
            supports_strict_tools: false,
        },
        ResolvedProviderProfile::OpenAi => OpenAiChatCompatSpec {
            resolved_profile,
            reasoning_replay: ReasoningReplayPolicy::Disabled,
            reasoning_field_override: None,
            default_reasoning_field: DEFAULT_REASONING_FIELD.to_owned(),
            thinking_format: if is_openai_max_completion_tokens_model(model) {
                ThinkingRequestFormat::OpenAiReasoningEffort
            } else {
                ThinkingRequestFormat::None
            },
            thinking_budget_field: None,
            max_tokens_field: if is_openai_max_completion_tokens_model(model) {
                MaxTokensField::MaxCompletionTokens
            } else {
                MaxTokensField::MaxTokens
            },
            developer_role: DeveloperRoleMode::Developer,
            empty_assistant_tool_content: EmptyAssistantContentMode::Null,
            structured_output_mode: ChatStructuredOutputMode::JsonSchema,
            include_stream_usage: true,
            replay_structured_reasoning: false,
            supports_top_k: false,
            supports_service_tier: true,
            supports_prompt_cache_key: true,
            supports_metadata: true,
            supports_strict_tools: true,
        },
        ResolvedProviderProfile::OpenAiCompatible => OpenAiChatCompatSpec {
            resolved_profile,
            reasoning_replay: ReasoningReplayPolicy::IfPresent,
            reasoning_field_override: None,
            default_reasoning_field: DEFAULT_REASONING_FIELD.to_owned(),
            thinking_format: ThinkingRequestFormat::OpenAiReasoningEffort,
            thinking_budget_field: None,
            max_tokens_field: MaxTokensField::MaxTokens,
            developer_role: DeveloperRoleMode::System,
            empty_assistant_tool_content: EmptyAssistantContentMode::Null,
            structured_output_mode: ChatStructuredOutputMode::JsonSchema,
            include_stream_usage: true,
            replay_structured_reasoning: true,
            supports_top_k: false,
            supports_service_tier: false,
            supports_prompt_cache_key: false,
            supports_metadata: false,
            supports_strict_tools: true,
        },
    };

    if extract_url_host(base_url)
        .map(str::to_ascii_lowercase)
        .as_deref()
        .is_some_and(is_openrouter_host)
    {
        spec.thinking_format = ThinkingRequestFormat::OpenRouterReasoning;
        spec.supports_top_k = true;
    }

    if let Some(policy) = overrides.reasoning_replay {
        spec.reasoning_replay = policy;
    }
    if let Some(field) = overrides.reasoning_field.as_ref() {
        spec.reasoning_field_override = Some(field.clone());
    }
    if let Some(thinking_format) = overrides.thinking_format {
        spec.thinking_format = thinking_format;
    }
    if let Some(budget_field) = overrides.thinking_budget_field.as_ref() {
        spec.thinking_budget_field = Some(budget_field.clone());
    }
    if let Some(max_tokens) = overrides.max_tokens_field {
        spec.max_tokens_field = max_tokens;
    }
    if let Some(dev_role) = overrides.developer_role {
        spec.developer_role = dev_role;
    }
    if let Some(empty_mode) = overrides.empty_assistant_tool_content {
        spec.empty_assistant_tool_content = empty_mode;
    }
    if let Some(structured_mode) = overrides.structured_output_mode {
        spec.structured_output_mode = structured_mode;
    }
    if let Some(include_usage) = overrides.include_stream_usage {
        spec.include_stream_usage = include_usage;
    }
    if let Some(replay_structured) = overrides.replay_structured_reasoning {
        spec.replay_structured_reasoning = replay_structured;
    }
    if let Some(supports_top_k) = overrides.supports_top_k {
        spec.supports_top_k = supports_top_k;
    }
    if let Some(supports_service_tier) = overrides.supports_service_tier {
        spec.supports_service_tier = supports_service_tier;
    }
    if let Some(supports_prompt_cache_key) = overrides.supports_prompt_cache_key {
        spec.supports_prompt_cache_key = supports_prompt_cache_key;
    }
    if let Some(supports_metadata) = overrides.supports_metadata {
        spec.supports_metadata = supports_metadata;
    }
    if let Some(supports_strict_tools) = overrides.supports_strict_tools {
        spec.supports_strict_tools = supports_strict_tools;
    }

    spec
}

fn infer_profile(base_url: &str, model: &str) -> ResolvedProviderProfile {
    let host = extract_url_host(base_url).map(str::to_ascii_lowercase);
    if host.as_deref().is_some_and(is_deepseek_host) {
        return ResolvedProviderProfile::DeepSeek;
    }
    let model_leaf = normalize_model_leaf(model);
    if model_leaf.starts_with("deepseek-") {
        return ResolvedProviderProfile::DeepSeek;
    }
    if host.as_deref().is_some_and(is_openai_host) {
        return ResolvedProviderProfile::OpenAi;
    }
    ResolvedProviderProfile::OpenAiCompatible
}

fn is_deepseek_host(host: &str) -> bool {
    host == "api.deepseek.com" || host.ends_with(".deepseek.com")
}

fn is_openai_host(host: &str) -> bool {
    host == "api.openai.com" || host.ends_with(".openai.com")
}

fn is_openrouter_host(host: &str) -> bool {
    host == "openrouter.ai" || host.ends_with(".openrouter.ai")
}

fn extract_url_host(base_url: &str) -> Option<&str> {
    let without_scheme = base_url
        .trim()
        .strip_prefix("https://")
        .or_else(|| base_url.trim().strip_prefix("http://"))
        .unwrap_or_else(|| base_url.trim());
    let authority = without_scheme.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    let host = if let Some(after_open) = host_port.strip_prefix('[') {
        let end = after_open.find(']')?;
        &host_port[..=end + 1]
    } else {
        host_port.split(':').next()?
    };
    (!host.is_empty()).then_some(host)
}

fn normalize_model_leaf(model: &str) -> String {
    let trimmed = model.trim();
    let leaf = trimmed.rsplit('/').next().unwrap_or(trimmed);
    leaf.to_ascii_lowercase()
}

fn is_openai_max_completion_tokens_model(model: &str) -> bool {
    let leaf = normalize_model_leaf(model);
    ["o1", "o3", "o4", "gpt-5"].iter().any(|prefix| {
        leaf.strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['-', '_', '.']))
    })
}

#[cfg(test)]
mod tests {
    use super::AnthropicCompatRequest;
    use super::AnthropicThinkingMode;
    use super::ChatStructuredOutputMode;
    use super::DeveloperRoleMode;
    use super::EmptyAssistantContentMode;
    use super::MaxTokensField;
    use super::OpenAiChatCompatRequest;
    use super::OpenAiResponsesCompatRequest;
    use super::ProviderProfile;
    use super::ReasoningReplayPolicy;
    use super::ResolvedAnthropicThinkingMode;
    use super::ResolvedProviderProfile;
    use super::ThinkingRequestFormat;
    use super::ValidatedChatCompatOverrides;
    use super::extract_url_host;
    use super::resolve_anthropic_compat;
    use super::resolve_openai_chat_compat;
    use super::resolve_responses_compat;
    use crate::config::ProviderConfigError;

    #[test]
    fn enforces_three_tier_resolution_precedence() {
        let no_overrides = ValidatedChatCompatOverrides::default();

        // Tier 2 (Auto heuristic): DeepSeek host -> DeepSeek profile.
        let ds_direct = resolve_openai_chat_compat(
            "https://api.deepseek.com/v1",
            "custom-alias",
            ProviderProfile::Auto,
            &no_overrides,
        );
        assert_eq!(
            ds_direct.resolved_profile,
            ResolvedProviderProfile::DeepSeek
        );
        assert_eq!(
            ds_direct.reasoning_replay,
            ReasoningReplayPolicy::RequireField
        );
        assert_eq!(ds_direct.developer_role, DeveloperRoleMode::System);
        assert_eq!(ds_direct.max_tokens_field, MaxTokensField::MaxTokens);

        // Tier 2 (Auto heuristic): DeepSeek model behind proxy -> DeepSeek profile.
        let ds_proxy = resolve_openai_chat_compat(
            "https://openrouter.ai/api/v1",
            "deepseek/deepseek-r1",
            ProviderProfile::Auto,
            &no_overrides,
        );
        assert_eq!(ds_proxy.resolved_profile, ResolvedProviderProfile::DeepSeek);
        assert_eq!(
            ds_proxy.reasoning_replay,
            ReasoningReplayPolicy::RequireField
        );

        // Tier 2 (Auto heuristic): OpenAI host + gpt-5 -> OpenAi + max_completion_tokens.
        let oai_gpt5 = resolve_openai_chat_compat(
            "https://api.openai.com/v1",
            "gpt-5-mini",
            ProviderProfile::Auto,
            &no_overrides,
        );
        assert_eq!(oai_gpt5.resolved_profile, ResolvedProviderProfile::OpenAi);
        assert_eq!(oai_gpt5.reasoning_replay, ReasoningReplayPolicy::Disabled);
        assert_eq!(oai_gpt5.developer_role, DeveloperRoleMode::Developer);
        assert_eq!(
            oai_gpt5.max_tokens_field,
            MaxTokensField::MaxCompletionTokens
        );

        // Tier 2 (Auto heuristic): OpenAI host + gpt-4o -> OpenAi + max_tokens.
        let oai_gpt4 = resolve_openai_chat_compat(
            "https://api.openai.com/v1",
            "gpt-4o",
            ProviderProfile::Auto,
            &no_overrides,
        );
        assert_eq!(oai_gpt4.max_tokens_field, MaxTokensField::MaxTokens);

        // Tier 2 (Auto fallback): Generic proxy -> OpenAiCompatible.
        let generic = resolve_openai_chat_compat(
            "http://127.0.0.1:8080/v1",
            "qwen-2.5",
            ProviderProfile::Auto,
            &no_overrides,
        );
        assert_eq!(
            generic.resolved_profile,
            ResolvedProviderProfile::OpenAiCompatible
        );
        assert_eq!(generic.reasoning_replay, ReasoningReplayPolicy::IfPresent);

        // Tier 2 (Explicit profile) overrides Auto host heuristic.
        let explicit_profile = resolve_openai_chat_compat(
            "http://127.0.0.1:8080/v1",
            "internal-model",
            ProviderProfile::DeepSeek,
            &no_overrides,
        );
        assert_eq!(
            explicit_profile.resolved_profile,
            ResolvedProviderProfile::DeepSeek
        );
        assert_eq!(
            explicit_profile.reasoning_replay,
            ReasoningReplayPolicy::RequireField
        );

        // Tier 1 (Explicit field overrides) overrides profile defaults.
        let overrides = ValidatedChatCompatOverrides::validate(OpenAiChatCompatRequest {
            reasoning_replay: Some(ReasoningReplayPolicy::IfPresent),
            reasoning_field: Some("reasoning".to_owned()),
            thinking_format: Some(ThinkingRequestFormat::EnableThinkingFlag),
            thinking_budget_field: Some("thinking_budget".to_owned()),
            max_tokens_field: Some(MaxTokensField::MaxCompletionTokens),
            developer_role: Some(DeveloperRoleMode::Developer),
            empty_assistant_tool_content: Some(EmptyAssistantContentMode::EmptyString),
            structured_output_mode: Some(ChatStructuredOutputMode::Unsupported),
            include_stream_usage: Some(false),
            replay_structured_reasoning: Some(false),
            supports_top_k: Some(true),
            supports_service_tier: Some(true),
            supports_prompt_cache_key: Some(true),
            supports_metadata: Some(true),
            supports_strict_tools: Some(true),
        })
        .expect("validate overrides");
        let overridden = resolve_openai_chat_compat(
            "https://api.deepseek.com",
            "deepseek-flash",
            ProviderProfile::DeepSeek,
            &overrides,
        );
        assert_eq!(
            overridden.reasoning_replay,
            ReasoningReplayPolicy::IfPresent
        );
        assert_eq!(
            overridden.reasoning_field_override.as_deref(),
            Some("reasoning")
        );
        assert_eq!(
            overridden.thinking_format,
            ThinkingRequestFormat::EnableThinkingFlag
        );
        assert_eq!(
            overridden.thinking_budget_field.as_deref(),
            Some("thinking_budget")
        );
        assert_eq!(
            overridden.max_tokens_field,
            MaxTokensField::MaxCompletionTokens
        );
        assert_eq!(overridden.developer_role, DeveloperRoleMode::Developer);
        assert_eq!(
            overridden.empty_assistant_tool_content,
            EmptyAssistantContentMode::EmptyString
        );
        assert_eq!(
            overridden.structured_output_mode,
            ChatStructuredOutputMode::Unsupported
        );
        assert!(!overridden.include_stream_usage);
        assert!(!overridden.replay_structured_reasoning);
        assert!(overridden.supports_top_k);
        assert!(overridden.supports_service_tier);
        assert!(overridden.supports_prompt_cache_key);
        assert!(overridden.supports_metadata);
        assert!(overridden.supports_strict_tools);
    }

    #[test]
    fn resolves_inbound_and_outbound_reasoning_fields_and_url_hosts() {
        assert_eq!(
            extract_url_host("https://api.deepseek.com:8443/v1"),
            Some("api.deepseek.com")
        );
        assert_eq!(extract_url_host("http://[::1]:8080/v1"), Some("[::1]"));

        let base = resolve_openai_chat_compat(
            "http://localhost:8000/v1",
            "local-model",
            ProviderProfile::Auto,
            &ValidatedChatCompatOverrides::default(),
        );
        assert_eq!(
            base.inbound_reasoning_fields(),
            vec!["reasoning_content", "reasoning", "reasoning_text"]
        );
        assert_eq!(base.outbound_reasoning_field(None), "reasoning_content");
        assert_eq!(
            base.outbound_reasoning_field(Some("reasoning")),
            "reasoning"
        );

        let overrides = ValidatedChatCompatOverrides::validate(OpenAiChatCompatRequest {
            reasoning_field: Some("custom_thought".to_owned()),
            ..OpenAiChatCompatRequest::default()
        })
        .expect("valid override");
        let with_override = resolve_openai_chat_compat(
            "http://localhost:8000/v1",
            "local-model",
            ProviderProfile::Auto,
            &overrides,
        );
        assert_eq!(
            with_override.inbound_reasoning_fields(),
            vec![
                "custom_thought",
                "reasoning_content",
                "reasoning",
                "reasoning_text"
            ]
        );
        assert_eq!(
            with_override.outbound_reasoning_field(Some("reasoning")),
            "custom_thought"
        );
    }

    #[test]
    fn resolves_thinking_formats_openrouter_host_and_anthropic_modes() {
        let openrouter = resolve_openai_chat_compat(
            "https://openrouter.ai/api/v1",
            "anthropic/claude-sonnet-4",
            ProviderProfile::Auto,
            &ValidatedChatCompatOverrides::default(),
        );
        assert_eq!(
            openrouter.thinking_format,
            ThinkingRequestFormat::OpenRouterReasoning
        );
        assert!(openrouter.supports_top_k);

        let ds_direct = resolve_openai_chat_compat(
            "https://api.deepseek.com/v1",
            "deepseek-flash",
            ProviderProfile::Auto,
            &ValidatedChatCompatOverrides::default(),
        );
        assert_eq!(
            ds_direct.thinking_format,
            ThinkingRequestFormat::ThinkingObject
        );
        assert!(!ds_direct.supports_top_k);

        let reserved_budget_err = ValidatedChatCompatOverrides::validate(OpenAiChatCompatRequest {
            thinking_budget_field: Some("messages".to_owned()),
            ..OpenAiChatCompatRequest::default()
        })
        .expect_err("reject reserved wire field");
        assert!(matches!(
            reserved_budget_err,
            ProviderConfigError::ReservedWireField(ref val, "chat_compat.thinking_budget_field")
                if val == "messages"
        ));

        let blank_budget_err = ValidatedChatCompatOverrides::validate(OpenAiChatCompatRequest {
            thinking_budget_field: Some("   ".to_owned()),
            ..OpenAiChatCompatRequest::default()
        })
        .expect_err("reject blank thinking_budget_field");
        assert_eq!(
            blank_budget_err,
            ProviderConfigError::BlankField("chat_compat.thinking_budget_field")
        );

        let auto_anthropic =
            resolve_anthropic_compat(AnthropicCompatRequest::default()).expect("anthropic compat");
        assert_eq!(
            auto_anthropic.resolve_thinking_mode("claude-sonnet-4-5-20250929"),
            ResolvedAnthropicThinkingMode::Budget
        );
        assert_eq!(
            auto_anthropic.resolve_thinking_mode("claude-opus-4-6"),
            ResolvedAnthropicThinkingMode::Adaptive
        );
        assert_eq!(
            auto_anthropic.resolve_thinking_mode("claude-sonnet-4-6-20260514"),
            ResolvedAnthropicThinkingMode::Adaptive
        );

        let forced_budget = resolve_anthropic_compat(AnthropicCompatRequest {
            thinking_mode: Some(AnthropicThinkingMode::Budget),
            ..AnthropicCompatRequest::default()
        })
        .expect("forced budget");
        assert_eq!(
            forced_budget.resolve_thinking_mode("claude-opus-4-6"),
            ResolvedAnthropicThinkingMode::Budget
        );
    }

    #[test]
    fn resolves_structured_output_and_mid_conversation_effort_conservatively() {
        let no_overrides = ValidatedChatCompatOverrides::default();
        assert_eq!(
            resolve_openai_chat_compat(
                "https://api.deepseek.com/v1",
                "deepseek-flash",
                ProviderProfile::Auto,
                &no_overrides,
            )
            .structured_output_mode,
            ChatStructuredOutputMode::JsonObjectOnly
        );
        assert_eq!(
            resolve_openai_chat_compat(
                "https://api.openai.com/v1",
                "gpt-5",
                ProviderProfile::Auto,
                &no_overrides,
            )
            .structured_output_mode,
            ChatStructuredOutputMode::JsonSchema
        );
        assert_eq!(
            resolve_openai_chat_compat(
                "http://127.0.0.1:8080/v1",
                "custom-model",
                ProviderProfile::Auto,
                &no_overrides,
            )
            .structured_output_mode,
            ChatStructuredOutputMode::JsonSchema
        );

        let default_anthropic =
            resolve_anthropic_compat(AnthropicCompatRequest::default()).expect("anthropic compat");
        assert!(default_anthropic.supports_structured_output);
        assert!(!default_anthropic.supports_strict_tools);
        assert!(!default_anthropic.supports_mid_conversation_effort("claude-opus-4-6"));
        assert!(!default_anthropic.supports_mid_conversation_effort("claude-sonnet-4-5-20250929"));
        assert!(default_anthropic.supports_mid_conversation_effort("claude-opus-5-0"));

        let explicit_anthropic = resolve_anthropic_compat(AnthropicCompatRequest {
            supports_structured_output: Some(false),
            supports_mid_conversation_effort: Some(true),
            supports_strict_tools: Some(true),
            ..AnthropicCompatRequest::default()
        })
        .expect("explicit anthropic");
        assert!(!explicit_anthropic.supports_structured_output);
        assert!(explicit_anthropic.supports_strict_tools);
        assert!(explicit_anthropic.supports_mid_conversation_effort("claude-opus-4-6"));

        assert!(
            !resolve_openai_chat_compat(
                "https://api.deepseek.com/v1",
                "deepseek-chat",
                ProviderProfile::Auto,
                &no_overrides,
            )
            .supports_strict_tools
        );
        assert!(
            resolve_openai_chat_compat(
                "https://api.openai.com/v1",
                "gpt-5",
                ProviderProfile::Auto,
                &no_overrides,
            )
            .supports_strict_tools
        );
        assert!(
            resolve_openai_chat_compat(
                "http://127.0.0.1:8080/v1",
                "custom-model",
                ProviderProfile::Auto,
                &no_overrides,
            )
            .supports_strict_tools
        );

        let default_responses = resolve_responses_compat(OpenAiResponsesCompatRequest::default());
        assert!(!default_responses.supports_mid_conversation_effort("gpt-5"));
        assert!(!default_responses.supports_mid_conversation_effort("o4-mini"));
        assert!(default_responses.supports_mid_conversation_effort("gpt-6-mini"));

        let explicit_responses = resolve_responses_compat(OpenAiResponsesCompatRequest {
            supports_mid_conversation_effort: Some(true),
            ..OpenAiResponsesCompatRequest::default()
        });
        assert!(explicit_responses.supports_mid_conversation_effort("gpt-5"));
    }
}
