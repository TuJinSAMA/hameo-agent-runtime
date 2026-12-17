use std::collections::BTreeMap;
use std::collections::BTreeSet;

use hameo_protocol::ToolCallId;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;

use crate::provider::LlmError;
use crate::provider::ModelProtocolFamily;

/// Message role in a vendor-neutral conversation sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    Developer,
    User,
    Assistant,
    Tool,
}

/// Identifies the provider, protocol family, and model that produced or receives a turn step.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModelIdentity {
    pub provider_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_family: Option<ModelProtocolFamily>,
    pub model: String,
}

/// Provider-native opaque reasoning continuation artifact bound strictly to its origin model.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OpaqueReasoning {
    /// Protocol-scoped format tag assigned by the host adapter for native continuation round-trips.
    pub format: String,
    /// Verbatim JSON-encoded payload preserved for exact same-model round-trip.
    pub payload_json: String,
}

/// Structured reasoning metadata separating wire observation and native continuation proofs
/// from human-readable reasoning text.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ReasoningMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire_field: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub opaque: Vec<OpaqueReasoning>,
}

impl ReasoningMeta {
    /// Returns `true` when neither an observed wire field nor opaque continuation payloads are present.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.wire_field.is_none() && self.opaque.is_empty()
    }
}

/// Policy governing historical assistant reasoning when the target model differs from origin.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CrossModelReasoningPolicy {
    /// Drops both readable reasoning text and provider-native continuation metadata on model change.
    #[default]
    Drop,
    /// Strips provider-native continuation metadata while retaining readable reasoning text.
    ReadableTextOnly,
}

/// Addressable external or redacted artifact reference instead of full inline payloads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceRef {
    pub digest: String,
    pub locator: String,
    pub media_type: String,
    pub redacted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_len: Option<u64>,
}

impl EvidenceRef {
    /// Formats a deterministic text summary referencing this external or redacted artifact.
    #[must_use]
    pub fn to_placeholder_text(&self) -> String {
        match self.byte_len {
            Some(bytes) => format!(
                "[evidence:{} {} digest={} bytes={} redacted={}]",
                self.media_type, self.locator, self.digest, bytes, self.redacted
            ),
            None => format!(
                "[evidence:{} {} digest={} redacted={}]",
                self.media_type, self.locator, self.digest, self.redacted
            ),
        }
    }
}

/// Multimodal content item within a settled tool result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolResultPart {
    Text { text: String },
    ImageBase64 { media_type: String, data: String },
    ImageUrl { url: String },
    Evidence(EvidenceRef),
}

impl ToolResultPart {
    /// Constructs a plain-text tool result part.
    #[must_use]
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    /// Constructs a base64-encoded image tool result part.
    #[must_use]
    pub fn image_base64(media_type: impl Into<String>, data: impl Into<String>) -> Self {
        Self::ImageBase64 {
            media_type: media_type.into(),
            data: data.into(),
        }
    }

    /// Constructs a URL-referenced image tool result part.
    #[must_use]
    pub fn image_url(url: impl Into<String>) -> Self {
        Self::ImageUrl { url: url.into() }
    }

    /// Constructs an addressable [`EvidenceRef`] pointer part.
    #[must_use]
    pub const fn evidence(evidence: EvidenceRef) -> Self {
        Self::Evidence(evidence)
    }

    /// Returns `true` when this part carries an inline or URL image.
    #[must_use]
    pub const fn is_image(&self) -> bool {
        matches!(self, Self::ImageBase64 { .. } | Self::ImageUrl { .. })
    }

    /// Renders a textual fallback representation for text-only wire dialects.
    #[must_use]
    pub fn render_text_fallback(&self) -> String {
        match self {
            Self::Text { text } => text.clone(),
            Self::Evidence(ev) => ev.to_placeholder_text(),
            Self::ImageBase64 { media_type, .. } => format!("[image:{media_type}]"),
            Self::ImageUrl { url } => format!("[image_url:{url}]"),
        }
    }
}

/// Splits `parts` into the canonical `(content, parts)` representation shared by
/// `ContentPart::ToolResult` and `SessionEventPayload::ToolSettled`.
///
/// Single plain-text results store text exclusively in `content` (`parts` empty) to preserve
/// compact v1 JSONL serialization and avoid duplicating large strings; multi-part or
/// multimodal results keep `content` empty and retain all entries in `parts`.
#[must_use]
pub fn split_tool_result_parts(mut parts: Vec<ToolResultPart>) -> (String, Vec<ToolResultPart>) {
    if parts.len() == 1
        && matches!(&parts[0], ToolResultPart::Text { .. })
        && let Some(ToolResultPart::Text { text }) = parts.pop()
    {
        return (text, Vec::new());
    }
    (String::new(), parts)
}

/// Materializes an ordered [`Vec<ToolResultPart>`] from legacy `content` and structured `parts`.
#[must_use]
pub fn resolve_tool_result_parts(content: &str, parts: &[ToolResultPart]) -> Vec<ToolResultPart> {
    if !parts.is_empty() {
        let mut resolved = Vec::with_capacity(parts.len() + usize::from(!content.is_empty()));
        if !content.is_empty() {
            resolved.push(ToolResultPart::text(content));
        }
        resolved.extend(parts.iter().cloned());
        return resolved;
    }
    if content.is_empty() {
        Vec::new()
    } else {
        vec![ToolResultPart::text(content)]
    }
}

/// Renders canonical `(content, parts)` into a plain text representation for text-only dialects.
#[must_use]
pub fn render_tool_result_plain_text(content: &str, parts: &[ToolResultPart]) -> String {
    if parts.is_empty() {
        return content.to_owned();
    }
    resolve_tool_result_parts(content, parts)
        .iter()
        .map(ToolResultPart::render_text_fallback)
        .collect::<Vec<String>>()
        .join("\n")
}

/// Structured content element inside a model message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContentPart {
    Text {
        text: String,
    },
    Reasoning {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        meta: Option<ReasoningMeta>,
    },
    ToolCall {
        call_id: ToolCallId,
        name: String,
        arguments_json: String,
    },
    ToolResult {
        call_id: ToolCallId,
        #[serde(default)]
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        parts: Vec<ToolResultPart>,
        is_error: bool,
    },
    Evidence(EvidenceRef),
    EffortChange {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous: Option<ReasoningEffort>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<ReasoningEffort>,
    },
}

impl ContentPart {
    /// Constructs a plain-text reasoning part without wire metadata.
    #[must_use]
    pub fn reasoning(text: impl Into<String>) -> Self {
        Self::Reasoning {
            text: text.into(),
            meta: None,
        }
    }

    /// Constructs a plain-text tool result part.
    #[must_use]
    pub fn tool_result_text(
        call_id: ToolCallId,
        content: impl Into<String>,
        is_error: bool,
    ) -> Self {
        Self::ToolResult {
            call_id,
            content: content.into(),
            parts: Vec::new(),
            is_error,
        }
    }

    /// Constructs a multimodal or multi-part tool result in canonical `(content, parts)` form.
    #[must_use]
    pub fn tool_result_parts(
        call_id: ToolCallId,
        parts: Vec<ToolResultPart>,
        is_error: bool,
    ) -> Self {
        let (content, parts) = split_tool_result_parts(parts);
        Self::ToolResult {
            call_id,
            content,
            parts,
            is_error,
        }
    }
}

/// Borrowed view of a [`ContentPart::ToolCall`] inside a [`Message`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolCallPart<'a> {
    pub call_id: &'a ToolCallId,
    pub name: &'a str,
    pub arguments_json: &'a str,
}

/// Vendor-neutral conversation message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub parts: Vec<ContentPart>,
}

impl Message {
    /// Creates a single-part plain text message.
    #[must_use]
    pub fn text(role: Role, text: impl Into<String>) -> Self {
        Self {
            role,
            parts: vec![ContentPart::Text { text: text.into() }],
        }
    }

    /// Creates a mid-conversation reasoning-effort transition control message.
    #[must_use]
    pub fn effort_change(
        previous: Option<ReasoningEffort>,
        effort: Option<ReasoningEffort>,
    ) -> Self {
        Self {
            role: Role::System,
            parts: vec![ContentPart::EffortChange { previous, effort }],
        }
    }

    /// Extracts `(previous, effort)` when this message is a standalone effort transition marker.
    #[must_use]
    pub fn as_effort_change(&self) -> Option<(Option<&ReasoningEffort>, Option<&ReasoningEffort>)> {
        if self.role != Role::System || self.parts.len() != 1 {
            return None;
        }
        match &self.parts[0] {
            ContentPart::EffortChange { previous, effort } => {
                Some((previous.as_ref(), effort.as_ref()))
            }
            _ => None,
        }
    }

    /// Returns borrowed views of every [`ContentPart::ToolCall`] contained in this message.
    #[must_use]
    pub fn tool_calls(&self) -> Vec<ToolCallPart<'_>> {
        self.parts
            .iter()
            .filter_map(|part| match part {
                ContentPart::ToolCall {
                    call_id,
                    name,
                    arguments_json,
                } => Some(ToolCallPart {
                    call_id,
                    name: name.as_str(),
                    arguments_json: arguments_json.as_str(),
                }),
                _ => None,
            })
            .collect()
    }

    /// Returns `true` when this message contains at least one tool call.
    #[must_use]
    pub fn has_tool_calls(&self) -> bool {
        self.parts
            .iter()
            .any(|part| matches!(part, ContentPart::ToolCall { .. }))
    }
}

/// JSON-schema-backed tool declaration advertised to a model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
    pub parameters_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
}

/// Token consumption accounting reported by a model provider.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
}

impl TokenUsage {
    /// Returns the sum of input and output tokens using saturating arithmetic.
    #[must_use]
    pub const fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    /// Accumulates another usage sample into `self` using saturating arithmetic.
    pub fn accumulate(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cached_input_tokens = match (self.cached_input_tokens, other.cached_input_tokens) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
    }
}

/// Reason a model generation stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    Stop,
    ToolCalls,
    Length,
    ContentFilter,
    Cancelled,
    Error,
}

/// Wire body top-level fields controlled exclusively by the runtime and adapters.
pub const PROTECTED_WIRE_BODY_FIELDS: &[&str] = &[
    "model",
    "messages",
    "input",
    "system",
    "tools",
    "stream",
    "stream_options",
];

/// HTTP header names reserved for endpoint authentication or transport framing.
pub const FORBIDDEN_CALL_EXTENSION_HEADERS: &[&str] = &[
    "authorization",
    "x-api-key",
    "api-key",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "content-type",
    "accept",
    "host",
    "content-length",
    "transfer-encoding",
];

macro_rules! impl_open_string_enum {
    ($ty:ident, [ $( $variant:ident => $wire:literal ),+ $(,)? ]) => {
        impl $ty {
            /// Returns the canonical wire representation of this option value.
            #[must_use]
            pub fn as_str(&self) -> &str {
                match self {
                    $( Self::$variant => $wire, )+
                    Self::Custom(other) => other.as_str(),
                }
            }
        }

        impl Serialize for $ty {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                serializer.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                let raw = String::deserialize(deserializer)?;
                Ok(match raw.as_str() {
                    $( $wire => Self::$variant, )+
                    _ => Self::Custom(raw),
                })
            }
        }
    };
}

/// Recursively merges JSON object `overlay` keys into `target`.
///
/// When both `target[key]` and `overlay[key]` are JSON objects, nested fields are
/// merged recursively; otherwise the `overlay` value replaces the existing value.
pub fn deep_merge_json_object(target: &mut Map<String, Value>, overlay: &Map<String, Value>) {
    for (key, value) in overlay {
        merge_json_entry(target, key, value);
    }
}

fn merge_json_entry(target: &mut Map<String, Value>, key: &str, value: &Value) {
    if let Value::Object(overlay_obj) = value
        && let Some(Value::Object(target_obj)) = target.get_mut(key)
    {
        deep_merge_json_object(target_obj, overlay_obj);
        return;
    }
    target.insert(key.to_owned(), value.clone());
}

/// Portable sampling and decoding options for a model invocation.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SamplingOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stop_sequences: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence_penalty: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frequency_penalty: Option<f32>,
}

impl SamplingOptions {
    /// Returns `true` when no sampling overrides are populated.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.temperature.is_none()
            && self.top_p.is_none()
            && self.top_k.is_none()
            && self.seed.is_none()
            && self.stop_sequences.is_empty()
            && self.presence_penalty.is_none()
            && self.frequency_penalty.is_none()
    }

    fn merge(&self, overlay: &Self) -> Self {
        Self {
            temperature: overlay.temperature.or(self.temperature),
            top_p: overlay.top_p.or(self.top_p),
            top_k: overlay.top_k.or(self.top_k),
            seed: overlay.seed.or(self.seed),
            stop_sequences: if overlay.stop_sequences.is_empty() {
                self.stop_sequences.clone()
            } else {
                overlay.stop_sequences.clone()
            },
            presence_penalty: overlay.presence_penalty.or(self.presence_penalty),
            frequency_penalty: overlay.frequency_penalty.or(self.frequency_penalty),
        }
    }

    fn validate(&self) -> Result<(), LlmError> {
        validate_finite_range("sampling.temperature", self.temperature, 0.0, 2.0)?;
        validate_finite_range("sampling.top_p", self.top_p, 0.0, 1.0)?;
        if self.top_k == Some(0) {
            return Err(LlmError::InvalidRequest(
                "sampling.top_k must be >= 1 when set".to_owned(),
            ));
        }
        if self.stop_sequences.iter().any(String::is_empty) {
            return Err(LlmError::InvalidRequest(
                "sampling.stop_sequences cannot contain empty strings".to_owned(),
            ));
        }
        validate_finite_range(
            "sampling.presence_penalty",
            self.presence_penalty,
            -2.0,
            2.0,
        )?;
        validate_finite_range(
            "sampling.frequency_penalty",
            self.frequency_penalty,
            -2.0,
            2.0,
        )?;
        Ok(())
    }
}

fn validate_finite_range(
    field: &str,
    value: Option<f32>,
    min: f32,
    max: f32,
) -> Result<(), LlmError> {
    if let Some(v) = value
        && (!v.is_finite() || v < min || v > max)
    {
        return Err(LlmError::InvalidRequest(format!(
            "{field} must be finite and within [{min}, {max}], got {v}"
        )));
    }
    Ok(())
}

/// Requested reasoning effort level across protocols.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
    Custom(String),
}

impl_open_string_enum!(
    ReasoningEffort,
    [
        None => "none",
        Minimal => "minimal",
        Low => "low",
        Medium => "medium",
        High => "high",
        XHigh => "xhigh",
        Max => "max",
    ]
);

/// Requested reasoning summary verbosity.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ReasoningSummaryMode {
    Auto,
    Concise,
    Detailed,
    Off,
    Custom(String),
}

impl_open_string_enum!(
    ReasoningSummaryMode,
    [
        Auto => "auto",
        Concise => "concise",
        Detailed => "detailed",
        Off => "off",
    ]
);

/// Vendor-neutral reasoning / thinking controls attached to a model call.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<ReasoningSummaryMode>,
}

impl ReasoningConfig {
    /// Returns `true` when no reasoning preferences are set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.enabled.is_none()
            && self.effort.is_none()
            && self.budget_tokens.is_none()
            && self.summary.is_none()
    }

    fn merge(&self, overlay: &Self) -> Self {
        if overlay.enabled == Some(false)
            && overlay.effort.is_none()
            && overlay.budget_tokens.is_none()
            && overlay.summary.is_none()
        {
            return Self {
                enabled: Some(false),
                effort: None,
                budget_tokens: None,
                summary: None,
            };
        }

        let overlay_requests_reasoning = overlay.budget_tokens.is_some()
            || matches!(
                overlay.effort.as_ref(),
                Some(effort) if *effort != ReasoningEffort::None
            );
        let enabled = match overlay.enabled {
            Some(v) => Some(v),
            None if self.enabled == Some(false) && overlay_requests_reasoning => None,
            None => self.enabled,
        };

        Self {
            enabled,
            effort: overlay.effort.clone().or_else(|| self.effort.clone()),
            budget_tokens: overlay.budget_tokens.or(self.budget_tokens),
            summary: overlay.summary.clone().or_else(|| self.summary.clone()),
        }
    }

    fn validate(&self) -> Result<(), LlmError> {
        if let Some(ReasoningEffort::Custom(raw)) = &self.effort
            && raw.trim().is_empty()
        {
            return Err(LlmError::InvalidRequest(
                "reasoning.effort custom value cannot be blank".to_owned(),
            ));
        }
        if let Some(ReasoningSummaryMode::Custom(raw)) = &self.summary
            && raw.trim().is_empty()
        {
            return Err(LlmError::InvalidRequest(
                "reasoning.summary custom value cannot be blank".to_owned(),
            ));
        }
        if self.enabled == Some(false) {
            if self.budget_tokens.is_some() {
                return Err(LlmError::InvalidRequest(
                    "reasoning.budget_tokens cannot be set when reasoning.enabled is false"
                        .to_owned(),
                ));
            }
            if matches!(
                self.effort.as_ref(),
                Some(effort) if *effort != ReasoningEffort::None
            ) {
                return Err(LlmError::InvalidRequest(
                    "reasoning.effort must be unset or 'none' when reasoning.enabled is false"
                        .to_owned(),
                ));
            }
        }
        if self.effort == Some(ReasoningEffort::None) {
            if self.enabled == Some(true) {
                return Err(LlmError::InvalidRequest(
                    "reasoning.effort cannot be 'none' when reasoning.enabled is true".to_owned(),
                ));
            }
            if self.budget_tokens.is_some() {
                return Err(LlmError::InvalidRequest(
                    "reasoning.budget_tokens cannot be set when reasoning.effort is 'none'"
                        .to_owned(),
                ));
            }
        }
        if self.budget_tokens == Some(0) {
            return Err(LlmError::InvalidRequest(
                "reasoning.budget_tokens must be greater than zero".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Controls how the model chooses among advertised tools.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ToolChoice {
    Auto,
    None,
    Required,
    Named { name: String },
}

/// Tool invocation controls attached to a model call.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<ToolChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel_tool_calls: Option<bool>,
}

impl ToolCallOptions {
    /// Returns `true` when no tool-call overrides are set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.choice.is_none() && self.parallel_tool_calls.is_none()
    }

    fn merge(&self, overlay: &Self) -> Self {
        Self {
            choice: overlay.choice.clone().or_else(|| self.choice.clone()),
            parallel_tool_calls: overlay.parallel_tool_calls.or(self.parallel_tool_calls),
        }
    }

    fn validate(&self) -> Result<(), LlmError> {
        if let Some(ToolChoice::Named { name }) = &self.choice
            && name.trim().is_empty()
        {
            return Err(LlmError::InvalidRequest(
                "tools.choice named tool name cannot be blank".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Prompt cache retention hint for supporting protocols.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum CacheRetention {
    None,
    Short,
    Long,
    Custom(String),
}

impl_open_string_enum!(
    CacheRetention,
    [
        None => "none",
        Short => "short",
        Long => "long",
    ]
);

/// Service tier preference for supporting protocols.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ServiceTier {
    Auto,
    Default,
    Flex,
    Priority,
    Custom(String),
}

impl_open_string_enum!(
    ServiceTier,
    [
        Auto => "auto",
        Default => "default",
        Flex => "flex",
        Priority => "priority",
    ]
);

/// Operational request hints for prompt caching, service tiers, and metadata.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestHints {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<CacheRetention>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<ServiceTier>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

impl RequestHints {
    /// Returns `true` when no request hints are set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.prompt_cache_key.is_none()
            && self.cache_retention.is_none()
            && self.service_tier.is_none()
            && self.metadata.is_empty()
    }

    fn merge(&self, overlay: &Self) -> Self {
        let mut metadata = self.metadata.clone();
        for (k, v) in &overlay.metadata {
            metadata.insert(k.clone(), v.clone());
        }
        Self {
            prompt_cache_key: overlay
                .prompt_cache_key
                .clone()
                .or_else(|| self.prompt_cache_key.clone()),
            cache_retention: overlay
                .cache_retention
                .clone()
                .or_else(|| self.cache_retention.clone()),
            service_tier: overlay
                .service_tier
                .clone()
                .or_else(|| self.service_tier.clone()),
            metadata,
        }
    }

    fn validate(&self) -> Result<(), LlmError> {
        if let Some(key) = &self.prompt_cache_key
            && key.trim().is_empty()
        {
            return Err(LlmError::InvalidRequest(
                "hints.prompt_cache_key cannot be blank".to_owned(),
            ));
        }
        if let Some(CacheRetention::Custom(raw)) = &self.cache_retention
            && raw.trim().is_empty()
        {
            return Err(LlmError::InvalidRequest(
                "hints.cache_retention custom value cannot be blank".to_owned(),
            ));
        }
        if let Some(ServiceTier::Custom(raw)) = &self.service_tier
            && raw.trim().is_empty()
        {
            return Err(LlmError::InvalidRequest(
                "hints.service_tier custom value cannot be blank".to_owned(),
            ));
        }
        if let Some(blank_key) = self.metadata.keys().find(|k| k.trim().is_empty()) {
            return Err(LlmError::InvalidRequest(format!(
                "hints.metadata key '{blank_key}' cannot be blank"
            )));
        }
        Ok(())
    }
}

/// Guarded endpoint/wire extension payload and per-call HTTP headers.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProviderExtensions {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_body: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_headers: BTreeMap<String, String>,
}

impl ProviderExtensions {
    /// Returns `true` when no custom body fields or headers are attached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.extra_body.is_empty() && self.extra_headers.is_empty()
    }

    fn merge(&self, overlay: &Self) -> Self {
        let mut extra_body = Map::new();
        for (k, v) in &self.extra_body {
            extra_body.insert(k.clone(), v.clone());
        }
        for (k, v) in &overlay.extra_body {
            merge_json_entry(&mut extra_body, k, v);
        }

        let mut extra_headers = self.extra_headers.clone();
        for (k, v) in &overlay.extra_headers {
            let lower = k.to_ascii_lowercase();
            extra_headers.retain(|existing_k, _| existing_k.to_ascii_lowercase() != lower);
            extra_headers.insert(k.clone(), v.clone());
        }

        Self {
            extra_body: extra_body.into_iter().collect(),
            extra_headers,
        }
    }

    fn validate(&self) -> Result<(), LlmError> {
        for key in self.extra_body.keys() {
            let trimmed = key.trim();
            if trimmed.is_empty() {
                return Err(LlmError::InvalidRequest(
                    "extensions.extra_body key cannot be blank".to_owned(),
                ));
            }
            let lower = trimmed.to_ascii_lowercase();
            if PROTECTED_WIRE_BODY_FIELDS.contains(&lower.as_str()) {
                return Err(LlmError::InvalidRequest(format!(
                    "extensions.extra_body cannot override protected wire field '{key}'"
                )));
            }
        }
        for (name, value) in &self.extra_headers {
            validate_header_entry(name, value, FORBIDDEN_CALL_EXTENSION_HEADERS)?;
        }
        Ok(())
    }
}

fn validate_header_entry(
    name: &str,
    value: &str,
    forbidden_lowercase: &[&str],
) -> Result<(), LlmError> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed != name
        || name.contains(':')
        || name.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(LlmError::InvalidRequest(format!(
            "invalid HTTP header name '{name}'"
        )));
    }
    if value.chars().any(|c| c == '\r' || c == '\n' || c == '\0') {
        return Err(LlmError::InvalidRequest(format!(
            "HTTP header '{name}' contains disallowed control characters"
        )));
    }
    let lower = trimmed.to_ascii_lowercase();
    if forbidden_lowercase.contains(&lower.as_str()) {
        return Err(LlmError::InvalidRequest(format!(
            "HTTP header '{name}' is reserved and cannot be supplied via extensions"
        )));
    }
    Ok(())
}

const UNSUPPORTED_STRICT_SCHEMA_KEYS: &[&str] = &[
    "$ref",
    "$defs",
    "definitions",
    "allOf",
    "oneOf",
    "patternProperties",
    "dependentSchemas",
    "dependencies",
    "unevaluatedProperties",
    "propertyNames",
    "contains",
    "prefixItems",
    "not",
    "if",
    "then",
    "else",
];

/// Output formatting constraint requested from the model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum OutputFormat {
    Text,
    JsonObject,
    JsonSchema(JsonSchemaOutputSpec),
}

/// JSON-schema structured output specification.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JsonSchemaOutputSpec {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub normalize_for_strict: bool,
}

impl JsonSchemaOutputSpec {
    fn validate(&self) -> Result<(), LlmError> {
        let valid_name = !self.name.is_empty()
            && self.name.len() <= 64
            && self
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if !valid_name {
            return Err(LlmError::InvalidRequest(format!(
                "output_format.name '{}' must match ^[A-Za-z0-9_-]{{1,64}}$",
                self.name
            )));
        }
        if let Some(desc) = &self.description
            && desc.trim().is_empty()
        {
            return Err(LlmError::InvalidRequest(
                "output_format.description cannot be blank".to_owned(),
            ));
        }
        if !self.schema.is_object() {
            return Err(LlmError::InvalidRequest(
                "output_format.schema must be a JSON object".to_owned(),
            ));
        }
        if self.normalize_for_strict {
            let _ = normalize_strict_json_schema(&self.schema)?;
        }
        Ok(())
    }
}

/// Validates and normalizes `schema` for strict constrained-decoding compatibility.
///
/// Enforces an object root schema, rejects unsupported composition/reference keywords,
/// ensures every object node sets `additionalProperties: false` and lists all properties in
/// `required`, and converts non-required properties into nullable `anyOf` unions.
///
/// # Errors
/// Returns [`LlmError::InvalidRequest`] if `schema` violates strict subset constraints.
pub fn normalize_strict_json_schema(schema: &Value) -> Result<Value, LlmError> {
    let mut normalized = schema.clone();
    let Some(root_obj) = normalized.as_object_mut() else {
        return Err(LlmError::InvalidRequest(
            "strict JSON schema root must be a JSON object".to_owned(),
        ));
    };
    if root_obj.get("type").and_then(Value::as_str) != Some("object") {
        return Err(LlmError::InvalidRequest(
            "strict JSON schema root must declare \"type\": \"object\"".to_owned(),
        ));
    }
    normalize_strict_node(root_obj)?;
    Ok(normalized)
}

fn normalize_strict_value(value: &mut Value) -> Result<(), LlmError> {
    let Some(obj) = value.as_object_mut() else {
        return Err(LlmError::InvalidRequest(
            "strict JSON schema rejects boolean or non-object schemas".to_owned(),
        ));
    };
    normalize_strict_node(obj)
}

fn normalize_strict_node(node: &mut Map<String, Value>) -> Result<(), LlmError> {
    for forbidden in UNSUPPORTED_STRICT_SCHEMA_KEYS {
        if node.contains_key(*forbidden) {
            return Err(LlmError::InvalidRequest(format!(
                "strict JSON schema does not support keyword '{forbidden}'"
            )));
        }
    }
    if !node.contains_key("type") && !node.contains_key("anyOf") && !node.contains_key("enum") {
        return Err(LlmError::InvalidRequest(
            "strict JSON schema node must declare 'type', 'anyOf', or 'enum'".to_owned(),
        ));
    }

    if let Some(any_of_val) = node.get_mut("anyOf") {
        let Some(variants) = any_of_val.as_array_mut() else {
            return Err(LlmError::InvalidRequest(
                "strict JSON schema 'anyOf' must be an array".to_owned(),
            ));
        };
        if variants.is_empty() {
            return Err(LlmError::InvalidRequest(
                "strict JSON schema 'anyOf' must not be empty".to_owned(),
            ));
        }
        for variant in variants {
            normalize_strict_value(variant)?;
        }
    }

    if let Some(items_val) = node.get_mut("items") {
        if items_val.is_array() {
            return Err(LlmError::InvalidRequest(
                "strict JSON schema does not support tuple 'items' arrays".to_owned(),
            ));
        }
        normalize_strict_value(items_val)?;
    }

    let is_object_type = match node.get("type") {
        Some(Value::String(ty)) => ty == "object",
        Some(Value::Array(arr)) => arr.iter().any(|item| item.as_str() == Some("object")),
        _ => false,
    };
    if node.contains_key("properties") && !is_object_type {
        return Err(LlmError::InvalidRequest(
            "strict JSON schema 'properties' requires \"type\": \"object\"".to_owned(),
        ));
    }
    if !is_object_type {
        return Ok(());
    }

    if let Some(ap) = node.get("additionalProperties")
        && *ap != Value::Bool(false)
    {
        return Err(LlmError::InvalidRequest(
            "strict JSON schema requires additionalProperties to be false when specified"
                .to_owned(),
        ));
    }
    node.insert("additionalProperties".to_owned(), Value::Bool(false));

    let orig_required = extract_required_set(node.get("required"))?;
    let all_keys = normalize_object_properties(node, &orig_required)?;
    let required_array: Vec<Value> = all_keys.into_iter().map(Value::String).collect();
    node.insert("required".to_owned(), Value::Array(required_array));
    Ok(())
}

fn extract_required_set(required: Option<&Value>) -> Result<BTreeSet<String>, LlmError> {
    let mut set = BTreeSet::new();
    let Some(req_val) = required else {
        return Ok(set);
    };
    let Some(arr) = req_val.as_array() else {
        return Err(LlmError::InvalidRequest(
            "strict JSON schema 'required' must be an array of strings".to_owned(),
        ));
    };
    for item in arr {
        let Some(name) = item.as_str() else {
            return Err(LlmError::InvalidRequest(
                "strict JSON schema 'required' entries must be strings".to_owned(),
            ));
        };
        set.insert(name.to_owned());
    }
    Ok(set)
}

fn normalize_object_properties(
    node: &mut Map<String, Value>,
    orig_required: &BTreeSet<String>,
) -> Result<Vec<String>, LlmError> {
    if !node.contains_key("properties") {
        if !orig_required.is_empty() {
            return Err(LlmError::InvalidRequest(
                "strict JSON schema 'required' references missing 'properties'".to_owned(),
            ));
        }
        node.insert("properties".to_owned(), Value::Object(Map::new()));
        return Ok(Vec::new());
    }

    let Some(props_val) = node.get_mut("properties") else {
        return Ok(Vec::new());
    };
    let Some(props) = props_val.as_object_mut() else {
        return Err(LlmError::InvalidRequest(
            "strict JSON schema 'properties' must be an object".to_owned(),
        ));
    };
    for req_name in orig_required {
        if !props.contains_key(req_name) {
            return Err(LlmError::InvalidRequest(format!(
                "strict JSON schema 'required' references unknown property '{req_name}'"
            )));
        }
    }

    let mut all_keys = Vec::with_capacity(props.len());
    for (name, prop_schema) in props.iter_mut() {
        normalize_strict_value(prop_schema)?;
        if !orig_required.contains(name) && !schema_allows_null(prop_schema) {
            let inner = prop_schema.clone();
            *prop_schema = json!({ "anyOf": [inner, { "type": "null" }] });
        }
        all_keys.push(name.clone());
    }
    Ok(all_keys)
}

fn schema_allows_null(schema: &Value) -> bool {
    let Some(obj) = schema.as_object() else {
        return false;
    };
    if let Some(ty) = obj.get("type") {
        if ty.as_str() == Some("null") {
            return true;
        }
        if ty
            .as_array()
            .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("null")))
        {
            return true;
        }
    }
    if obj.get("const").is_some_and(Value::is_null) {
        return true;
    }
    if obj
        .get("enum")
        .and_then(Value::as_array)
        .is_some_and(|arr| arr.iter().any(Value::is_null))
    {
        return true;
    }
    obj.get("anyOf")
        .and_then(Value::as_array)
        .is_some_and(|variants| variants.iter().any(schema_allows_null))
}

const fn default_true() -> bool {
    true
}

/// Server-side thread/response continuation strategy for supporting protocols.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContinuationMode {
    /// Always send canonical full message history statelessly.
    #[default]
    Stateless,
    /// Automatically track server response baselines per `(scope_key, model)` and send deltas.
    AutoChain,
    /// Resume from an explicit upstream response identifier.
    ResumeFrom { response_id: String },
    /// Attach an explicit upstream conversation/thread identifier.
    Conversation { conversation_id: String },
}

/// Request-level configuration for server-side conversation continuation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContinuationConfig {
    #[serde(default)]
    pub mode: ContinuationMode,
    #[serde(default = "default_true")]
    pub fallback_to_full: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_key: Option<String>,
}

impl Default for ContinuationConfig {
    fn default() -> Self {
        Self {
            mode: ContinuationMode::Stateless,
            fallback_to_full: true,
            scope_key: None,
        }
    }
}

impl ContinuationConfig {
    /// Validates identifiers and scope keys on this continuation configuration.
    pub fn validate(&self) -> Result<(), LlmError> {
        match &self.mode {
            ContinuationMode::Stateless | ContinuationMode::AutoChain => {}
            ContinuationMode::ResumeFrom { response_id } => {
                if response_id.trim().is_empty() {
                    return Err(LlmError::InvalidRequest(
                        "continuation.response_id cannot be blank".to_owned(),
                    ));
                }
            }
            ContinuationMode::Conversation { conversation_id } => {
                if conversation_id.trim().is_empty() {
                    return Err(LlmError::InvalidRequest(
                        "continuation.conversation_id cannot be blank".to_owned(),
                    ));
                }
            }
        }
        if let Some(scope_key) = &self.scope_key
            && scope_key.trim().is_empty()
        {
            return Err(LlmError::InvalidRequest(
                "continuation.scope_key cannot be blank".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Extensible, vendor-neutral request options carried through resolution and auditing.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelCallOptions {
    #[serde(default, skip_serializing_if = "SamplingOptions::is_empty")]
    pub sampling: SamplingOptions,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningConfig>,
    #[serde(default, skip_serializing_if = "ToolCallOptions::is_empty")]
    pub tools: ToolCallOptions,
    #[serde(default, skip_serializing_if = "RequestHints::is_empty")]
    pub hints: RequestHints,
    #[serde(default, skip_serializing_if = "ProviderExtensions::is_empty")]
    pub extensions: ProviderExtensions,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_format: Option<OutputFormat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation: Option<ContinuationConfig>,
}

impl ModelCallOptions {
    /// Returns `true` when all nested option groups are empty/unset.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sampling.is_empty()
            && self
                .reasoning
                .as_ref()
                .is_none_or(ReasoningConfig::is_empty)
            && self.tools.is_empty()
            && self.hints.is_empty()
            && self.extensions.is_empty()
            && self.output_format.is_none()
            && self.continuation.is_none()
    }

    /// Merges `overlay` onto `self`, preferring `overlay` and recursively merging object maps.
    #[must_use]
    pub fn merge(&self, overlay: &Self) -> Self {
        let reasoning = match (&self.reasoning, &overlay.reasoning) {
            (Some(base), Some(over)) => {
                let merged = base.merge(over);
                if merged.is_empty() {
                    None
                } else {
                    Some(merged)
                }
            }
            (None, Some(over)) => {
                if over.is_empty() {
                    None
                } else {
                    Some(over.clone())
                }
            }
            (Some(base), None) => {
                if base.is_empty() {
                    None
                } else {
                    Some(base.clone())
                }
            }
            (None, None) => None,
        };

        Self {
            sampling: self.sampling.merge(&overlay.sampling),
            reasoning,
            tools: self.tools.merge(&overlay.tools),
            hints: self.hints.merge(&overlay.hints),
            extensions: self.extensions.merge(&overlay.extensions),
            output_format: overlay
                .output_format
                .clone()
                .or_else(|| self.output_format.clone()),
            continuation: overlay
                .continuation
                .clone()
                .or_else(|| self.continuation.clone()),
        }
    }

    /// Validates all portable numeric bounds, custom strings, and protected extension boundaries.
    pub fn validate_portable(&self) -> Result<(), LlmError> {
        self.sampling.validate()?;
        if let Some(reasoning) = &self.reasoning {
            reasoning.validate()?;
        }
        self.tools.validate()?;
        self.hints.validate()?;
        self.extensions.validate()?;
        if let Some(OutputFormat::JsonSchema(spec)) = &self.output_format {
            spec.validate()?;
        }
        if let Some(continuation) = &self.continuation {
            continuation.validate()?;
        }
        Ok(())
    }
}

/// Unvalidated caller proposal for a model call before provider resolution.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelCallRequest {
    #[serde(default)]
    pub provider_id: String,
    #[serde(default)]
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "ModelCallOptions::is_empty")]
    pub options: ModelCallOptions,
}

impl ModelCallRequest {
    /// Creates a minimal call request targeting `model` on the provider's configured default ID.
    #[must_use]
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            provider_id: String::new(),
            model: model.into(),
            max_output_tokens: None,
            options: ModelCallOptions::default(),
        }
    }

    /// Creates a call request pinned to explicit `provider_id` and `model`.
    #[must_use]
    pub fn for_provider(provider_id: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            provider_id: provider_id.into(),
            model: model.into(),
            max_output_tokens: None,
            options: ModelCallOptions::default(),
        }
    }

    /// Overrides the provider identifier on the request.
    #[must_use]
    pub fn with_provider_id(mut self, provider_id: impl Into<String>) -> Self {
        self.provider_id = provider_id.into();
        self
    }

    /// Sets `max_output_tokens`.
    #[must_use]
    pub fn with_max_output_tokens(mut self, max_output_tokens: u32) -> Self {
        self.max_output_tokens = Some(max_output_tokens);
        self
    }

    /// Sets sampling temperature.
    #[must_use]
    pub fn with_temperature(mut self, temperature: f32) -> Self {
        self.options.sampling.temperature = Some(temperature);
        self
    }

    /// Sets nucleus sampling probability `top_p`.
    #[must_use]
    pub fn with_top_p(mut self, top_p: f32) -> Self {
        self.options.sampling.top_p = Some(top_p);
        self
    }

    /// Sets `top_k` sampling cut-off.
    #[must_use]
    pub fn with_top_k(mut self, top_k: u32) -> Self {
        self.options.sampling.top_k = Some(top_k);
        self
    }

    /// Sets deterministic PRNG seed when supported.
    #[must_use]
    pub fn with_seed(mut self, seed: u64) -> Self {
        self.options.sampling.seed = Some(seed);
        self
    }

    /// Sets explicit stop sequences.
    #[must_use]
    pub fn with_stop_sequences(mut self, stop_sequences: Vec<String>) -> Self {
        self.options.sampling.stop_sequences = stop_sequences;
        self
    }

    /// Sets reasoning / thinking controls.
    #[must_use]
    pub fn with_reasoning(mut self, reasoning: ReasoningConfig) -> Self {
        self.options.reasoning = Some(reasoning);
        self
    }

    /// Sets tool choice mode.
    #[must_use]
    pub fn with_tool_choice(mut self, choice: ToolChoice) -> Self {
        self.options.tools.choice = Some(choice);
        self
    }

    /// Sets parallel tool calling preference.
    #[must_use]
    pub fn with_parallel_tool_calls(mut self, parallel: bool) -> Self {
        self.options.tools.parallel_tool_calls = Some(parallel);
        self
    }

    /// Sets prompt cache key hint.
    #[must_use]
    pub fn with_prompt_cache_key(mut self, key: impl Into<String>) -> Self {
        self.options.hints.prompt_cache_key = Some(key.into());
        self
    }

    /// Sets prompt cache retention hint.
    #[must_use]
    pub fn with_cache_retention(mut self, retention: CacheRetention) -> Self {
        self.options.hints.cache_retention = Some(retention);
        self
    }

    /// Sets service tier preference.
    #[must_use]
    pub fn with_service_tier(mut self, tier: ServiceTier) -> Self {
        self.options.hints.service_tier = Some(tier);
        self
    }

    /// Adds a metadata entry.
    #[must_use]
    pub fn with_metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.options.hints.metadata.insert(key.into(), value.into());
        self
    }

    /// Adds an extra wire body entry under boundary checks.
    #[must_use]
    pub fn with_extra_body(mut self, key: impl Into<String>, value: Value) -> Self {
        self.options.extensions.extra_body.insert(key.into(), value);
        self
    }

    /// Adds an extra per-call HTTP header under boundary checks.
    #[must_use]
    pub fn with_extra_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.options
            .extensions
            .extra_headers
            .insert(name.into(), value.into());
        self
    }

    /// Sets structured output formatting constraints.
    #[must_use]
    pub fn with_output_format(mut self, output_format: OutputFormat) -> Self {
        self.options.output_format = Some(output_format);
        self
    }

    /// Requests unstructured JSON object output (`json_object`).
    #[must_use]
    pub fn with_json_object_output(mut self) -> Self {
        self.options.output_format = Some(OutputFormat::JsonObject);
        self
    }

    /// Requests JSON-schema constrained structured output with strict decoding defaults.
    #[must_use]
    pub fn with_json_schema_output(mut self, name: impl Into<String>, schema: Value) -> Self {
        self.options.output_format = Some(OutputFormat::JsonSchema(JsonSchemaOutputSpec {
            name: name.into(),
            description: None,
            schema,
            strict: Some(true),
            normalize_for_strict: false,
        }));
        self
    }

    /// Sets server-side thread/response continuation configuration.
    #[must_use]
    pub fn with_continuation(mut self, continuation: ContinuationConfig) -> Self {
        self.options.continuation = Some(continuation);
        self
    }

    /// Enables automatic incremental response chaining under an optional scope key.
    #[must_use]
    pub fn with_auto_chain(mut self, scope_key: Option<String>) -> Self {
        self.options.continuation = Some(ContinuationConfig {
            mode: ContinuationMode::AutoChain,
            fallback_to_full: true,
            scope_key,
        });
        self
    }

    /// Resumes server-side state from a specific prior upstream response identifier.
    #[must_use]
    pub fn with_resume_from_response(mut self, response_id: impl Into<String>) -> Self {
        self.options.continuation = Some(ContinuationConfig {
            mode: ContinuationMode::ResumeFrom {
                response_id: response_id.into(),
            },
            fallback_to_full: true,
            scope_key: None,
        });
        self
    }

    /// Attaches an explicit upstream conversation/thread identifier.
    #[must_use]
    pub fn with_conversation_id(mut self, conversation_id: impl Into<String>) -> Self {
        self.options.continuation = Some(ContinuationConfig {
            mode: ContinuationMode::Conversation {
                conversation_id: conversation_id.into(),
            },
            fallback_to_full: true,
            scope_key: None,
        });
        self
    }

    /// Replaces the entire options bundle.
    #[must_use]
    pub fn with_options(mut self, options: ModelCallOptions) -> Self {
        self.options = options;
        self
    }
}

/// Explicitly resolved and validated model call specification.
///
/// Downstream adapters must rely on this materialized `Spec` rather than
/// applying hidden fallback defaults inside execution paths.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelCallSpec {
    pub provider_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_family: Option<ModelProtocolFamily>,
    pub model: String,
    pub max_output_tokens: u32,
    #[serde(default, skip_serializing_if = "ModelCallOptions::is_empty")]
    pub options: ModelCallOptions,
}

impl ModelCallSpec {
    /// Extracts the originating/target [`ModelIdentity`] for provenance and isolation checks.
    #[must_use]
    pub fn identity(&self) -> ModelIdentity {
        ModelIdentity {
            provider_id: self.provider_id.clone(),
            protocol_family: self.protocol_family.clone(),
            model: self.model.clone(),
        }
    }

    /// Convenience accessor for resolved sampling temperature.
    #[must_use]
    pub fn temperature(&self) -> Option<f32> {
        self.options.sampling.temperature
    }
}

/// Complete auditable model request assembled from session history and tool schemas.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelRequest {
    pub call_spec: ModelCallSpec,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSchema>,
}

/// Aggregated result of a completed [`super::ModelStream`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelResponse {
    pub message: Message,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_meta: Option<ReasoningMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_response_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    pub finish_reason: FinishReason,
}

/// Normalized streaming event emitted by a provider adapter.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StreamChunk {
    TextDelta {
        delta: String,
    },
    RefusalDelta {
        delta: String,
    },
    ReasoningDelta {
        delta: String,
    },
    ReasoningMetadata {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wire_field: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        opaque: Option<OpaqueReasoning>,
    },
    ResponseMetadata {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response_id: Option<String>,
    },
    ToolCallDelta {
        call_id: ToolCallId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        arguments_delta: String,
    },
    Usage(TokenUsage),
    Done {
        finish_reason: FinishReason,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn open_string_enums_round_trip_known_and_custom_variants() {
        let effort: ReasoningEffort = match serde_json::from_str("\"xhigh\"") {
            Ok(v) => v,
            Err(err) => panic!("deserialize failed: {err}"),
        };
        assert_eq!(effort, ReasoningEffort::XHigh);
        assert_eq!(
            match serde_json::to_string(&effort) {
                Ok(s) => s,
                Err(err) => panic!("serialize failed: {err}"),
            },
            "\"xhigh\""
        );

        let custom_effort: ReasoningEffort = match serde_json::from_str("\"turbo_think\"") {
            Ok(v) => v,
            Err(err) => panic!("deserialize failed: {err}"),
        };
        assert_eq!(
            custom_effort,
            ReasoningEffort::Custom("turbo_think".to_owned())
        );
        assert_eq!(
            match serde_json::to_string(&custom_effort) {
                Ok(s) => s,
                Err(err) => panic!("serialize failed: {err}"),
            },
            "\"turbo_think\""
        );

        let summary: ReasoningSummaryMode = match serde_json::from_str("\"brief\"") {
            Ok(v) => v,
            Err(err) => panic!("deserialize failed: {err}"),
        };
        assert_eq!(summary, ReasoningSummaryMode::Custom("brief".to_owned()));

        let retention: CacheRetention = match serde_json::from_str("\"long\"") {
            Ok(v) => v,
            Err(err) => panic!("deserialize failed: {err}"),
        };
        assert_eq!(retention, CacheRetention::Long);

        let tier: ServiceTier = match serde_json::from_str("\"fast_lane\"") {
            Ok(v) => v,
            Err(err) => panic!("deserialize failed: {err}"),
        };
        assert_eq!(tier, ServiceTier::Custom("fast_lane".to_owned()));
    }

    #[test]
    fn options_merge_deep_merges_extra_body_headers_and_reasoning() {
        let base = ModelCallOptions {
            sampling: SamplingOptions {
                temperature: Some(0.2),
                top_p: Some(0.9),
                stop_sequences: vec!["END".to_owned()],
                ..Default::default()
            },
            reasoning: Some(ReasoningConfig {
                enabled: Some(true),
                effort: Some(ReasoningEffort::Medium),
                budget_tokens: None,
                summary: Some(ReasoningSummaryMode::Concise),
            }),
            tools: ToolCallOptions {
                choice: Some(ToolChoice::Auto),
                parallel_tool_calls: Some(true),
            },
            hints: RequestHints {
                prompt_cache_key: Some("base-key".to_owned()),
                cache_retention: Some(CacheRetention::Short),
                service_tier: Some(ServiceTier::Auto),
                metadata: BTreeMap::from([
                    ("env".to_owned(), "dev".to_owned()),
                    ("tenant".to_owned(), "alpha".to_owned()),
                ]),
            },
            extensions: ProviderExtensions {
                extra_body: BTreeMap::from([(
                    "vendor_cfg".to_owned(),
                    json!({
                        "mode": "fast",
                        "nested": { "a": 1, "b": 2 }
                    }),
                )]),
                extra_headers: BTreeMap::from([("X-Trace".to_owned(), "old".to_owned())]),
            },
            ..Default::default()
        };

        let overlay = ModelCallOptions {
            sampling: SamplingOptions {
                temperature: Some(0.5),
                ..Default::default()
            },
            reasoning: Some(ReasoningConfig {
                effort: Some(ReasoningEffort::High),
                ..Default::default()
            }),
            tools: ToolCallOptions {
                choice: None,
                parallel_tool_calls: Some(false),
            },
            hints: RequestHints {
                metadata: BTreeMap::from([("tenant".to_owned(), "beta".to_owned())]),
                ..Default::default()
            },
            extensions: ProviderExtensions {
                extra_body: BTreeMap::from([(
                    "vendor_cfg".to_owned(),
                    json!({
                        "nested": { "b": 99, "c": 3 }
                    }),
                )]),
                extra_headers: BTreeMap::from([("x-trace".to_owned(), "new".to_owned())]),
            },
            ..Default::default()
        };

        let merged = base.merge(&overlay);
        assert_eq!(merged.sampling.temperature, Some(0.5));
        assert_eq!(merged.sampling.top_p, Some(0.9));
        assert_eq!(merged.sampling.stop_sequences, vec!["END".to_owned()]);
        assert_eq!(
            merged.reasoning,
            Some(ReasoningConfig {
                enabled: Some(true),
                effort: Some(ReasoningEffort::High),
                budget_tokens: None,
                summary: Some(ReasoningSummaryMode::Concise),
            })
        );
        assert_eq!(merged.tools.choice, Some(ToolChoice::Auto));
        assert_eq!(merged.tools.parallel_tool_calls, Some(false));
        assert_eq!(merged.hints.prompt_cache_key.as_deref(), Some("base-key"));
        assert_eq!(
            merged.hints.metadata,
            BTreeMap::from([
                ("env".to_owned(), "dev".to_owned()),
                ("tenant".to_owned(), "beta".to_owned()),
            ])
        );
        assert_eq!(
            merged.extensions.extra_body.get("vendor_cfg"),
            Some(&json!({
                "mode": "fast",
                "nested": { "a": 1, "b": 99, "c": 3 }
            }))
        );
        assert_eq!(
            merged.extensions.extra_headers,
            BTreeMap::from([("x-trace".to_owned(), "new".to_owned())])
        );

        let disable_overlay = ModelCallOptions {
            reasoning: Some(ReasoningConfig {
                enabled: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        };
        let disabled = merged.merge(&disable_overlay);
        assert_eq!(
            disabled.reasoning,
            Some(ReasoningConfig {
                enabled: Some(false),
                effort: None,
                budget_tokens: None,
                summary: None,
            })
        );
        assert!(disabled.validate_portable().is_ok());
    }

    #[test]
    fn validate_portable_rejects_invalid_bounds_and_protected_extensions() {
        let mut opts = ModelCallOptions::default();
        opts.sampling.temperature = Some(2.5);
        assert!(matches!(
            opts.validate_portable(),
            Err(LlmError::InvalidRequest(_))
        ));

        let mut opts = ModelCallOptions::default();
        opts.sampling.top_k = Some(0);
        assert!(matches!(
            opts.validate_portable(),
            Err(LlmError::InvalidRequest(_))
        ));

        let mut opts = ModelCallOptions::default();
        opts.sampling.stop_sequences = vec![String::new()];
        assert!(matches!(
            opts.validate_portable(),
            Err(LlmError::InvalidRequest(_))
        ));

        let opts = ModelCallOptions {
            reasoning: Some(ReasoningConfig {
                enabled: Some(false),
                budget_tokens: Some(1024),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(matches!(
            opts.validate_portable(),
            Err(LlmError::InvalidRequest(_))
        ));

        let opts = ModelCallOptions {
            reasoning: Some(ReasoningConfig {
                effort: Some(ReasoningEffort::Custom("   ".to_owned())),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(matches!(
            opts.validate_portable(),
            Err(LlmError::InvalidRequest(_))
        ));

        let mut opts = ModelCallOptions::default();
        opts.tools.choice = Some(ToolChoice::Named {
            name: "   ".to_owned(),
        });
        assert!(matches!(
            opts.validate_portable(),
            Err(LlmError::InvalidRequest(_))
        ));

        for protected in PROTECTED_WIRE_BODY_FIELDS {
            let mut opts = ModelCallOptions::default();
            opts.extensions
                .extra_body
                .insert((*protected).to_owned(), json!("override"));
            assert!(matches!(
                opts.validate_portable(),
                Err(LlmError::InvalidRequest(_))
            ));
        }

        for forbidden_header in ["Authorization", "x-api-key", "Content-Type"] {
            let mut opts = ModelCallOptions::default();
            opts.extensions
                .extra_headers
                .insert(forbidden_header.to_owned(), "bad".to_owned());
            assert!(matches!(
                opts.validate_portable(),
                Err(LlmError::InvalidRequest(_))
            ));
        }

        let mut opts = ModelCallOptions::default();
        opts.extensions
            .extra_headers
            .insert("X-Safe".to_owned(), "bad\r\ninjection".to_owned());
        assert!(matches!(
            opts.validate_portable(),
            Err(LlmError::InvalidRequest(_))
        ));
    }

    #[test]
    fn model_call_request_builders_and_legacy_spec_deserialization_work() {
        let req = ModelCallRequest::new("m-1")
            .with_max_output_tokens(2048)
            .with_temperature(0.4)
            .with_top_k(20)
            .with_reasoning(ReasoningConfig {
                enabled: Some(true),
                effort: Some(ReasoningEffort::High),
                ..Default::default()
            })
            .with_tool_choice(ToolChoice::Required)
            .with_parallel_tool_calls(false)
            .with_extra_body("custom_flag", json!(true));
        assert_eq!(req.model, "m-1");
        assert_eq!(req.options.sampling.temperature, Some(0.4));
        assert_eq!(req.options.sampling.top_k, Some(20));
        assert!(req.options.validate_portable().is_ok());

        let legacy_json = json!({
            "provider_id": "mock",
            "model": "legacy-model",
            "max_output_tokens": 1024,
            "temperature": 0.3
        });
        let legacy_spec: ModelCallSpec = match serde_json::from_value(legacy_json) {
            Ok(spec) => spec,
            Err(err) => panic!("legacy spec deserialize failed: {err}"),
        };
        assert_eq!(legacy_spec.model, "legacy-model");
        assert!(legacy_spec.options.is_empty());
        assert_eq!(legacy_spec.temperature(), None);
    }

    #[test]
    fn structured_output_schema_validation_and_strict_normalization_work() {
        let fmt = OutputFormat::JsonSchema(JsonSchemaOutputSpec {
            name: "plan_output-v1".to_owned(),
            description: Some("Structured plan".to_owned()),
            schema: json!({
                "type": "object",
                "properties": {
                    "summary": { "type": "string" },
                    "notes": { "type": "string" },
                    "items": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "integer" }
                            },
                            "required": ["id"]
                        }
                    }
                },
                "required": ["summary"]
            }),
            strict: Some(true),
            normalize_for_strict: true,
        });
        let round_trip: OutputFormat =
            serde_json::from_value(serde_json::to_value(&fmt).expect("serialize format"))
                .expect("deserialize format");
        assert_eq!(round_trip, fmt);

        let opts = ModelCallRequest::new("m").with_output_format(fmt).options;
        assert!(opts.validate_portable().is_ok());

        let normalized = normalize_strict_json_schema(&match opts.output_format {
            Some(OutputFormat::JsonSchema(ref spec)) => spec.schema.clone(),
            _ => unreachable!(),
        })
        .expect("normalize schema");
        assert_eq!(normalized["additionalProperties"], false);
        assert_eq!(normalized["required"], json!(["items", "notes", "summary"]));
        assert_eq!(
            normalized["properties"]["notes"],
            json!({ "anyOf": [{ "type": "string" }, { "type": "null" }] })
        );
        assert_eq!(
            normalized["properties"]["items"]["anyOf"][0]["items"]["additionalProperties"],
            false
        );
        assert_eq!(
            normalized["properties"]["items"]["anyOf"][1],
            json!({ "type": "null" })
        );

        let bad_name = ModelCallRequest::new("m")
            .with_json_schema_output("invalid.name", json!({"type": "object"}));
        assert!(matches!(
            bad_name.options.validate_portable(),
            Err(LlmError::InvalidRequest(_))
        ));

        for invalid_schema in [
            json!({"type": "string"}),
            json!({"type": "object", "additionalProperties": true}),
            json!({"type": "object", "properties": {"a": {"$ref": "#/$defs/A"}}}),
            json!({"type": "object", "properties": {"a": {"oneOf": [{"type": "string"}]}}}),
            json!({"type": "object", "properties": {"a": {"type": "array", "items": [{"type": "string"}]}}}),
        ] {
            assert!(matches!(
                normalize_strict_json_schema(&invalid_schema),
                Err(LlmError::InvalidRequest(_))
            ));
        }
    }

    #[test]
    fn continuation_config_and_effort_change_messages_validate_and_round_trip() {
        let base = ModelCallRequest::new("m")
            .with_auto_chain(Some("sess-1".to_owned()))
            .options;
        let overlay = ModelCallRequest::new("m")
            .with_continuation(ContinuationConfig::default())
            .options;
        let merged = base.merge(&overlay);
        assert_eq!(
            merged.continuation.as_ref().map(|c| &c.mode),
            Some(&ContinuationMode::Stateless)
        );

        let blank_resume = ModelCallRequest::new("m").with_resume_from_response("   ");
        assert!(matches!(
            blank_resume.options.validate_portable(),
            Err(LlmError::InvalidRequest(_))
        ));

        let blank_conv = ModelCallRequest::new("m").with_conversation_id("");
        assert!(matches!(
            blank_conv.options.validate_portable(),
            Err(LlmError::InvalidRequest(_))
        ));

        let marker =
            Message::effort_change(Some(ReasoningEffort::Medium), Some(ReasoningEffort::High));
        assert_eq!(
            marker.as_effort_change(),
            Some((Some(&ReasoningEffort::Medium), Some(&ReasoningEffort::High)))
        );
        let decoded: Message =
            serde_json::from_value(serde_json::to_value(&marker).expect("serialize marker"))
                .expect("deserialize marker");
        assert_eq!(decoded, marker);
        assert!(Message::text(Role::User, "hi").as_effort_change().is_none());
    }

    #[test]
    fn evidence_ref_and_multimodal_tool_result_parts_preserve_v1_compat_and_round_trip() {
        let legacy_ev_json = json!({
            "digest": "sha256:abc",
            "locator": "/tmp/spill.txt",
            "media_type": "text/plain",
            "redacted": false
        });
        let legacy_ev: EvidenceRef =
            serde_json::from_value(legacy_ev_json).expect("deserialize legacy evidence ref");
        assert_eq!(legacy_ev.byte_len, None);
        assert_eq!(
            legacy_ev.to_placeholder_text(),
            "[evidence:text/plain /tmp/spill.txt digest=sha256:abc redacted=false]"
        );

        let sized_ev = EvidenceRef {
            digest: "sha256:def".to_owned(),
            locator: "/tmp/out.txt".to_owned(),
            media_type: "text/plain".to_owned(),
            redacted: true,
            byte_len: Some(4096),
        };
        assert_eq!(
            sized_ev.to_placeholder_text(),
            "[evidence:text/plain /tmp/out.txt digest=sha256:def bytes=4096 redacted=true]"
        );

        let legacy_part_json = json!({
            "kind": "tool_result",
            "call_id": "call_v1",
            "content": "plain ok",
            "is_error": false
        });
        let legacy_part: ContentPart =
            serde_json::from_value(legacy_part_json).expect("deserialize legacy tool result");
        assert_eq!(
            legacy_part,
            ContentPart::tool_result_text(
                ToolCallId::new("call_v1").expect("call id"),
                "plain ok",
                false
            )
        );
        let reserialized = serde_json::to_value(&legacy_part).expect("serialize plain result");
        assert!(reserialized.get("parts").is_none());

        let single_text = ContentPart::tool_result_parts(
            ToolCallId::new("call_single").expect("call id"),
            vec![ToolResultPart::text("hello")],
            false,
        );
        assert_eq!(
            single_text,
            ContentPart::tool_result_text(
                ToolCallId::new("call_single").expect("call id"),
                "hello",
                false
            )
        );

        let multi = ContentPart::tool_result_parts(
            ToolCallId::new("call_mm").expect("call id"),
            vec![
                ToolResultPart::text("preview line"),
                ToolResultPart::image_base64("image/png", "AQID"),
                ToolResultPart::image_url("https://example.com/a.png"),
                ToolResultPart::evidence(sized_ev),
            ],
            false,
        );
        let encoded_multi = serde_json::to_value(&multi).expect("serialize multimodal tool result");
        let decoded_multi: ContentPart =
            serde_json::from_value(encoded_multi).expect("deserialize multimodal tool result");
        assert_eq!(decoded_multi, multi);

        if let ContentPart::ToolResult { content, parts, .. } = &decoded_multi {
            assert!(content.is_empty());
            assert_eq!(parts.len(), 4);
            assert!(!parts[0].is_image());
            assert!(parts[1].is_image());
            assert!(parts[2].is_image());
            assert_eq!(
                render_tool_result_plain_text(content, parts),
                "preview line\n[image:image/png]\n[image_url:https://example.com/a.png]\n[evidence:text/plain /tmp/out.txt digest=sha256:def bytes=4096 redacted=true]"
            );
            assert_eq!(resolve_tool_result_parts("extra", parts).len(), 5);
        } else {
            unreachable!();
        }
    }

    #[test]
    fn token_usage_accumulates_with_saturation() {
        use super::TokenUsage;

        let mut total = TokenUsage::default();
        assert_eq!(total.total_tokens(), 0);

        total.accumulate(&TokenUsage {
            input_tokens: 100,
            output_tokens: 40,
            cached_input_tokens: None,
        });
        total.accumulate(&TokenUsage {
            input_tokens: 20,
            output_tokens: 15,
            cached_input_tokens: Some(12),
        });
        total.accumulate(&TokenUsage {
            input_tokens: 5,
            output_tokens: 5,
            cached_input_tokens: Some(8),
        });

        assert_eq!(total.input_tokens, 125);
        assert_eq!(total.output_tokens, 60);
        assert_eq!(total.cached_input_tokens, Some(20));
        assert_eq!(total.total_tokens(), 185);
    }
}
