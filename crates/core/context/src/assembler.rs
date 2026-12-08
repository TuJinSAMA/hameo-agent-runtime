use std::collections::BTreeSet;

use hameo_llm::ContentPart;
use hameo_llm::CrossModelReasoningPolicy;
use hameo_llm::Message;
use hameo_llm::ModelIdentity;
use hameo_llm::ReasoningMeta;
use hameo_llm::Role;
use hameo_llm::ToolResultPart;
use hameo_protocol::EventSeq;
use hameo_protocol::ToolCallId;
use hameo_session::SessionEventEnvelope;
use hameo_session::SessionEventPayload;
use hameo_session::VisibilityScope;

use crate::curator::ContextCurator;
use crate::curator::ContextError;
use crate::curator::ContextItemSource;
use crate::curator::ContextSelectionRecord;

/// Target-model and cross-model reasoning policy applied during context assembly.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContextAssemblyOptions {
    pub target_model: Option<ModelIdentity>,
    pub cross_model_reasoning: CrossModelReasoningPolicy,
}

/// Finalized model message list together with traceable per-source provenance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssembledContext {
    pub messages: Vec<Message>,
    pub provenance: Vec<ContextSelectionRecord>,
}

/// Seam responsible for projecting curated session logs into model messages.
pub trait ContextAssembler: Send + Sync {
    /// Projects `events` into an [`AssembledContext`] under `curator` guidance using default options.
    ///
    /// # Errors
    /// Returns [`ContextError`] if curation directives reference nonexistent sequences
    /// or assembly fails.
    fn assemble(
        &self,
        events: &[SessionEventEnvelope],
        curator: &dyn ContextCurator,
    ) -> Result<AssembledContext, ContextError> {
        self.assemble_with_options(events, curator, &ContextAssemblyOptions::default())
    }

    /// Projects `events` into an [`AssembledContext`] using explicit target-model isolation options.
    ///
    /// # Errors
    /// Returns [`ContextError`] if curation directives reference nonexistent sequences
    /// or assembly fails.
    fn assemble_with_options(
        &self,
        events: &[SessionEventEnvelope],
        curator: &dyn ContextCurator,
        options: &ContextAssemblyOptions,
    ) -> Result<AssembledContext, ContextError>;
}

/// Deterministic linear baseline assembler respecting [`VisibilityScope`] boundaries.
#[derive(Debug, Default)]
pub struct LinearContextAssembler;

impl ContextAssembler for LinearContextAssembler {
    fn assemble_with_options(
        &self,
        events: &[SessionEventEnvelope],
        curator: &dyn ContextCurator,
        options: &ContextAssemblyOptions,
    ) -> Result<AssembledContext, ContextError> {
        let directive = curator.curate(events)?;
        let known_seqs: BTreeSet<EventSeq> = events.iter().map(|ev| ev.seq).collect();

        let allow_set: Option<BTreeSet<EventSeq>> = match directive.include_seqs {
            Some(seqs) => {
                for seq in &seqs {
                    if !known_seqs.contains(seq) {
                        return Err(ContextError::UnknownSequence(*seq));
                    }
                }
                Some(seqs.into_iter().collect())
            }
            None => None,
        };
        let drop_set: BTreeSet<EventSeq> = directive.dropped_seqs.into_iter().collect();

        let mut messages = Vec::new();
        let mut provenance = Vec::new();
        let mut seen_tool_results: BTreeSet<ToolCallId> = BTreeSet::new();

        for event in events {
            // Hard visibility boundary: AuditOnly events never enter model requests,
            // regardless of what a dynamic curator requested.
            if event.visibility == VisibilityScope::AuditOnly {
                provenance.push(ContextSelectionRecord {
                    source: ContextItemSource::SessionEvent(event.seq),
                    included: false,
                    reason: "excluded by VisibilityScope::AuditOnly boundary".to_owned(),
                });
                continue;
            }

            let permitted_by_curator = allow_set
                .as_ref()
                .is_none_or(|allowed| allowed.contains(&event.seq))
                && !drop_set.contains(&event.seq);

            if !permitted_by_curator {
                provenance.push(ContextSelectionRecord {
                    source: ContextItemSource::SessionEvent(event.seq),
                    included: false,
                    reason: format!("excluded by curator `{}`", directive.curator_id),
                });
                continue;
            }

            if let SessionEventPayload::ToolSettled { call_id, .. } = &event.payload
                && !seen_tool_results.insert(call_id.clone())
            {
                provenance.push(ContextSelectionRecord {
                    source: ContextItemSource::SessionEvent(event.seq),
                    included: false,
                    reason: format!("deduplicated duplicate ToolSettled for call `{call_id}`"),
                });
                continue;
            }

            if let Some((msg, note)) = event_to_message(event, options) {
                let reason = match note {
                    Some(detail) => {
                        format!("admitted by curator `{}` ({detail})", directive.curator_id)
                    }
                    None => format!("admitted by curator `{}`", directive.curator_id),
                };
                messages.push(msg);
                provenance.push(ContextSelectionRecord {
                    source: ContextItemSource::SessionEvent(event.seq),
                    included: true,
                    reason,
                });
                if let SessionEventPayload::ToolSettled { parts, .. } = &event.payload {
                    for part in parts {
                        if let ToolResultPart::Evidence(ev) = part {
                            provenance.push(ContextSelectionRecord {
                                source: ContextItemSource::Evidence(ev.clone()),
                                included: true,
                                reason: format!(
                                    "referenced by ToolSettled seq {} via curator `{}`",
                                    event.seq, directive.curator_id
                                ),
                            });
                        }
                    }
                }
            }
        }

        Ok(AssembledContext {
            messages,
            provenance,
        })
    }
}

fn non_empty_meta(meta: Option<&ReasoningMeta>) -> Option<ReasoningMeta> {
    meta.filter(|m| !m.is_empty()).cloned()
}

fn strip_opaque_from_meta(meta: Option<ReasoningMeta>) -> Option<ReasoningMeta> {
    meta.and_then(|mut m| {
        m.opaque.clear();
        (!m.is_empty()).then_some(m)
    })
}

fn project_assistant_output(
    message: &Message,
    reasoning: Option<&String>,
    reasoning_meta: Option<&ReasoningMeta>,
    origin: Option<&ModelIdentity>,
    options: &ContextAssemblyOptions,
) -> (Message, Option<&'static str>) {
    let mut msg = message.clone();
    let target = options.target_model.as_ref();

    let is_untargeted_or_same_model = match (target, origin) {
        (None, _) => true,
        (Some(t), Some(o)) => t == o,
        (Some(_), None) => false,
    };

    if is_untargeted_or_same_model {
        let has_reasoning = msg
            .parts
            .iter()
            .any(|p| matches!(p, ContentPart::Reasoning { .. }));
        if !has_reasoning {
            let text = reasoning.map_or("", String::as_str);
            let meta = non_empty_meta(reasoning_meta);
            let has_opaque = meta.as_ref().is_some_and(|m| !m.opaque.is_empty());
            if !text.is_empty() || has_opaque {
                msg.parts.insert(
                    0,
                    ContentPart::Reasoning {
                        text: text.to_owned(),
                        meta,
                    },
                );
            }
        }
        return (msg, None);
    }

    if origin.is_none() {
        let mut stripped_opaque = reasoning_meta.is_some_and(|m| !m.opaque.is_empty());
        let mut sanitized = Vec::with_capacity(msg.parts.len());
        for part in msg.parts {
            match part {
                ContentPart::Reasoning { text, meta } => {
                    if meta.as_ref().is_some_and(|m| !m.opaque.is_empty()) {
                        stripped_opaque = true;
                    }
                    let stripped = strip_opaque_from_meta(meta);
                    if !text.is_empty() {
                        sanitized.push(ContentPart::Reasoning {
                            text,
                            meta: stripped,
                        });
                    }
                }
                other => sanitized.push(other),
            }
        }
        msg.parts = sanitized;
        if !msg
            .parts
            .iter()
            .any(|p| matches!(p, ContentPart::Reasoning { .. }))
            && let Some(text) = reasoning.filter(|r| !r.is_empty())
        {
            let meta = strip_opaque_from_meta(reasoning_meta.cloned());
            msg.parts.insert(
                0,
                ContentPart::Reasoning {
                    text: text.clone(),
                    meta,
                },
            );
        }
        let note = stripped_opaque.then_some("legacy untagged opaque reasoning stripped");
        return (msg, note);
    }

    let had_reasoning = reasoning.is_some_and(|r| !r.is_empty())
        || reasoning_meta.is_some_and(|m| !m.is_empty())
        || msg
            .parts
            .iter()
            .any(|p| matches!(p, ContentPart::Reasoning { .. }));

    match options.cross_model_reasoning {
        CrossModelReasoningPolicy::Drop => {
            msg.parts
                .retain(|p| !matches!(p, ContentPart::Reasoning { .. }));
            let note = had_reasoning.then_some("cross-model reasoning dropped");
            (msg, note)
        }
        CrossModelReasoningPolicy::ReadableTextOnly => {
            let mut sanitized = Vec::with_capacity(msg.parts.len());
            for part in msg.parts {
                match part {
                    ContentPart::Reasoning { text, .. } => {
                        if !text.is_empty() {
                            sanitized.push(ContentPart::Reasoning { text, meta: None });
                        }
                    }
                    other => sanitized.push(other),
                }
            }
            msg.parts = sanitized;
            if !msg
                .parts
                .iter()
                .any(|p| matches!(p, ContentPart::Reasoning { .. }))
                && let Some(text) = reasoning.filter(|r| !r.is_empty())
            {
                msg.parts.insert(
                    0,
                    ContentPart::Reasoning {
                        text: text.clone(),
                        meta: None,
                    },
                );
            }
            let note = had_reasoning.then_some("cross-model reasoning metadata stripped");
            (msg, note)
        }
    }
}

fn event_to_message(
    event: &SessionEventEnvelope,
    options: &ContextAssemblyOptions,
) -> Option<(Message, Option<&'static str>)> {
    match &event.payload {
        SessionEventPayload::UserInput { message }
        | SessionEventPayload::VerificationFeedback { message, .. } => {
            Some((message.clone(), None))
        }
        SessionEventPayload::AssistantOutput {
            message,
            reasoning,
            reasoning_meta,
            origin,
            ..
        } => Some(project_assistant_output(
            message,
            reasoning.as_ref(),
            reasoning_meta.as_ref(),
            origin.as_ref(),
            options,
        )),
        SessionEventPayload::ReasoningEffortChanged {
            origin,
            previous,
            effort,
            ..
        } => {
            let include = match (&options.target_model, origin) {
                (None, _) => true,
                (Some(target), Some(orig)) => target == orig,
                (Some(_), None) => false,
            };
            include.then(|| {
                (
                    Message::effort_change(previous.clone(), effort.clone()),
                    Some("same-model reasoning effort change"),
                )
            })
        }
        SessionEventPayload::ToolSettled {
            call_id,
            content,
            parts,
            is_error,
            ..
        } => Some((
            Message {
                role: Role::Tool,
                parts: vec![ContentPart::ToolResult {
                    call_id: call_id.clone(),
                    content: content.clone(),
                    parts: parts.clone(),
                    is_error: *is_error,
                }],
            },
            None,
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use hameo_llm::Message;
    use hameo_llm::Role;
    use hameo_protocol::EventSeq;
    use hameo_session::SchemaVersion;
    use hameo_session::SessionEventEnvelope;
    use hameo_session::SessionEventPayload;
    use hameo_session::VisibilityScope;

    use super::ContextAssembler;
    use super::LinearContextAssembler;
    use crate::curator::ContextCurator;
    use crate::curator::ContextError;
    use crate::curator::CurationDirective;

    struct OverPermissiveCurator;

    impl ContextCurator for OverPermissiveCurator {
        fn curator_id(&self) -> &str {
            "over_permissive"
        }

        fn curate(
            &self,
            events: &[SessionEventEnvelope],
        ) -> Result<CurationDirective, ContextError> {
            Ok(CurationDirective {
                curator_id: self.curator_id().to_owned(),
                include_seqs: Some(events.iter().map(|e| e.seq).collect()),
                dropped_seqs: Vec::new(),
                rationale: "try to include everything".to_owned(),
            })
        }
    }

    #[test]
    fn audit_only_events_never_leak_into_model_context() {
        let events = vec![
            SessionEventEnvelope {
                seq: EventSeq::ZERO,
                timestamp_ms: 1,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::AuditOnly,
                ignorable: false,
                payload: SessionEventPayload::UserInput {
                    message: Message::text(Role::User, "secret audit input"),
                },
            },
            SessionEventEnvelope {
                seq: EventSeq::new(1),
                timestamp_ms: 2,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::ModelEligible,
                ignorable: false,
                payload: SessionEventPayload::UserInput {
                    message: Message::text(Role::User, "public prompt"),
                },
            },
        ];

        let assembled = LinearContextAssembler
            .assemble(&events, &OverPermissiveCurator)
            .expect("assemble context");

        assert_eq!(assembled.messages.len(), 1);
        assert_eq!(
            assembled.messages[0],
            Message::text(Role::User, "public prompt")
        );
        assert!(!assembled.provenance[0].included);
        assert!(assembled.provenance[1].included);
    }

    #[test]
    fn projects_verification_feedback_while_isolating_verification_recorded() {
        use hameo_protocol::TurnId;
        use hameo_protocol::VerificationVerdict;

        let turn_id = TurnId::generate();
        let events = vec![
            SessionEventEnvelope {
                seq: EventSeq::ZERO,
                timestamp_ms: 1,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::AuditOnly,
                ignorable: false,
                payload: SessionEventPayload::VerificationRecorded {
                    turn_id: turn_id.clone(),
                    verdict: VerificationVerdict::Failed,
                    summary: "internal verifier diagnostic".to_owned(),
                },
            },
            SessionEventEnvelope {
                seq: EventSeq::new(1),
                timestamp_ms: 2,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::ModelEligible,
                ignorable: false,
                payload: SessionEventPayload::VerificationFeedback {
                    turn_id,
                    message: Message::text(Role::Developer, "Verification failed: add tests"),
                },
            },
        ];

        let assembled = LinearContextAssembler
            .assemble(&events, &OverPermissiveCurator)
            .expect("assemble context");

        assert_eq!(assembled.messages.len(), 1);
        assert_eq!(
            assembled.messages[0],
            Message::text(Role::Developer, "Verification failed: add tests")
        );
        assert!(!assembled.provenance[0].included);
        assert!(assembled.provenance[1].included);
    }

    #[test]
    fn deduplicates_duplicate_tool_settled_events_for_same_call_id() {
        use hameo_llm::ContentPart;
        use hameo_protocol::StepId;
        use hameo_protocol::ToolCallId;
        use hameo_protocol::TurnId;

        let turn_id = TurnId::generate();
        let step_id = StepId::generate();
        let call_id = ToolCallId::new("call-dup").expect("call id");

        let events = vec![
            SessionEventEnvelope {
                seq: EventSeq::ZERO,
                timestamp_ms: 1,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::ModelEligible,
                ignorable: false,
                payload: SessionEventPayload::ToolSettled {
                    turn_id: turn_id.clone(),
                    step_id: step_id.clone(),
                    call_id: call_id.clone(),
                    content: "first result".to_owned(),
                    parts: Vec::new(),
                    is_error: false,
                },
            },
            SessionEventEnvelope {
                seq: EventSeq::new(1),
                timestamp_ms: 2,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::ModelEligible,
                ignorable: false,
                payload: SessionEventPayload::ToolSettled {
                    turn_id,
                    step_id,
                    call_id: call_id.clone(),
                    content: "duplicate result".to_owned(),
                    parts: Vec::new(),
                    is_error: false,
                },
            },
        ];

        let assembled = LinearContextAssembler
            .assemble(&events, &OverPermissiveCurator)
            .expect("assemble context");

        assert_eq!(assembled.messages.len(), 1);
        assert_eq!(
            assembled.messages[0],
            Message {
                role: Role::Tool,
                parts: vec![ContentPart::ToolResult {
                    call_id,
                    content: "first result".to_owned(),
                    parts: Vec::new(),
                    is_error: false,
                }],
            }
        );
        assert!(assembled.provenance[0].included);
        assert!(!assembled.provenance[1].included);
    }

    #[test]
    fn projects_assistant_reasoning_when_present() {
        use hameo_llm::ContentPart;
        use hameo_llm::FinishReason;
        use hameo_protocol::StepId;
        use hameo_protocol::TurnId;

        let turn_id = TurnId::generate();
        let events = vec![
            SessionEventEnvelope {
                seq: EventSeq::ZERO,
                timestamp_ms: 1,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::ModelEligible,
                ignorable: false,
                payload: SessionEventPayload::AssistantOutput {
                    turn_id: turn_id.clone(),
                    step_id: StepId::generate(),
                    message: Message::text(Role::Assistant, "step 1"),
                    reasoning: Some("thinking trace".to_owned()),
                    reasoning_meta: None,
                    origin: None,
                    refusal: None,
                    provider_response_id: None,
                    usage: None,
                    finish_reason: FinishReason::ToolCalls,
                },
            },
            SessionEventEnvelope {
                seq: EventSeq::new(1),
                timestamp_ms: 2,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::ModelEligible,
                ignorable: false,
                payload: SessionEventPayload::AssistantOutput {
                    turn_id,
                    step_id: StepId::generate(),
                    message: Message::text(Role::Assistant, "step 2"),
                    reasoning: None,
                    reasoning_meta: None,
                    origin: None,
                    refusal: None,
                    provider_response_id: None,
                    usage: None,
                    finish_reason: FinishReason::Stop,
                },
            },
        ];

        let assembled = LinearContextAssembler
            .assemble(&events, &OverPermissiveCurator)
            .expect("assemble");
        assert_eq!(assembled.messages.len(), 2);
        assert_eq!(
            assembled.messages[0].parts,
            vec![
                ContentPart::reasoning("thinking trace"),
                ContentPart::Text {
                    text: "step 1".to_owned(),
                },
            ]
        );
        assert_eq!(
            assembled.messages[1].parts,
            vec![ContentPart::Text {
                text: "step 2".to_owned(),
            }]
        );
    }

    #[test]
    fn enforces_same_model_cross_model_and_legacy_origin_isolation() {
        use hameo_llm::ContentPart;
        use hameo_llm::CrossModelReasoningPolicy;
        use hameo_llm::FinishReason;
        use hameo_llm::ModelIdentity;
        use hameo_llm::ModelProtocolFamily;
        use hameo_llm::OpaqueReasoning;
        use hameo_llm::ReasoningMeta;
        use hameo_protocol::StepId;
        use hameo_protocol::TurnId;

        use super::ContextAssemblyOptions;

        let model_a = ModelIdentity {
            provider_id: "provider-a".to_owned(),
            protocol_family: Some(ModelProtocolFamily::OpenAiChatCompletions),
            model: "model-a".to_owned(),
        };
        let model_b = ModelIdentity {
            provider_id: "provider-b".to_owned(),
            protocol_family: Some(ModelProtocolFamily::AnthropicMessages),
            model: "model-b".to_owned(),
        };
        let opaque = OpaqueReasoning {
            format: "native_proof".to_owned(),
            payload_json: "{\"sig\":\"xyz\"}".to_owned(),
        };
        let full_meta = ReasoningMeta {
            wire_field: Some("reasoning".to_owned()),
            opaque: vec![opaque.clone()],
        };

        let turn_id = TurnId::generate();
        let events = vec![
            SessionEventEnvelope {
                seq: EventSeq::ZERO,
                timestamp_ms: 1,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::ModelEligible,
                ignorable: false,
                payload: SessionEventPayload::AssistantOutput {
                    turn_id: turn_id.clone(),
                    step_id: StepId::generate(),
                    message: Message::text(Role::Assistant, "step 1"),
                    reasoning: Some("model a thought".to_owned()),
                    reasoning_meta: Some(full_meta.clone()),
                    origin: Some(model_a.clone()),
                    refusal: None,
                    provider_response_id: None,
                    usage: None,
                    finish_reason: FinishReason::ToolCalls,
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
                    step_id: StepId::generate(),
                    message: Message::text(Role::Assistant, "step 2 opaque only"),
                    reasoning: None,
                    reasoning_meta: Some(ReasoningMeta {
                        wire_field: None,
                        opaque: vec![opaque.clone()],
                    }),
                    origin: Some(model_a.clone()),
                    refusal: None,
                    provider_response_id: None,
                    usage: None,
                    finish_reason: FinishReason::ToolCalls,
                },
            },
            SessionEventEnvelope {
                seq: EventSeq::new(2),
                timestamp_ms: 3,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::ModelEligible,
                ignorable: false,
                payload: SessionEventPayload::AssistantOutput {
                    turn_id,
                    step_id: StepId::generate(),
                    message: Message::text(Role::Assistant, "step 3 legacy"),
                    reasoning: Some("legacy thought".to_owned()),
                    reasoning_meta: Some(full_meta.clone()),
                    origin: None,
                    refusal: None,
                    provider_response_id: None,
                    usage: None,
                    finish_reason: FinishReason::Stop,
                },
            },
        ];

        // 1. Targeting model_a preserves full text + metadata (including opaque-only) and strips
        //    opaque proofs from untagged legacy events while keeping wire_field + readable text.
        let same_model = LinearContextAssembler
            .assemble_with_options(
                &events,
                &OverPermissiveCurator,
                &ContextAssemblyOptions {
                    target_model: Some(model_a),
                    cross_model_reasoning: CrossModelReasoningPolicy::Drop,
                },
            )
            .expect("same model assembly");
        assert_eq!(
            same_model.messages[0].parts[0],
            ContentPart::Reasoning {
                text: "model a thought".to_owned(),
                meta: Some(full_meta),
            }
        );
        assert_eq!(
            same_model.messages[1].parts[0],
            ContentPart::Reasoning {
                text: String::new(),
                meta: Some(ReasoningMeta {
                    wire_field: None,
                    opaque: vec![opaque],
                }),
            }
        );
        assert_eq!(
            same_model.messages[2].parts[0],
            ContentPart::Reasoning {
                text: "legacy thought".to_owned(),
                meta: Some(ReasoningMeta {
                    wire_field: Some("reasoning".to_owned()),
                    opaque: Vec::new(),
                }),
            }
        );
        assert!(same_model.provenance[2].reason.contains("stripped"));

        // 2. Targeting model_b with Drop removes model_a's reasoning completely.
        let dropped = LinearContextAssembler
            .assemble_with_options(
                &events[..2],
                &OverPermissiveCurator,
                &ContextAssemblyOptions {
                    target_model: Some(model_b.clone()),
                    cross_model_reasoning: CrossModelReasoningPolicy::Drop,
                },
            )
            .expect("cross model drop");
        assert_eq!(
            dropped.messages[0].parts,
            vec![ContentPart::Text {
                text: "step 1".to_owned(),
            }]
        );
        assert_eq!(
            dropped.messages[1].parts,
            vec![ContentPart::Text {
                text: "step 2 opaque only".to_owned(),
            }]
        );
        assert!(dropped.provenance[0].reason.contains("dropped"));

        // 3. Targeting model_b with ReadableTextOnly retains text without metadata and drops opaque-only.
        let readable = LinearContextAssembler
            .assemble_with_options(
                &events[..2],
                &OverPermissiveCurator,
                &ContextAssemblyOptions {
                    target_model: Some(model_b),
                    cross_model_reasoning: CrossModelReasoningPolicy::ReadableTextOnly,
                },
            )
            .expect("cross model readable");
        assert_eq!(
            readable.messages[0].parts,
            vec![
                ContentPart::reasoning("model a thought"),
                ContentPart::Text {
                    text: "step 1".to_owned(),
                },
            ]
        );
        assert_eq!(
            readable.messages[1].parts,
            vec![ContentPart::Text {
                text: "step 2 opaque only".to_owned(),
            }]
        );
        assert!(readable.provenance[0].reason.contains("stripped"));
    }

    #[test]
    fn projects_reasoning_effort_changes_for_matching_origin_and_suppresses_cross_model() {
        use hameo_llm::ModelIdentity;
        use hameo_llm::ModelProtocolFamily;
        use hameo_llm::ReasoningEffort;
        use hameo_protocol::TurnId;

        use super::ContextAssemblyOptions;

        let model_a = ModelIdentity {
            provider_id: "p-a".to_owned(),
            protocol_family: Some(ModelProtocolFamily::AnthropicMessages),
            model: "m-a".to_owned(),
        };
        let model_b = ModelIdentity {
            provider_id: "p-b".to_owned(),
            protocol_family: Some(ModelProtocolFamily::OpenAiResponses),
            model: "m-b".to_owned(),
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
                payload: SessionEventPayload::ReasoningEffortChanged {
                    turn_id: Some(TurnId::generate()),
                    origin: Some(model_a.clone()),
                    previous: Some(ReasoningEffort::Medium),
                    effort: Some(ReasoningEffort::High),
                },
            },
        ];

        let same_model = LinearContextAssembler
            .assemble_with_options(
                &events,
                &OverPermissiveCurator,
                &ContextAssemblyOptions {
                    target_model: Some(model_a),
                    ..Default::default()
                },
            )
            .expect("same model");
        assert_eq!(same_model.messages.len(), 2);
        assert_eq!(
            same_model.messages[1].as_effort_change(),
            Some((Some(&ReasoningEffort::Medium), Some(&ReasoningEffort::High)))
        );

        let cross_model = LinearContextAssembler
            .assemble_with_options(
                &events,
                &OverPermissiveCurator,
                &ContextAssemblyOptions {
                    target_model: Some(model_b),
                    ..Default::default()
                },
            )
            .expect("cross model");
        assert_eq!(cross_model.messages.len(), 1);
    }

    #[test]
    fn projects_multimodal_tool_settled_parts_and_tracks_evidence_provenance() {
        use hameo_llm::ContentPart;
        use hameo_llm::EvidenceRef;
        use hameo_llm::ToolResultPart;
        use hameo_protocol::StepId;
        use hameo_protocol::ToolCallId;
        use hameo_protocol::TurnId;

        use crate::ContextItemSource;

        let ev = EvidenceRef {
            digest: "sha256:abcd1234".to_owned(),
            locator: "/tmp/spill/output.txt".to_owned(),
            media_type: "text/plain".to_owned(),
            redacted: true,
            byte_len: Some(1024),
        };
        let parts = vec![
            ToolResultPart::text("head\n...\ntail"),
            ToolResultPart::image_base64("image/png", "AQID"),
            ToolResultPart::evidence(ev.clone()),
        ];
        let call_id = ToolCallId::new("call-mm").expect("call id");
        let events = vec![SessionEventEnvelope {
            seq: EventSeq::ZERO,
            timestamp_ms: 10,
            schema_version: SchemaVersion::CURRENT,
            visibility: VisibilityScope::RedactedEvidence,
            ignorable: false,
            payload: SessionEventPayload::ToolSettled {
                turn_id: TurnId::generate(),
                step_id: StepId::generate(),
                call_id: call_id.clone(),
                content: String::new(),
                parts: parts.clone(),
                is_error: false,
            },
        }];

        let assembled = LinearContextAssembler
            .assemble(&events, &crate::AcceptEligibleCurator)
            .expect("assemble redacted multimodal evidence");
        assert_eq!(assembled.messages.len(), 1);
        assert_eq!(
            assembled.messages[0],
            Message {
                role: Role::Tool,
                parts: vec![ContentPart::ToolResult {
                    call_id,
                    content: String::new(),
                    parts,
                    is_error: false,
                }],
            }
        );
        assert_eq!(assembled.provenance.len(), 2);
        assert_eq!(
            assembled.provenance[0].source,
            ContextItemSource::SessionEvent(EventSeq::ZERO)
        );
        assert!(assembled.provenance[0].included);
        assert_eq!(
            assembled.provenance[1].source,
            ContextItemSource::Evidence(ev)
        );
        assert!(assembled.provenance[1].included);
    }
}
