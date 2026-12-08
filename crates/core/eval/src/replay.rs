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
}
