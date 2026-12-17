use hameo_llm::CrossModelReasoningPolicy;
use hameo_llm::FinishReason;
use hameo_llm::Message;
use hameo_llm::ModelCallSpec;
use hameo_llm::ModelIdentity;
use hameo_llm::ReasoningEffort;
use hameo_llm::ReasoningMeta;
use hameo_llm::TokenUsage;
use hameo_llm::ToolResultPart;
use hameo_protocol::ApprovalDecision;
use hameo_protocol::ApprovalDecisionSource;
use hameo_protocol::ApprovalMode;
use hameo_protocol::EffectDeclaration;
use hameo_protocol::EffectId;
use hameo_protocol::EffectState;
use hameo_protocol::ErrorCode;
use hameo_protocol::EventSeq;
use hameo_protocol::FailureKind;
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

/// Origin of a persisted `user_input` event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserInputSource {
    /// Initial user prompt starting a turn.
    Initial,
    /// Mid-turn steer message injected at a step boundary.
    Steer,
}

/// Provenance category of a persisted `instruction_loaded` event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstructionSourceKind {
    /// Configured system prompt instruction.
    SystemPrompt,
    /// Project instruction file discovered in the workspace hierarchy (e.g., `AGENTS.md`).
    ProjectFile,
    /// Deterministic runtime environment context block.
    Environment,
}

/// Single verification finding persisted inside [`SessionTurnTerminal::VerificationFailed`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionVerificationFinding {
    pub verifier_id: String,
    pub verdict: VerificationVerdict,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

/// Structured boundary error summary persisted inside [`SessionTurnTerminal::Failed`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionErrorInfo {
    pub code: ErrorCode,
    pub kind: FailureKind,
}

/// Strongly typed terminal classification persisted on `turn_ended` session events.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionTurnTerminal {
    /// Turn passed the verification gate cleanly.
    VerifiedComplete {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<Message>,
    },
    /// Turn paused awaiting reconciliation of unsettled effects.
    AwaitingReconcile { unsettled_effect_ids: Vec<EffectId> },
    /// Turn exhausted verification retries or returned an inconclusive verdict.
    VerificationFailed {
        summary: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        findings: Vec<SessionVerificationFinding>,
    },
    /// Turn stopped due to explicit cancellation or disconnect.
    Interrupted { reason: String },
    /// Turn failed with a runtime or provider error.
    Failed {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<SessionErrorInfo>,
    },
    /// Turn exhausted its per-turn step budget.
    MaxStepsReached { steps_executed: u32 },
}

/// Typed event payload variants persisted in the session log.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum SessionEventPayload {
    SessionCreated {
        session_id: SessionId,
        /// Approval mode chosen when the session was created. Persisted so the mode survives
        /// a host restart or a load by another process; `None` in logs written before it
        /// was recorded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approval_mode: Option<ApprovalMode>,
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
        terminal: Option<SessionTurnTerminal>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        steps_executed: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verification_attempts: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<TokenUsage>,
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<TurnId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<UserInputSource>,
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
    InstructionLoaded {
        source_kind: InstructionSourceKind,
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
        approval_mode: ApprovalMode,
    },
    ApprovalDecided {
        turn_id: TurnId,
        step_id: StepId,
        call_id: ToolCallId,
        tool_name: String,
        decision: ApprovalDecision,
        source: ApprovalDecisionSource,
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

    #[test]
    fn deserializes_legacy_user_input_and_turn_ended_without_new_optional_fields() {
        use hameo_protocol::TurnState;

        let legacy_input = r#"{
            "seq": 0,
            "timestamp_ms": 1,
            "schema_version": 1,
            "visibility": "model_eligible",
            "payload": {
                "type": "user_input",
                "message": { "role": "user", "parts": [{ "kind": "text", "text": "legacy" }] }
            }
        }"#;
        let parsed_input: SessionEventEnvelope =
            serde_json::from_str(legacy_input).expect("deserialize legacy user_input");
        assert!(matches!(
            parsed_input.payload,
            SessionEventPayload::UserInput {
                turn_id: None,
                source: None,
                ..
            }
        ));

        let legacy_ended = r#"{
            "seq": 1,
            "timestamp_ms": 2,
            "schema_version": 1,
            "visibility": "audit_only",
            "payload": {
                "type": "turn_ended",
                "turn_id": "turn_legacy",
                "final_state": "verified_complete",
                "reason": "done"
            }
        }"#;
        let parsed_ended: SessionEventEnvelope =
            serde_json::from_str(legacy_ended).expect("deserialize legacy turn_ended");
        assert!(matches!(
            parsed_ended.payload,
            SessionEventPayload::TurnEnded {
                final_state: TurnState::VerifiedComplete,
                terminal: None,
                steps_executed: None,
                verification_attempts: None,
                usage: None,
                ..
            }
        ));
    }

    #[test]
    fn roundtrips_m2_event_variants_and_enriched_turn_ended() {
        use hameo_llm::Message;
        use hameo_llm::Role;
        use hameo_llm::TokenUsage;
        use hameo_protocol::ApprovalDecision;
        use hameo_protocol::ApprovalDecisionSource;
        use hameo_protocol::ApprovalMode;
        use hameo_protocol::ApprovalScope;
        use hameo_protocol::EffectClass;
        use hameo_protocol::EffectDeclaration;
        use hameo_protocol::ErrorCode;
        use hameo_protocol::EventSeq;
        use hameo_protocol::FailureKind;
        use hameo_protocol::StepId;
        use hameo_protocol::ToolCallId;
        use hameo_protocol::TurnId;
        use hameo_protocol::TurnState;
        use hameo_protocol::VerificationVerdict;

        use super::InstructionSourceKind;
        use super::SchemaVersion;
        use super::SessionErrorInfo;
        use super::SessionTurnTerminal;
        use super::SessionVerificationFinding;
        use super::UserInputSource;
        use super::VisibilityScope;

        let turn_id = TurnId::generate();
        let step_id = StepId::generate();
        let call_id = ToolCallId::new("call-m2").expect("call id");
        let effect = EffectDeclaration {
            effect_class: EffectClass::IdempotentWrite,
            resource_scope: "workspace://a.txt".to_owned(),
            requires_idempotency_key: true,
        };

        let samples = vec![
            SessionEventPayload::UserInput {
                message: Message::text(Role::User, "steer check"),
                turn_id: Some(turn_id.clone()),
                source: Some(UserInputSource::Steer),
            },
            SessionEventPayload::TurnEnded {
                turn_id: turn_id.clone(),
                final_state: TurnState::VerificationFailed,
                reason: "failed verify".to_owned(),
                terminal: Some(SessionTurnTerminal::VerificationFailed {
                    summary: "missing test".to_owned(),
                    findings: vec![SessionVerificationFinding {
                        verifier_id: "effect_settled".to_owned(),
                        verdict: VerificationVerdict::Failed,
                        message: "test failed".to_owned(),
                        evidence: Some("exit 1".to_owned()),
                    }],
                }),
                steps_executed: Some(3),
                verification_attempts: Some(2),
                usage: Some(TokenUsage {
                    input_tokens: 120,
                    output_tokens: 45,
                    cached_input_tokens: Some(30),
                }),
            },
            SessionEventPayload::TurnEnded {
                turn_id: turn_id.clone(),
                final_state: TurnState::Failed,
                reason: "provider error".to_owned(),
                terminal: Some(SessionTurnTerminal::Failed {
                    reason: "rate limit".to_owned(),
                    error: Some(SessionErrorInfo {
                        code: ErrorCode::ProviderFailure,
                        kind: FailureKind::Retryable,
                    }),
                }),
                steps_executed: Some(1),
                verification_attempts: Some(0),
                usage: None,
            },
            SessionEventPayload::InstructionLoaded {
                source_kind: InstructionSourceKind::ProjectFile,
                source_locator: "AGENTS.md".to_owned(),
                digest: "sha256:deadbeef".to_owned(),
                content: "rules".to_owned(),
                order_index: 1,
            },
            SessionEventPayload::ApprovalRequested {
                turn_id: turn_id.clone(),
                step_id: step_id.clone(),
                call_id: call_id.clone(),
                tool_name: "write_file".to_owned(),
                summary: "write a.txt".to_owned(),
                effect,
                approval_mode: ApprovalMode::Ask,
            },
            SessionEventPayload::ApprovalDecided {
                turn_id: turn_id.clone(),
                step_id: step_id.clone(),
                call_id,
                tool_name: "write_file".to_owned(),
                decision: ApprovalDecision::AllowScope {
                    scope: ApprovalScope {
                        tool_name: "write_file".to_owned(),
                        path_prefix: Some("src/".to_owned()),
                        command_prefix: None,
                    },
                },
                source: ApprovalDecisionSource::ClientResponse,
            },
            SessionEventPayload::ContextCompacted {
                turn_id: Some(turn_id.clone()),
                replaced_from_seq: EventSeq::ZERO,
                replaced_to_seq: EventSeq::new(5),
                summary_source: "deterministic_local_v1".to_owned(),
                summary_text: "compacted summary".to_owned(),
                estimated_tokens_before: Some(4000),
                estimated_tokens_after: Some(600),
            },
            SessionEventPayload::ProviderRetry {
                turn_id,
                step_id,
                attempt: 1,
                max_attempts: 3,
                delay_ms: 1000,
                retry_after_ms: Some(1000),
                status_code: Some(429),
                reason: "too many requests".to_owned(),
                invalidated_stream: true,
            },
        ];

        for (idx, payload) in samples.into_iter().enumerate() {
            let env = SessionEventEnvelope {
                seq: EventSeq::new(u64::try_from(idx).expect("idx")),
                timestamp_ms: 1000 + u64::try_from(idx).expect("idx"),
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::AuditOnly,
                ignorable: false,
                payload,
            };
            let encoded = serde_json::to_string(&env).expect("serialize envelope");
            let decoded: SessionEventEnvelope =
                serde_json::from_str(&encoded).expect("deserialize envelope");
            assert_eq!(decoded, env);
        }
    }
}
