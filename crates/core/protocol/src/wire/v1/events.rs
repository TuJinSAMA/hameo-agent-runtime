use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use serde::ser::SerializeMap;
use serde_json::Map;
use serde_json::Value;

use super::approval::WireApprovalDecision;
use super::approval::WireApprovalDecisionSource;
use super::approval::WireApprovalMode;
use super::error::WireErrorData;
use crate::EffectDeclaration;
use crate::EffectId;
use crate::EffectState;
use crate::EventSeq;
use crate::IdempotencyKey;
use crate::SessionId;
use crate::StepId;
use crate::ToolCallId;
use crate::TurnId;
use crate::TurnState;
use crate::VerificationVerdict;

/// Wire representation of event visibility controlling audit vs model projection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WireVisibilityScope {
    ModelEligible,
    AuditOnly,
    RedactedEvidence,
}

/// Wire message role in conversation items.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WireRole {
    System,
    Developer,
    User,
    Assistant,
    Tool,
}

/// Addressable external or redacted artifact reference carried over the wire.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WireEvidenceRef {
    pub digest: String,
    pub locator: String,
    pub media_type: String,
    pub redacted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_len: Option<u64>,
}

/// Multimodal content item inside a settled tool output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WireToolResultPart {
    Text { text: String },
    ImageBase64 { media_type: String, data: String },
    ImageUrl { url: String },
    Evidence(WireEvidenceRef),
}

/// Structured content element carried inside a [`WireMessage`] or turn input.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WireContentPart {
    Text {
        text: String,
    },
    Reasoning {
        text: String,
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
        parts: Vec<WireToolResultPart>,
        is_error: bool,
    },
    ImageBase64 {
        media_type: String,
        data: String,
    },
    ImageUrl {
        url: String,
    },
    Evidence(WireEvidenceRef),
}

/// Role-tagged wire conversation message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WireMessage {
    pub role: WireRole,
    pub parts: Vec<WireContentPart>,
}

/// Token accounting summary per step, turn, or session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WireTokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u64>,
}

impl WireTokenUsage {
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

/// Normalized completion reason emitted by an assistant step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WireFinishReason {
    Stop,
    ToolCalls,
    Length,
    ContentFilter,
    Cancelled,
    Error,
}

/// Origin of a persisted `user_input` event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WireUserInputSource {
    Initial,
    Steer,
}

/// Provenance category of a persisted `instruction_loaded` event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WireInstructionSourceKind {
    SystemPrompt,
    ProjectFile,
    Environment,
}

/// Single verification finding serialized inside [`WireTurnTerminal::VerificationFailed`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WireVerificationFinding {
    pub verifier_id: String,
    pub verdict: VerificationVerdict,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

/// Strongly typed terminal classification emitted on `turn_ended` wire events.
///
/// The 6 variants map 1:1 to reference CLI exit codes (`0`, `4`, `3`, `130`, `1`, `5`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WireTurnTerminal {
    VerifiedComplete {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<WireMessage>,
    },
    AwaitingReconcile {
        unsettled_effect_ids: Vec<EffectId>,
    },
    VerificationFailed {
        summary: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        findings: Vec<WireVerificationFinding>,
    },
    Interrupted {
        reason: String,
    },
    Failed {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<WireErrorData>,
    },
    MaxStepsReached {
        steps_executed: u32,
    },
}

/// Standard persisted session event payloads defined in protocol v1.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum KnownSessionEventPayload {
    SessionCreated {
        session_id: SessionId,
    },
    TurnStarted {
        turn_id: TurnId,
    },
    TurnStateChanged {
        turn_id: TurnId,
        from: TurnState,
        to: TurnState,
        reason: String,
    },
    TurnEnded {
        turn_id: TurnId,
        final_state: TurnState,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        terminal: Option<WireTurnTerminal>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        steps_executed: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verification_attempts: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<WireTokenUsage>,
    },
    StepStarted {
        turn_id: TurnId,
        step_id: StepId,
        step_index: u32,
    },
    StepEnded {
        turn_id: TurnId,
        step_id: StepId,
        step_index: u32,
    },
    UserInput {
        message: WireMessage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<TurnId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<WireUserInputSource>,
    },
    ModelRequestDispatched {
        turn_id: TurnId,
        step_id: StepId,
        provider_id: String,
        model: String,
        message_count: usize,
        #[serde(default)]
        tool_names: Vec<String>,
    },
    AssistantOutput {
        turn_id: TurnId,
        step_id: StepId,
        message: WireMessage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refusal: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_response_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<WireTokenUsage>,
        finish_reason: WireFinishReason,
    },
    ReasoningEffortChanged {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<TurnId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
    },
    ToolCalled {
        turn_id: TurnId,
        step_id: StepId,
        call_id: ToolCallId,
        name: String,
        arguments_json: String,
    },
    ToolSettled {
        turn_id: TurnId,
        step_id: StepId,
        call_id: ToolCallId,
        #[serde(default)]
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        parts: Vec<WireToolResultPart>,
        is_error: bool,
    },
    EffectPrepared {
        turn_id: TurnId,
        step_id: StepId,
        effect_id: EffectId,
        call_id: ToolCallId,
        declaration: EffectDeclaration,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idempotency_key: Option<IdempotencyKey>,
    },
    EffectTransitioned {
        turn_id: TurnId,
        effect_id: EffectId,
        call_id: ToolCallId,
        state: EffectState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        evidence_note: Option<String>,
    },
    VerificationRecorded {
        turn_id: TurnId,
        verdict: VerificationVerdict,
        summary: String,
    },
    VerificationFeedback {
        turn_id: TurnId,
        message: WireMessage,
    },
    ToolsActivated {
        turn_id: TurnId,
        step_id: StepId,
        #[serde(default)]
        tool_names: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query: Option<String>,
    },
    AuditNote {
        category: String,
        detail: String,
    },
    InstructionLoaded {
        source_kind: WireInstructionSourceKind,
        source_locator: String,
        digest: String,
        content: String,
        order_index: u32,
    },
    ApprovalRequested {
        turn_id: TurnId,
        step_id: StepId,
        call_id: ToolCallId,
        tool_name: String,
        summary: String,
        effect: EffectDeclaration,
        approval_mode: WireApprovalMode,
    },
    ApprovalDecided {
        turn_id: TurnId,
        step_id: StepId,
        call_id: ToolCallId,
        tool_name: String,
        decision: WireApprovalDecision,
        source: WireApprovalDecisionSource,
    },
    ContextCompacted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<TurnId>,
        replaced_from_seq: EventSeq,
        replaced_to_seq: EventSeq,
        summary_source: String,
        summary_text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        estimated_tokens_before: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        estimated_tokens_after: Option<u64>,
    },
    ProviderRetry {
        turn_id: TurnId,
        step_id: StepId,
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_after_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status_code: Option<u16>,
        reason: String,
        invalidated_stream: bool,
    },
}

impl KnownSessionEventPayload {
    /// Discriminant names recognized in v1.0.
    pub const KNOWN_EVENT_TYPES: [&str; 23] = [
        "session_created",
        "turn_started",
        "turn_state_changed",
        "turn_ended",
        "step_started",
        "step_ended",
        "user_input",
        "model_request_dispatched",
        "assistant_output",
        "reasoning_effort_changed",
        "tool_called",
        "tool_settled",
        "effect_prepared",
        "effect_transitioned",
        "verification_recorded",
        "verification_feedback",
        "tools_activated",
        "audit_note",
        "instruction_loaded",
        "approval_requested",
        "approval_decided",
        "context_compacted",
        "provider_retry",
    ];
}

/// Forward-compatible session event payload wrapper.
///
/// Unrecognized `"type"` discriminants added in future 0.1.x releases decode as
/// [`WireSessionEventPayload::Unknown`] instead of failing deserialization.
/// Known `"type"` values are still validated strictly against [`KnownSessionEventPayload`].
#[derive(Clone, Debug, PartialEq)]
pub enum WireSessionEventPayload {
    Known(Box<KnownSessionEventPayload>),
    Unknown {
        event_type: String,
        payload: Map<String, Value>,
    },
}

impl From<KnownSessionEventPayload> for WireSessionEventPayload {
    fn from(value: KnownSessionEventPayload) -> Self {
        Self::Known(Box::new(value))
    }
}

impl Serialize for WireSessionEventPayload {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Known(known) => known.serialize(serializer),
            Self::Unknown {
                event_type,
                payload,
            } => serialize_tagged_map(serializer, "type", event_type, payload),
        }
    }
}

impl<'de> Deserialize<'de> for WireSessionEventPayload {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut map = Map::<String, Value>::deserialize(deserializer)?;
        let event_type = extract_tag(&map, "type").map_err(serde::de::Error::custom)?;
        if KnownSessionEventPayload::KNOWN_EVENT_TYPES.contains(&event_type.as_str()) {
            let known: KnownSessionEventPayload =
                serde_json::from_value(Value::Object(map)).map_err(serde::de::Error::custom)?;
            Ok(Self::Known(Box::new(known)))
        } else {
            map.remove("type");
            Ok(Self::Unknown {
                event_type,
                payload: map,
            })
        }
    }
}

/// Persisted session event envelope delivered inside `session/event` (`persisted`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WireSessionEvent {
    pub seq: EventSeq,
    pub timestamp_ms: u64,
    pub schema_version: u32,
    pub visibility: WireVisibilityScope,
    #[serde(default)]
    pub ignorable: bool,
    pub payload: WireSessionEventPayload,
}

/// Known ephemeral streaming delta variants delivered inside `stream_delta`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "delta_kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum KnownStreamDelta {
    Text {
        delta: String,
    },
    Reasoning {
        delta: String,
    },
    Refusal {
        delta: String,
    },
    ToolCall {
        call_id: ToolCallId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        arguments_delta: String,
    },
}

impl KnownStreamDelta {
    /// Discriminant names recognized in v1.0.
    pub const KNOWN_DELTA_KINDS: [&str; 4] = ["text", "reasoning", "refusal", "tool_call"];
}

/// Forward-compatible ephemeral stream delta wrapper.
#[derive(Clone, Debug, PartialEq)]
pub enum WireStreamDelta {
    Known(KnownStreamDelta),
    Unknown {
        delta_kind: String,
        payload: Map<String, Value>,
    },
}

impl From<KnownStreamDelta> for WireStreamDelta {
    fn from(value: KnownStreamDelta) -> Self {
        Self::Known(value)
    }
}

impl Serialize for WireStreamDelta {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Known(known) => known.serialize(serializer),
            Self::Unknown {
                delta_kind,
                payload,
            } => serialize_tagged_map(serializer, "delta_kind", delta_kind, payload),
        }
    }
}

impl<'de> Deserialize<'de> for WireStreamDelta {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut map = Map::<String, Value>::deserialize(deserializer)?;
        let delta_kind = extract_tag(&map, "delta_kind").map_err(serde::de::Error::custom)?;
        if KnownStreamDelta::KNOWN_DELTA_KINDS.contains(&delta_kind.as_str()) {
            let known: KnownStreamDelta =
                serde_json::from_value(Value::Object(map)).map_err(serde::de::Error::custom)?;
            Ok(Self::Known(known))
        } else {
            map.remove("delta_kind");
            Ok(Self::Unknown {
                delta_kind,
                payload: map,
            })
        }
    }
}

/// Known variants of the `session/event` server-to-client notification payload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum KnownSessionEventNotification {
    Persisted {
        session_id: SessionId,
        event: WireSessionEvent,
    },
    StreamDelta {
        session_id: SessionId,
        turn_id: TurnId,
        step_id: StepId,
        delta: WireStreamDelta,
    },
    StreamInvalidated {
        session_id: SessionId,
        turn_id: TurnId,
        step_id: StepId,
        attempt: u32,
        reason: String,
    },
}

impl KnownSessionEventNotification {
    /// Discriminant names recognized in v1.0.
    pub const KNOWN_NOTIFICATION_KINDS: [&str; 3] =
        ["persisted", "stream_delta", "stream_invalidated"];
}

/// Forward-compatible wrapper for `session/event` notification params.
#[derive(Clone, Debug, PartialEq)]
pub enum WireSessionEventNotification {
    Known(Box<KnownSessionEventNotification>),
    Unknown {
        kind: String,
        payload: Map<String, Value>,
    },
}

impl From<KnownSessionEventNotification> for WireSessionEventNotification {
    fn from(value: KnownSessionEventNotification) -> Self {
        Self::Known(Box::new(value))
    }
}

impl Serialize for WireSessionEventNotification {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Known(known) => known.serialize(serializer),
            Self::Unknown { kind, payload } => {
                serialize_tagged_map(serializer, "kind", kind, payload)
            }
        }
    }
}

impl<'de> Deserialize<'de> for WireSessionEventNotification {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut map = Map::<String, Value>::deserialize(deserializer)?;
        let kind = extract_tag(&map, "kind").map_err(serde::de::Error::custom)?;
        if KnownSessionEventNotification::KNOWN_NOTIFICATION_KINDS.contains(&kind.as_str()) {
            let known: KnownSessionEventNotification =
                serde_json::from_value(Value::Object(map)).map_err(serde::de::Error::custom)?;
            Ok(Self::Known(Box::new(known)))
        } else {
            map.remove("kind");
            Ok(Self::Unknown { kind, payload: map })
        }
    }
}

fn extract_tag(map: &Map<String, Value>, tag_key: &str) -> Result<String, String> {
    match map.get(tag_key) {
        Some(Value::String(tag)) if !tag.is_empty() => Ok(tag.clone()),
        Some(_) => Err(format!("field `{tag_key}` must be a non-empty string")),
        None => Err(format!("missing required tag field `{tag_key}`")),
    }
}

fn serialize_tagged_map<S: Serializer>(
    serializer: S,
    tag_key: &str,
    tag_val: &str,
    payload: &Map<String, Value>,
) -> Result<S::Ok, S::Error> {
    let extra_len = payload.keys().filter(|k| k.as_str() != tag_key).count();
    let mut map = serializer.serialize_map(Some(1 + extra_len))?;
    map.serialize_entry(tag_key, tag_val)?;
    for (k, v) in payload {
        if k != tag_key {
            map.serialize_entry(k, v)?;
        }
    }
    map.end()
}

#[cfg(feature = "schema")]
fn open_tagged_schema(tag_key: &str, known: schemars::Schema) -> schemars::Schema {
    let mut tag_prop = Map::new();
    tag_prop.insert("type".to_owned(), Value::String("string".to_owned()));
    let mut props = Map::new();
    props.insert(tag_key.to_owned(), Value::Object(tag_prop));

    let mut ext = Map::new();
    ext.insert("type".to_owned(), Value::String("object".to_owned()));
    ext.insert("properties".to_owned(), Value::Object(props));
    ext.insert(
        "required".to_owned(),
        Value::Array(vec![Value::String(tag_key.to_owned())]),
    );
    ext.insert("additionalProperties".to_owned(), Value::Bool(true));

    let mut root = Map::new();
    root.insert(
        "anyOf".to_owned(),
        Value::Array(vec![known.to_value(), Value::Object(ext)]),
    );
    schemars::Schema::from(root)
}

#[cfg(feature = "schema")]
impl schemars::JsonSchema for WireSessionEventPayload {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "WireSessionEventPayload".into()
    }

    fn schema_id() -> std::borrow::Cow<'static, str> {
        concat!(module_path!(), "::WireSessionEventPayload").into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let known = generator.subschema_for::<KnownSessionEventPayload>();
        open_tagged_schema("type", known)
    }
}

#[cfg(feature = "schema")]
impl schemars::JsonSchema for WireStreamDelta {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "WireStreamDelta".into()
    }

    fn schema_id() -> std::borrow::Cow<'static, str> {
        concat!(module_path!(), "::WireStreamDelta").into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let known = generator.subschema_for::<KnownStreamDelta>();
        open_tagged_schema("delta_kind", known)
    }
}

#[cfg(feature = "schema")]
impl schemars::JsonSchema for WireSessionEventNotification {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "WireSessionEventNotification".into()
    }

    fn schema_id() -> std::borrow::Cow<'static, str> {
        concat!(module_path!(), "::WireSessionEventNotification").into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let known = generator.subschema_for::<KnownSessionEventNotification>();
        open_tagged_schema("kind", known)
    }
}
