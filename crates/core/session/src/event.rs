use hameo_llm::CrossModelReasoningPolicy;
use hameo_llm::FinishReason;
use hameo_llm::Message;
use hameo_llm::ModelCallSpec;
use hameo_llm::ModelIdentity;
use hameo_llm::ReasoningEffort;
use hameo_llm::ReasoningMeta;
use hameo_llm::TokenUsage;
use hameo_llm::ToolResultPart;
use hameo_protocol::EffectDeclaration;
use hameo_protocol::EffectId;
use hameo_protocol::EffectState;
use hameo_protocol::EventSeq;
use hameo_protocol::IdempotencyKey;
use hameo_protocol::SessionId;
use hameo_protocol::StepId;
use hameo_protocol::ToolCallId;
use hameo_protocol::TurnId;
use hameo_protocol::TurnState;
use hameo_protocol::VerificationVerdict;
use serde::Deserialize;
use serde::Serialize;

/// Format generation version for serialized session event records.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SchemaVersion(pub u32);

impl SchemaVersion {
    /// Current active session event schema version.
    pub const CURRENT: Self = Self(1);
}

/// Controls whether a logged event is eligible to enter model context assembly.
///
/// Logging visibility and model visibility are deliberately decoupled: an event
/// may be recorded for auditability (`AuditOnly`) while remaining strictly
/// excluded from model requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VisibilityScope {
    ModelEligible,
    AuditOnly,
    RedactedEvidence,
}

/// Immutable envelope for one entry in the append-only session log.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionEventEnvelope {
    pub seq: EventSeq,
    pub timestamp_ms: u64,
    pub schema_version: SchemaVersion,
    pub visibility: VisibilityScope,
    /// When `false` (default), older readers seeing an unrecognized event must fail closed.
    #[serde(default)]
    pub ignorable: bool,
    pub payload: SessionEventPayload,
}

/// Typed event payload variants persisted in the session log.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum SessionEventPayload {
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
        message: Message,
    },
    ModelRequestDispatched {
        turn_id: TurnId,
        step_id: StepId,
        call_spec: Box<ModelCallSpec>,
        message_count: usize,
        #[serde(default)]
        tool_names: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cross_model_reasoning: Option<CrossModelReasoningPolicy>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_message_count: Option<usize>,
    },
    AssistantOutput {
        turn_id: TurnId,
        step_id: StepId,
        message: Message,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_meta: Option<ReasoningMeta>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<ModelIdentity>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refusal: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_response_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<TokenUsage>,
        finish_reason: FinishReason,
    },
    ReasoningEffortChanged {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<TurnId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<ModelIdentity>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous: Option<ReasoningEffort>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<ReasoningEffort>,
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
        parts: Vec<ToolResultPart>,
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
        message: Message,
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
}

#[cfg(test)]
mod tests {
    use super::SessionEventEnvelope;
    use super::SessionEventPayload;

    #[test]
    fn deserializes_legacy_v1_events_without_reasoning_meta_or_origin() {
        let dispatched_json = r#"{
            "seq": 0,
            "timestamp_ms": 1000,
            "schema_version": 1,
            "visibility": "audit_only",
            "payload": {
                "type": "model_request_dispatched",
                "turn_id": "turn_1",
                "step_id": "step_1",
                "call_spec": {
                    "provider_id": "openai-chat",
                    "model": "gpt-4o",
                    "max_output_tokens": 1024,
                    "temperature": 0.3
                },
                "message_count": 1,
                "tool_names": []
            }
        }"#;
        let dispatched: SessionEventEnvelope =
            serde_json::from_str(dispatched_json).expect("deserialize legacy dispatched");
        assert!(matches!(
            dispatched.payload,
            SessionEventPayload::ModelRequestDispatched {
                ref call_spec,
                cross_model_reasoning: None,
                reasoning_message_count: None,
                ..
            } if call_spec.options.is_empty()
        ));

        let assistant_json = r#"{
            "seq": 1,
            "timestamp_ms": 1001,
            "schema_version": 1,
            "visibility": "model_eligible",
            "payload": {
                "type": "assistant_output",
                "turn_id": "turn_1",
                "step_id": "step_1",
                "message": {
                    "role": "assistant",
                    "parts": [{ "kind": "text", "text": "hello" }]
                },
                "reasoning": "legacy thought",
                "finish_reason": "stop"
            }
        }"#;
        let assistant: SessionEventEnvelope =
            serde_json::from_str(assistant_json).expect("deserialize legacy assistant");
        assert!(matches!(
            assistant.payload,
            SessionEventPayload::AssistantOutput {
                reasoning: Some(_),
                reasoning_meta: None,
                origin: None,
                refusal: None,
                provider_response_id: None,
                ..
            }
        ));
    }

    #[test]
    fn deserializes_legacy_v1_and_multimodal_tool_settled_events() {
        use hameo_llm::EvidenceRef;
        use hameo_llm::ToolResultPart;
        use hameo_protocol::StepId;
        use hameo_protocol::ToolCallId;
        use hameo_protocol::TurnId;

        use super::SchemaVersion;
        use super::VisibilityScope;

        let legacy_json = r#"{
            "seq": 2,
            "timestamp_ms": 1002,
            "schema_version": 1,
            "visibility": "model_eligible",
            "payload": {
                "type": "tool_settled",
                "turn_id": "turn_1",
                "step_id": "step_1",
                "call_id": "call_legacy",
                "content": "legacy text output",
                "is_error": false
            }
        }"#;
        let legacy: SessionEventEnvelope =
            serde_json::from_str(legacy_json).expect("deserialize legacy tool_settled");
        assert!(matches!(
            &legacy.payload,
            SessionEventPayload::ToolSettled {
                content,
                parts,
                is_error: false,
                ..
            } if content == "legacy text output" && parts.is_empty()
        ));

        let ev = EvidenceRef {
            digest: "sha256:0001".to_owned(),
            locator: "/tmp/spill.txt".to_owned(),
            media_type: "text/plain".to_owned(),
            redacted: true,
            byte_len: Some(2048),
        };
        let multimodal = SessionEventEnvelope {
            seq: hameo_protocol::EventSeq::new(3),
            timestamp_ms: 1003,
            schema_version: SchemaVersion::CURRENT,
            visibility: VisibilityScope::RedactedEvidence,
            ignorable: false,
            payload: SessionEventPayload::ToolSettled {
                turn_id: TurnId::new("turn_1").expect("turn"),
                step_id: StepId::new("step_1").expect("step"),
                call_id: ToolCallId::new("call_mm").expect("call"),
                content: String::new(),
                parts: vec![
                    ToolResultPart::text("preview text"),
                    ToolResultPart::image_base64("image/png", "AQID"),
                    ToolResultPart::evidence(ev),
                ],
                is_error: false,
            },
        };
        let encoded =
            serde_json::to_string(&multimodal).expect("serialize multimodal tool_settled");
        let decoded: SessionEventEnvelope =
            serde_json::from_str(&encoded).expect("deserialize multimodal tool_settled");
        assert_eq!(decoded, multimodal);
        assert!(matches!(
            decoded.payload,
            SessionEventPayload::ToolSettled { ref parts, .. } if parts.len() == 3
        ));
    }

    #[test]
    fn roundtrips_tools_activated_events() {
        use hameo_protocol::EventSeq;
        use hameo_protocol::StepId;
        use hameo_protocol::TurnId;

        use super::SchemaVersion;
        use super::VisibilityScope;

        let with_query = SessionEventEnvelope {
            seq: EventSeq::new(4),
            timestamp_ms: 1004,
            schema_version: SchemaVersion::CURRENT,
            visibility: VisibilityScope::AuditOnly,
            ignorable: false,
            payload: SessionEventPayload::ToolsActivated {
                turn_id: TurnId::new("turn_1").expect("turn"),
                step_id: StepId::new("step_1").expect("step"),
                tool_names: vec!["zeta_query".to_owned(), "alpha_issue".to_owned()],
                query: Some("metrics".to_owned()),
            },
        };
        let encoded_with =
            serde_json::to_string(&with_query).expect("serialize tools_activated with query");
        assert!(encoded_with.contains("\"type\":\"tools_activated\""));
        assert!(encoded_with.contains("\"query\":\"metrics\""));
        let decoded_with: SessionEventEnvelope =
            serde_json::from_str(&encoded_with).expect("deserialize tools_activated with query");
        assert_eq!(decoded_with, with_query);

        let without_query = SessionEventEnvelope {
            seq: EventSeq::new(5),
            timestamp_ms: 1005,
            schema_version: SchemaVersion::CURRENT,
            visibility: VisibilityScope::AuditOnly,
            ignorable: false,
            payload: SessionEventPayload::ToolsActivated {
                turn_id: TurnId::new("turn_1").expect("turn"),
                step_id: StepId::new("step_2").expect("step"),
                tool_names: vec!["beta_tool".to_owned()],
                query: None,
            },
        };
        let encoded_without =
            serde_json::to_string(&without_query).expect("serialize tools_activated without query");
        assert!(encoded_without.contains("\"type\":\"tools_activated\""));
        assert!(!encoded_without.contains("\"query\""));
        let decoded_without: SessionEventEnvelope = serde_json::from_str(&encoded_without)
            .expect("deserialize tools_activated without query");
        assert_eq!(decoded_without, without_query);
    }
}
