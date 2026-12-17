use hameo_context::ContextAssembler;
use hameo_context::ContextAssemblyOptions;
use hameo_context::ContextCurator;
use hameo_context::ContextError;
use hameo_llm::ContentPart;
use hameo_protocol::ErrorCode;
use hameo_protocol::FailureKind;
use hameo_protocol::ProtocolError;
use hameo_protocol::StepId;
use hameo_session::SessionEventEnvelope;
use hameo_session::SessionEventPayload;
use hameo_session::project_events;
use hameo_tools::ActivatedToolsProjection;
use hameo_tools::ToolCatalog;
use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

/// Module-local error type for offline replay and evaluation checks.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum EvalError {
    #[error("replay target session log is empty")]
    EmptyTrace,

    #[error(transparent)]
    Context(#[from] ContextError),
}

impl From<EvalError> for ProtocolError {
    fn from(err: EvalError) -> Self {
        match err {
            EvalError::EmptyTrace => Self::Boundary {
                code: ErrorCode::InvalidInput,
                kind: FailureKind::InvalidInput,
                message: err.to_string(),
            },
            EvalError::Context(e) => e.into(),
        }
    }
}

/// Difference observed when reconstructing a previously dispatched model request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayDiscrepancy {
    pub step_id: StepId,
    pub expected_message_count: usize,
    pub reconstructed_message_count: usize,
    pub detail: String,
}

/// Summary produced by [`DeterministicReplayChecker`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayCheckResult {
    pub steps_checked: usize,
    pub discrepancies: Vec<ReplayDiscrepancy>,
}

impl ReplayCheckResult {
    /// Returns `true` when every audited request matched its offline reconstruction.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.discrepancies.is_empty()
    }
}

/// Offline replay verifier proving recorded model requests can be reconstructed
/// deterministically from the session log without invoking live providers.
#[derive(Debug, Default)]
pub struct DeterministicReplayChecker;

impl DeterministicReplayChecker {
    /// Reconstructs model inputs at every [`SessionEventPayload::ModelRequestDispatched`]
    /// checkpoint in `events` and verifies message count consistency.
    ///
    /// # Errors
    /// Returns [`EvalError`] if `events` is empty or context assembly fails.
    pub fn verify_requests(
        &self,
        events: &[SessionEventEnvelope],
        assembler: &dyn ContextAssembler,
        curator: &dyn ContextCurator,
    ) -> Result<ReplayCheckResult, EvalError> {
        self.verify_requests_inner(events, assembler, curator, None)
    }

    /// Reconstructs model inputs and expected active tool order against `catalog` at every
    /// [`SessionEventPayload::ModelRequestDispatched`] checkpoint in `events`.
    ///
    /// # Errors
    /// Returns [`EvalError`] if `events` is empty or context assembly fails.
    pub fn verify_requests_with_catalog(
        &self,
        events: &[SessionEventEnvelope],
        assembler: &dyn ContextAssembler,
        curator: &dyn ContextCurator,
        catalog: &ToolCatalog,
    ) -> Result<ReplayCheckResult, EvalError> {
        self.verify_requests_inner(events, assembler, curator, Some(catalog))
    }

    fn verify_requests_inner(
        &self,
        events: &[SessionEventEnvelope],
        assembler: &dyn ContextAssembler,
        curator: &dyn ContextCurator,
        catalog: Option<&ToolCatalog>,
    ) -> Result<ReplayCheckResult, EvalError> {
        if events.is_empty() {
            return Err(EvalError::EmptyTrace);
        }

        let mut steps_checked = 0usize;
        let mut discrepancies = Vec::new();

        for (idx, event) in events.iter().enumerate() {
            if let SessionEventPayload::ModelRequestDispatched {
                step_id,
                call_spec,
                message_count,
                tool_names,
                cross_model_reasoning,
                reasoning_message_count,
                ..
            } = &event.payload
            {
                steps_checked += 1;
                let prefix = &events[..idx];
                let options = ContextAssemblyOptions {
                    target_model: Some(call_spec.identity()),
                    cross_model_reasoning: cross_model_reasoning.unwrap_or_default(),
                };
                let assembled = assembler.assemble_with_options(prefix, curator, &options)?;
                if assembled.messages.len() != *message_count {
                    discrepancies.push(ReplayDiscrepancy {
                        step_id: step_id.clone(),
                        expected_message_count: *message_count,
                        reconstructed_message_count: assembled.messages.len(),
                        detail: "reconstructed message count diverged from logged dispatch header"
                            .to_owned(),
                    });
                }
                if let Some(expected_reasoning) = reasoning_message_count {
                    let reconstructed_reasoning = assembled
                        .messages
                        .iter()
                        .filter(|msg| {
                            msg.parts
                                .iter()
                                .any(|part| matches!(part, ContentPart::Reasoning { .. }))
                        })
                        .count();
                    if reconstructed_reasoning != *expected_reasoning {
                        discrepancies.push(ReplayDiscrepancy {
                            step_id: step_id.clone(),
                            expected_message_count: *expected_reasoning,
                            reconstructed_message_count: reconstructed_reasoning,
                            detail: "reconstructed reasoning message count diverged from logged dispatch header".to_owned(),
                        });
                    }
                }
                if let Some(cat) = catalog {
                    let activated = project_events(prefix, ActivatedToolsProjection::new());
                    let reconstructed_names = cat.plan_for_step(&activated).tool_names();
                    if reconstructed_names != *tool_names {
                        discrepancies.push(ReplayDiscrepancy {
                            step_id: step_id.clone(),
                            expected_message_count: *message_count,
                            reconstructed_message_count: assembled.messages.len(),
                            detail: format!(
                                "reconstructed active tool plan {reconstructed_names:?} diverged from logged tool_names {tool_names:?}"
                            ),
                        });
                    }
                }
            }
        }

        Ok(ReplayCheckResult {
            steps_checked,
            discrepancies,
        })
    }
}

#[cfg(test)]
mod tests {
    use hameo_context::AcceptEligibleCurator;
    use hameo_context::LinearContextAssembler;
    use hameo_llm::CrossModelReasoningPolicy;
    use hameo_llm::FinishReason;
    use hameo_llm::Message;
    use hameo_llm::ModelCallOptions;
    use hameo_llm::ModelCallSpec;
    use hameo_llm::ModelProtocolFamily;
    use hameo_llm::Role;
    use hameo_protocol::EventSeq;
    use hameo_protocol::StepId;
    use hameo_protocol::TurnId;
    use hameo_session::SchemaVersion;
    use hameo_session::SessionEventEnvelope;
    use hameo_session::SessionEventPayload;
    use hameo_session::VisibilityScope;

    use super::DeterministicReplayChecker;

    #[test]
    fn detects_clean_replay_and_divergence() {
        let turn_id = TurnId::generate();
        let step_id = StepId::generate();
        let call_spec = ModelCallSpec {
            provider_id: "mock".to_owned(),
            protocol_family: Some(ModelProtocolFamily::Custom("mock".to_owned())),
            model: "mock-model".to_owned(),
            max_output_tokens: 1024,
            options: ModelCallOptions::default(),
        };

        let clean_events = vec![
            SessionEventEnvelope {
                seq: EventSeq::ZERO,
                timestamp_ms: 1,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::ModelEligible,
                ignorable: false,
                payload: SessionEventPayload::UserInput {
                    message: Message::text(Role::User, "hello"),
                    turn_id: None,
                    source: None,
                },
            },
            SessionEventEnvelope {
                seq: EventSeq::new(1),
                timestamp_ms: 2,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::AuditOnly,
                ignorable: false,
                payload: SessionEventPayload::ModelRequestDispatched {
                    turn_id: turn_id.clone(),
                    step_id: step_id.clone(),
                    call_spec: Box::new(call_spec.clone()),
                    message_count: 1,
                    tool_names: Vec::new(),
                    cross_model_reasoning: Some(CrossModelReasoningPolicy::Drop),
                    reasoning_message_count: Some(0),
                },
            },
        ];

        let checker = DeterministicReplayChecker;
        let clean = checker
            .verify_requests(
                &clean_events,
                &LinearContextAssembler,
                &AcceptEligibleCurator,
            )
            .expect("verify clean replay");
        assert!(clean.is_clean());
        assert_eq!(clean.steps_checked, 1);

        let drifted_events = vec![
            clean_events[0].clone(),
            SessionEventEnvelope {
                seq: EventSeq::new(1),
                timestamp_ms: 2,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::AuditOnly,
                ignorable: false,
                payload: SessionEventPayload::ModelRequestDispatched {
                    turn_id,
                    step_id,
                    call_spec: Box::new(call_spec),
                    message_count: 2,
                    tool_names: Vec::new(),
                    cross_model_reasoning: Some(CrossModelReasoningPolicy::Drop),
                    reasoning_message_count: Some(0),
                },
            },
        ];
        let drifted = checker
            .verify_requests(
                &drifted_events,
                &LinearContextAssembler,
                &AcceptEligibleCurator,
            )
            .expect("verify drifted replay");
        assert!(!drifted.is_clean());
        assert_eq!(drifted.discrepancies.len(), 1);
    }

    #[test]
    fn verifies_reasoning_message_count_across_model_switches() {
        let turn_id = TurnId::generate();
        let step_a = StepId::generate();
        let step_b = StepId::generate();
        let spec_a = ModelCallSpec {
            provider_id: "provider-a".to_owned(),
            protocol_family: Some(ModelProtocolFamily::OpenAiChatCompletions),
            model: "model-a".to_owned(),
            max_output_tokens: 1024,
            options: ModelCallOptions::default(),
        };
        let spec_b = ModelCallSpec {
            provider_id: "provider-b".to_owned(),
            protocol_family: Some(ModelProtocolFamily::AnthropicMessages),
            model: "model-b".to_owned(),
            max_output_tokens: 1024,
            options: ModelCallOptions::default(),
        };

        let events = vec![
            SessionEventEnvelope {
                seq: EventSeq::ZERO,
                timestamp_ms: 1,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::ModelEligible,
                ignorable: false,
                payload: SessionEventPayload::UserInput {
                    message: Message::text(Role::User, "hello"),
                    turn_id: None,
                    source: None,
                },
            },
            SessionEventEnvelope {
                seq: EventSeq::new(1),
                timestamp_ms: 2,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::ModelEligible,
                ignorable: false,
                payload: SessionEventPayload::AssistantOutput {
                    turn_id: turn_id.clone(),
                    step_id: step_a.clone(),
                    message: Message::text(Role::Assistant, "step a"),
                    reasoning: Some("model a reasoning".to_owned()),
                    reasoning_meta: None,
                    origin: Some(spec_a.identity()),
                    refusal: None,
                    provider_response_id: None,
                    usage: None,
                    finish_reason: FinishReason::Stop,
                },
            },
            SessionEventEnvelope {
                seq: EventSeq::new(2),
                timestamp_ms: 3,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::AuditOnly,
                ignorable: false,
                payload: SessionEventPayload::ModelRequestDispatched {
                    turn_id: turn_id.clone(),
                    step_id: step_a,
                    call_spec: Box::new(spec_a),
                    message_count: 2,
                    tool_names: Vec::new(),
                    cross_model_reasoning: Some(CrossModelReasoningPolicy::Drop),
                    reasoning_message_count: Some(1),
                },
            },
            SessionEventEnvelope {
                seq: EventSeq::new(3),
                timestamp_ms: 4,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::AuditOnly,
                ignorable: false,
                payload: SessionEventPayload::ModelRequestDispatched {
                    turn_id: turn_id.clone(),
                    step_id: step_b.clone(),
                    call_spec: Box::new(spec_b.clone()),
                    message_count: 2,
                    tool_names: Vec::new(),
                    cross_model_reasoning: Some(CrossModelReasoningPolicy::Drop),
                    reasoning_message_count: Some(0),
                },
            },
        ];

        let checker = DeterministicReplayChecker;
        let clean = checker
            .verify_requests(&events, &LinearContextAssembler, &AcceptEligibleCurator)
            .expect("verify clean cross-model replay");
        assert!(clean.is_clean());
        assert_eq!(clean.steps_checked, 2);

        let mut drifted_events = events;
        drifted_events[3].payload = SessionEventPayload::ModelRequestDispatched {
            turn_id,
            step_id: step_b,
            call_spec: Box::new(spec_b),
            message_count: 2,
            tool_names: Vec::new(),
            cross_model_reasoning: Some(CrossModelReasoningPolicy::Drop),
            reasoning_message_count: Some(1),
        };
        let drifted = checker
            .verify_requests(
                &drifted_events,
                &LinearContextAssembler,
                &AcceptEligibleCurator,
            )
            .expect("verify drifted reasoning replay");
        assert!(!drifted.is_clean());
        assert_eq!(drifted.discrepancies.len(), 1);
        assert!(drifted.discrepancies[0].detail.contains("reasoning"));
    }

    #[test]
    fn verifies_active_tool_plan_and_detects_tool_order_drift() {
        use std::sync::Arc;

        use hameo_protocol::BoxFuture;
        use hameo_protocol::CancellationToken;
        use hameo_protocol::EffectClass;
        use hameo_protocol::EffectDeclaration;
        use hameo_tools::TOOL_SEARCH_NAME;
        use hameo_tools::ToolCallContext;
        use hameo_tools::ToolCatalog;
        use hameo_tools::ToolError;
        use hameo_tools::ToolExecutionOutput;
        use hameo_tools::ToolExecutionRequest;
        use hameo_tools::ToolHandler;
        use hameo_tools::ToolRegistrationOptions;
        use hameo_tools::ToolSpec;

        struct Stub(ToolSpec);
        impl ToolHandler for Stub {
            fn spec(&self) -> &ToolSpec {
                &self.0
            }

            fn execute<'a>(
                &'a self,
                _ctx: &'a ToolCallContext,
                _request: &'a ToolExecutionRequest,
                _cancel: &'a CancellationToken,
            ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
                Box::pin(std::future::ready(Ok(ToolExecutionOutput::text("ok"))))
            }
        }

        let make = |name: &str| {
            Arc::new(Stub(ToolSpec {
                name: name.to_owned(),
                description: format!("{name} description"),
                parameters_schema: serde_json::json!({"type": "object"}),
                effect: EffectDeclaration {
                    effect_class: EffectClass::ReadOnly,
                    resource_scope: "test".to_owned(),
                    requires_idempotency_key: false,
                },
                strict: None,
            }))
        };

        let mut catalog = ToolCatalog::new();
        catalog
            .register_with_options(
                make("always_tool"),
                ToolRegistrationOptions::always_loaded().with_namespace("core"),
            )
            .expect("always_tool");
        catalog
            .register_with_options(
                make("zeta_tool"),
                ToolRegistrationOptions::deferred().with_namespace("ops"),
            )
            .expect("zeta_tool");
        catalog
            .register_with_options(
                make("alpha_tool"),
                ToolRegistrationOptions::deferred().with_namespace("ops"),
            )
            .expect("alpha_tool");

        let turn_id = TurnId::generate();
        let step1 = StepId::generate();
        let step2 = StepId::generate();
        let step3 = StepId::generate();
        let call_spec = ModelCallSpec {
            provider_id: "mock".to_owned(),
            protocol_family: Some(ModelProtocolFamily::Custom("mock".to_owned())),
            model: "mock-model".to_owned(),
            max_output_tokens: 1024,
            options: ModelCallOptions::default(),
        };

        let events = vec![
            SessionEventEnvelope {
                seq: EventSeq::ZERO,
                timestamp_ms: 1,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::ModelEligible,
                ignorable: false,
                payload: SessionEventPayload::UserInput {
                    message: Message::text(Role::User, "hello"),
                    turn_id: None,
                    source: None,
                },
            },
            SessionEventEnvelope {
                seq: EventSeq::new(1),
                timestamp_ms: 2,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::AuditOnly,
                ignorable: false,
                payload: SessionEventPayload::ModelRequestDispatched {
                    turn_id: turn_id.clone(),
                    step_id: step1.clone(),
                    call_spec: Box::new(call_spec.clone()),
                    message_count: 1,
                    tool_names: vec!["always_tool".to_owned(), TOOL_SEARCH_NAME.to_owned()],
                    cross_model_reasoning: Some(CrossModelReasoningPolicy::Drop),
                    reasoning_message_count: Some(0),
                },
            },
            SessionEventEnvelope {
                seq: EventSeq::new(2),
                timestamp_ms: 3,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::AuditOnly,
                ignorable: false,
                payload: SessionEventPayload::ToolsActivated {
                    turn_id: turn_id.clone(),
                    step_id: step1,
                    tool_names: vec!["zeta_tool".to_owned()],
                    query: Some("zeta".to_owned()),
                },
            },
            SessionEventEnvelope {
                seq: EventSeq::new(3),
                timestamp_ms: 4,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::AuditOnly,
                ignorable: false,
                payload: SessionEventPayload::ModelRequestDispatched {
                    turn_id: turn_id.clone(),
                    step_id: step2.clone(),
                    call_spec: Box::new(call_spec.clone()),
                    message_count: 1,
                    tool_names: vec![
                        "always_tool".to_owned(),
                        TOOL_SEARCH_NAME.to_owned(),
                        "zeta_tool".to_owned(),
                    ],
                    cross_model_reasoning: Some(CrossModelReasoningPolicy::Drop),
                    reasoning_message_count: Some(0),
                },
            },
            SessionEventEnvelope {
                seq: EventSeq::new(4),
                timestamp_ms: 5,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::AuditOnly,
                ignorable: false,
                payload: SessionEventPayload::ToolsActivated {
                    turn_id: turn_id.clone(),
                    step_id: step2,
                    tool_names: vec!["alpha_tool".to_owned()],
                    query: Some("alpha".to_owned()),
                },
            },
            SessionEventEnvelope {
                seq: EventSeq::new(5),
                timestamp_ms: 6,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::AuditOnly,
                ignorable: false,
                payload: SessionEventPayload::ModelRequestDispatched {
                    turn_id: turn_id.clone(),
                    step_id: step3.clone(),
                    call_spec: Box::new(call_spec.clone()),
                    message_count: 1,
                    tool_names: vec![
                        "always_tool".to_owned(),
                        TOOL_SEARCH_NAME.to_owned(),
                        "zeta_tool".to_owned(),
                        "alpha_tool".to_owned(),
                    ],
                    cross_model_reasoning: Some(CrossModelReasoningPolicy::Drop),
                    reasoning_message_count: Some(0),
                },
            },
        ];

        let checker = DeterministicReplayChecker;
        let clean = checker
            .verify_requests_with_catalog(
                &events,
                &LinearContextAssembler,
                &AcceptEligibleCurator,
                &catalog,
            )
            .expect("clean catalog replay");
        assert!(clean.is_clean(), "{:?}", clean.discrepancies);
        assert_eq!(clean.steps_checked, 3);

        // Re-sorting activated tools alphabetically violates prompt-cache prefix order.
        let mut reordered = events.clone();
        reordered[5].payload = SessionEventPayload::ModelRequestDispatched {
            turn_id: turn_id.clone(),
            step_id: step3.clone(),
            call_spec: Box::new(call_spec.clone()),
            message_count: 1,
            tool_names: vec![
                "always_tool".to_owned(),
                TOOL_SEARCH_NAME.to_owned(),
                "alpha_tool".to_owned(),
                "zeta_tool".to_owned(),
            ],
            cross_model_reasoning: Some(CrossModelReasoningPolicy::Drop),
            reasoning_message_count: Some(0),
        };
        let order_drift = checker
            .verify_requests_with_catalog(
                &reordered,
                &LinearContextAssembler,
                &AcceptEligibleCurator,
                &catalog,
            )
            .expect("order drift replay");
        assert!(!order_drift.is_clean());
        assert_eq!(order_drift.discrepancies.len(), 1);
        assert!(order_drift.discrepancies[0].detail.contains("tool_names"));

        // Injecting an unactivated deferred tool at Step 1 must also be flagged.
        let mut unactivated_leak = events;
        unactivated_leak[1].payload = SessionEventPayload::ModelRequestDispatched {
            turn_id,
            step_id: step3,
            call_spec: Box::new(call_spec),
            message_count: 1,
            tool_names: vec![
                "always_tool".to_owned(),
                TOOL_SEARCH_NAME.to_owned(),
                "zeta_tool".to_owned(),
            ],
            cross_model_reasoning: Some(CrossModelReasoningPolicy::Drop),
            reasoning_message_count: Some(0),
        };
        let leak_drift = checker
            .verify_requests_with_catalog(
                &unactivated_leak,
                &LinearContextAssembler,
                &AcceptEligibleCurator,
                &catalog,
            )
            .expect("unactivated leak replay");
        assert!(!leak_drift.is_clean());
        assert_eq!(leak_drift.discrepancies.len(), 1);
    }

    #[test]
    fn replays_instruction_updates_compaction_steer_and_audit_only_m2_events_cleanly() {
        use hameo_protocol::ApprovalDecision;
        use hameo_protocol::ApprovalDecisionSource;
        use hameo_protocol::ApprovalMode;
        use hameo_protocol::EffectClass;
        use hameo_protocol::EffectDeclaration;
        use hameo_protocol::ToolCallId;
        use hameo_session::InstructionSourceKind;
        use hameo_session::UserInputSource;

        let turn1 = TurnId::generate();
        let turn2 = TurnId::generate();
        let step1 = StepId::generate();
        let step2 = StepId::generate();
        let step3 = StepId::generate();
        let call_spec = ModelCallSpec {
            provider_id: "mock".to_owned(),
            protocol_family: Some(ModelProtocolFamily::Custom("mock".to_owned())),
            model: "mock-model".to_owned(),
            max_output_tokens: 1024,
            options: ModelCallOptions::default(),
        };

        let make = |seq: u64, visibility: VisibilityScope, payload: SessionEventPayload| {
            SessionEventEnvelope {
                seq: EventSeq::new(seq),
                timestamp_ms: seq + 1,
                schema_version: SchemaVersion::CURRENT,
                visibility,
                ignorable: false,
                payload,
            }
        };

        let events = vec![
            // seq 0..=1: initial system + project instruction
            make(
                0,
                VisibilityScope::ModelEligible,
                SessionEventPayload::InstructionLoaded {
                    source_kind: InstructionSourceKind::SystemPrompt,
                    source_locator: "config:system_prompt".to_owned(),
                    digest: "sha256:sys".to_owned(),
                    content: "System instruction".to_owned(),
                    order_index: 0,
                },
            ),
            make(
                1,
                VisibilityScope::ModelEligible,
                SessionEventPayload::InstructionLoaded {
                    source_kind: InstructionSourceKind::ProjectFile,
                    source_locator: "/repo/AGENTS.md".to_owned(),
                    digest: "sha256:p1".to_owned(),
                    content: "Agents v1".to_owned(),
                    order_index: 1,
                },
            ),
            make(
                2,
                VisibilityScope::ModelEligible,
                SessionEventPayload::UserInput {
                    message: Message::text(Role::User, "turn 1 prompt"),
                    turn_id: Some(turn1.clone()),
                    source: Some(UserInputSource::Initial),
                },
            ),
            // seq 3..=5: AuditOnly provider retry + approval requested/decided (must NOT enter model messages)
            make(
                3,
                VisibilityScope::AuditOnly,
                SessionEventPayload::ProviderRetry {
                    turn_id: turn1.clone(),
                    step_id: step1.clone(),
                    attempt: 1,
                    max_attempts: 3,
                    delay_ms: 1000,
                    retry_after_ms: Some(1000),
                    status_code: Some(429),
                    reason: "429 rate limited".to_owned(),
                    invalidated_stream: false,
                },
            ),
            make(
                4,
                VisibilityScope::AuditOnly,
                SessionEventPayload::ApprovalRequested {
                    turn_id: turn1.clone(),
                    step_id: step1.clone(),
                    call_id: ToolCallId::new("c1").expect("c1"),
                    tool_name: "write_file".to_owned(),
                    summary: "write a.txt".to_owned(),
                    effect: EffectDeclaration {
                        effect_class: EffectClass::IdempotentWrite,
                        resource_scope: "workspace:fs".to_owned(),
                        requires_idempotency_key: true,
                    },
                    approval_mode: ApprovalMode::Ask,
                },
            ),
            make(
                5,
                VisibilityScope::AuditOnly,
                SessionEventPayload::ApprovalDecided {
                    turn_id: turn1.clone(),
                    step_id: step1.clone(),
                    call_id: ToolCallId::new("c1").expect("c1"),
                    tool_name: "write_file".to_owned(),
                    decision: ApprovalDecision::AllowOnce,
                    source: ApprovalDecisionSource::ClientResponse,
                },
            ),
            // Step 1 dispatch: 2 active instructions + 1 user input = 3 messages
            make(
                6,
                VisibilityScope::AuditOnly,
                SessionEventPayload::ModelRequestDispatched {
                    turn_id: turn1.clone(),
                    step_id: step1.clone(),
                    call_spec: Box::new(call_spec.clone()),
                    message_count: 3,
                    tool_names: Vec::new(),
                    cross_model_reasoning: Some(CrossModelReasoningPolicy::Drop),
                    reasoning_message_count: Some(0),
                },
            ),
            make(
                7,
                VisibilityScope::ModelEligible,
                SessionEventPayload::AssistantOutput {
                    turn_id: turn1.clone(),
                    step_id: step1,
                    message: Message::text(Role::Assistant, "turn 1 reply"),
                    reasoning: None,
                    reasoning_meta: None,
                    origin: None,
                    refusal: None,
                    provider_response_id: None,
                    usage: None,
                    finish_reason: FinishReason::Stop,
                },
            ),
            // Mid-turn steer injected before step 2 -> 2 instructions + seq 2 + seq 7 + seq 8 = 5 messages
            make(
                8,
                VisibilityScope::ModelEligible,
                SessionEventPayload::UserInput {
                    message: Message::text(Role::User, "mid-turn steer"),
                    turn_id: Some(turn1.clone()),
                    source: Some(UserInputSource::Steer),
                },
            ),
            make(
                9,
                VisibilityScope::AuditOnly,
                SessionEventPayload::ModelRequestDispatched {
                    turn_id: turn1,
                    step_id: step2.clone(),
                    call_spec: Box::new(call_spec.clone()),
                    message_count: 5,
                    tool_names: Vec::new(),
                    cross_model_reasoning: Some(CrossModelReasoningPolicy::Drop),
                    reasoning_message_count: Some(0),
                },
            ),
            make(
                10,
                VisibilityScope::ModelEligible,
                SessionEventPayload::AssistantOutput {
                    turn_id: turn2.clone(),
                    step_id: step2,
                    message: Message::text(Role::Assistant, "turn 1 steer reply"),
                    reasoning: None,
                    reasoning_meta: None,
                    origin: None,
                    refusal: None,
                    provider_response_id: None,
                    usage: None,
                    finish_reason: FinishReason::Stop,
                },
            ),
            // Turn 2 updates AGENTS.md (supersedes seq 1, still 2 active instructions) and compacts 2..=8
            make(
                11,
                VisibilityScope::ModelEligible,
                SessionEventPayload::InstructionLoaded {
                    source_kind: InstructionSourceKind::ProjectFile,
                    source_locator: "/repo/AGENTS.md".to_owned(),
                    digest: "sha256:p2".to_owned(),
                    content: "Agents v2".to_owned(),
                    order_index: 1,
                },
            ),
            make(
                12,
                VisibilityScope::ModelEligible,
                SessionEventPayload::UserInput {
                    message: Message::text(Role::User, "turn 2 prompt"),
                    turn_id: Some(turn2.clone()),
                    source: Some(UserInputSource::Initial),
                },
            ),
            make(
                13,
                VisibilityScope::ModelEligible,
                SessionEventPayload::ContextCompacted {
                    turn_id: Some(turn2.clone()),
                    replaced_from_seq: EventSeq::new(2),
                    replaced_to_seq: EventSeq::new(8),
                    summary_source: "deterministic_local_v1".to_owned(),
                    summary_text: "Compacted 2..=8".to_owned(),
                    estimated_tokens_before: Some(200),
                    estimated_tokens_after: Some(60),
                },
            ),
            // Step 3 dispatch: 2 active instructions + 1 summary + seq 10 + seq 12 = 5 messages
            make(
                14,
                VisibilityScope::AuditOnly,
                SessionEventPayload::ModelRequestDispatched {
                    turn_id: turn2.clone(),
                    step_id: step3.clone(),
                    call_spec: Box::new(call_spec.clone()),
                    message_count: 5,
                    tool_names: Vec::new(),
                    cross_model_reasoning: Some(CrossModelReasoningPolicy::Drop),
                    reasoning_message_count: Some(0),
                },
            ),
        ];

        let checker = DeterministicReplayChecker;
        let clean = checker
            .verify_requests(&events, &LinearContextAssembler, &AcceptEligibleCurator)
            .expect("clean M2 replay");
        assert!(clean.is_clean(), "{:?}", clean.discrepancies);
        assert_eq!(clean.steps_checked, 3);

        // Drift in message_count after instruction update / compaction must be detected.
        let mut drifted = events;
        drifted[14].payload = SessionEventPayload::ModelRequestDispatched {
            turn_id: turn2,
            step_id: step3,
            call_spec: Box::new(call_spec),
            message_count: 6,
            tool_names: Vec::new(),
            cross_model_reasoning: Some(CrossModelReasoningPolicy::Drop),
            reasoning_message_count: Some(0),
        };
        let drift_res = checker
            .verify_requests(&drifted, &LinearContextAssembler, &AcceptEligibleCurator)
            .expect("drift replay");
        assert!(!drift_res.is_clean());
        assert_eq!(drift_res.discrepancies.len(), 1);
    }
}
