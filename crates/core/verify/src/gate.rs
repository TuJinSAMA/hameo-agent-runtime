use hameo_llm::ContentPart;
use hameo_llm::FinishReason;
use hameo_llm::OutputFormat;
use hameo_protocol::ErrorCode;
use hameo_protocol::FailureKind;
use hameo_protocol::ProtocolError;
use hameo_protocol::SessionId;
use hameo_protocol::TurnId;
pub use hameo_protocol::VerificationVerdict;
use hameo_session::SessionEventEnvelope;
use hameo_session::SessionEventPayload;
use hameo_tools::EffectRecord;
use hameo_tools::EffectState;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use thiserror::Error;

/// Individual check result recorded by a [`Verifier`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationFinding {
    pub verifier_id: String,
    pub verdict: VerificationVerdict,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

/// Borrowed immutable snapshot inspected by verifiers at turn completion.
pub struct VerificationContext<'a> {
    pub session_id: &'a SessionId,
    pub turn_id: &'a TurnId,
    pub effects: &'a [EffectRecord],
    pub events: &'a [SessionEventEnvelope],
}

/// Aggregated gate output across all registered verifiers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationReport {
    pub overall: VerificationVerdict,
    pub findings: Vec<VerificationFinding>,
}

/// Module-local error type for verification gate execution.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum VerifyError {
    #[error("verification gate has no registered verifiers")]
    NoVerifiersConfigured,

    #[error("verifier `{0}` execution error: {1}")]
    VerifierExecution(String, String),
}

impl From<VerifyError> for ProtocolError {
    fn from(err: VerifyError) -> Self {
        match err {
            VerifyError::NoVerifiersConfigured => Self::Boundary {
                code: ErrorCode::VerificationFailed,
                kind: FailureKind::VerificationFailed,
                message: err.to_string(),
            },
            VerifyError::VerifierExecution(_, _) => Self::Boundary {
                code: ErrorCode::Internal,
                kind: FailureKind::NonRetryable,
                message: err.to_string(),
            },
        }
    }
}

/// Verification check run before a turn may enter `VerifiedComplete`.
pub trait Verifier: Send + Sync {
    /// Stable identifier of this verifier.
    fn verifier_id(&self) -> &str;

    /// Evaluates `ctx` and produces a structured finding.
    ///
    /// # Errors
    /// Returns [`VerifyError`] when the verifier itself encounters a runtime fault.
    fn verify(&self, ctx: &VerificationContext<'_>) -> Result<VerificationFinding, VerifyError>;
}

/// Built-in invariant verifier blocking completion whenever any effect remains
/// unsettled or in [`EffectState::UnknownOutcome`].
#[derive(Debug, Default)]
pub struct EffectSettledVerifier;

impl Verifier for EffectSettledVerifier {
    fn verifier_id(&self) -> &str {
        "effect_settled_v1"
    }

    fn verify(&self, ctx: &VerificationContext<'_>) -> Result<VerificationFinding, VerifyError> {
        let mut unsettled = Vec::new();
        for effect in ctx.effects {
            if !effect.state().is_settled() {
                unsettled.push(format!("{}:{:?}", effect.effect_id(), effect.state()));
            }
        }

        if unsettled.is_empty() {
            return Ok(VerificationFinding {
                verifier_id: self.verifier_id().to_owned(),
                verdict: VerificationVerdict::Passed,
                message: "all recorded effects have settled".to_owned(),
                evidence: None,
            });
        }

        let has_unknown = ctx
            .effects
            .iter()
            .any(|effect| effect.state() == EffectState::UnknownOutcome);
        let detail = unsettled.join(", ");
        let message = if has_unknown {
            "cannot verify completion while effects have UnknownOutcome".to_owned()
        } else {
            "cannot verify completion while effects remain unsettled".to_owned()
        };

        Ok(VerificationFinding {
            verifier_id: self.verifier_id().to_owned(),
            verdict: VerificationVerdict::Blocked,
            message,
            evidence: Some(detail),
        })
    }
}

/// Built-in invariant verifier failing completion when the turn's latest assistant output
/// was truncated due to the model's output token limit (`FinishReason::Length`).
#[derive(Debug, Default)]
pub struct ResponseNotTruncatedVerifier;

impl Verifier for ResponseNotTruncatedVerifier {
    fn verifier_id(&self) -> &str {
        "response_not_truncated_v1"
    }

    fn verify(&self, ctx: &VerificationContext<'_>) -> Result<VerificationFinding, VerifyError> {
        let latest_finish = ctx.events.iter().rev().find_map(|ev| match &ev.payload {
            SessionEventPayload::AssistantOutput {
                turn_id,
                finish_reason,
                ..
            } if turn_id == ctx.turn_id => Some(*finish_reason),
            _ => None,
        });

        if latest_finish == Some(FinishReason::Length) {
            return Ok(VerificationFinding {
                verifier_id: self.verifier_id().to_owned(),
                verdict: VerificationVerdict::Failed,
                message: "assistant response was truncated due to output token limit (finish_reason=length); continue or provide a concise complete answer".to_owned(),
                evidence: Some("finish_reason=length".to_owned()),
            });
        }

        Ok(VerificationFinding {
            verifier_id: self.verifier_id().to_owned(),
            verdict: VerificationVerdict::Passed,
            message: "assistant output was not truncated".to_owned(),
            evidence: None,
        })
    }
}

/// Optional completion verifier validating structured JSON / schema outputs on the final turn message.
#[derive(Debug, Default)]
pub struct StructuredOutputVerifier;

impl Verifier for StructuredOutputVerifier {
    fn verifier_id(&self) -> &str {
        "structured_output_v1"
    }

    fn verify(&self, ctx: &VerificationContext<'_>) -> Result<VerificationFinding, VerifyError> {
        let output_format = ctx.events.iter().rev().find_map(|ev| match &ev.payload {
            SessionEventPayload::ModelRequestDispatched {
                turn_id, call_spec, ..
            } if turn_id == ctx.turn_id => Some(call_spec.options.output_format.clone()),
            _ => None,
        });

        let Some(Some(constraint)) = output_format else {
            return Ok(VerificationFinding {
                verifier_id: self.verifier_id().to_owned(),
                verdict: VerificationVerdict::Passed,
                message: "no structured output constraint active".to_owned(),
                evidence: None,
            });
        };

        if matches!(constraint, OutputFormat::Text) {
            return Ok(VerificationFinding {
                verifier_id: self.verifier_id().to_owned(),
                verdict: VerificationVerdict::Passed,
                message: "text output constraint satisfied".to_owned(),
                evidence: None,
            });
        }

        let assistant_output = ctx.events.iter().rev().find_map(|ev| match &ev.payload {
            SessionEventPayload::AssistantOutput {
                turn_id,
                message,
                refusal,
                ..
            } if turn_id == ctx.turn_id => Some((message, refusal.as_deref())),
            _ => None,
        });

        let Some((message, refusal)) = assistant_output else {
            return Ok(VerificationFinding {
                verifier_id: self.verifier_id().to_owned(),
                verdict: VerificationVerdict::Failed,
                message: "missing assistant output for structured output verification".to_owned(),
                evidence: None,
            });
        };

        if let Some(refusal_text) = refusal.filter(|s| !s.trim().is_empty()) {
            return Ok(VerificationFinding {
                verifier_id: self.verifier_id().to_owned(),
                verdict: VerificationVerdict::Failed,
                message: "model refused structured output request".to_owned(),
                evidence: Some(refusal_text.to_owned()),
            });
        }

        let text: String = message
            .parts
            .iter()
            .filter_map(|part| match part {
                ContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<&str>>()
            .join("\n");

        let parsed: Value = match serde_json::from_str(text.trim()) {
            Ok(val) => val,
            Err(err) => {
                return Ok(VerificationFinding {
                    verifier_id: self.verifier_id().to_owned(),
                    verdict: VerificationVerdict::Failed,
                    message: "assistant output is not valid JSON".to_owned(),
                    evidence: Some(err.to_string()),
                });
            }
        };

        let requires_object = match &constraint {
            OutputFormat::Text => false,
            OutputFormat::JsonObject => true,
            OutputFormat::JsonSchema(spec) => {
                spec.schema.get("type").and_then(Value::as_str) == Some("object")
            }
        };

        if requires_object && !parsed.is_object() {
            return Ok(VerificationFinding {
                verifier_id: self.verifier_id().to_owned(),
                verdict: VerificationVerdict::Failed,
                message: "structured output must be a JSON object".to_owned(),
                evidence: Some(parsed.to_string()),
            });
        }

        Ok(VerificationFinding {
            verifier_id: self.verifier_id().to_owned(),
            verdict: VerificationVerdict::Passed,
            message: "structured output satisfies JSON constraint".to_owned(),
            evidence: None,
        })
    }
}

/// Composable completion gate evaluating all registered [`Verifier`]s.
#[derive(Default)]
pub struct VerificationGate {
    verifiers: Vec<Box<dyn Verifier>>,
}

impl VerificationGate {
    /// Creates an empty verification gate.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a gate pre-populated with the mandatory [`EffectSettledVerifier`] and
    /// [`ResponseNotTruncatedVerifier`].
    #[must_use]
    pub fn with_default_invariants() -> Self {
        let mut gate = Self::new();
        gate.register(Box::new(EffectSettledVerifier));
        gate.register(Box::new(ResponseNotTruncatedVerifier));
        gate
    }

    /// Registers an additional verifier onto this gate.
    pub fn register(&mut self, verifier: Box<dyn Verifier>) {
        self.verifiers.push(verifier);
    }

    /// Runs every registered verifier and aggregates their verdicts.
    ///
    /// Aggregation precedence: `Blocked > Failed > Inconclusive > Passed`.
    ///
    /// # Errors
    /// Returns [`VerifyError::NoVerifiersConfigured`] when no verifiers are registered.
    pub fn evaluate(
        &self,
        ctx: &VerificationContext<'_>,
    ) -> Result<VerificationReport, VerifyError> {
        if self.verifiers.is_empty() {
            return Err(VerifyError::NoVerifiersConfigured);
        }

        let mut findings = Vec::with_capacity(self.verifiers.len());
        let mut overall = VerificationVerdict::Passed;

        for verifier in &self.verifiers {
            let finding = verifier.verify(ctx)?;
            overall = combine_verdict(overall, finding.verdict);
            findings.push(finding);
        }

        Ok(VerificationReport { overall, findings })
    }
}

const fn combine_verdict(
    current: VerificationVerdict,
    next: VerificationVerdict,
) -> VerificationVerdict {
    match (current, next) {
        (VerificationVerdict::Blocked, _) | (_, VerificationVerdict::Blocked) => {
            VerificationVerdict::Blocked
        }
        (VerificationVerdict::Failed, _) | (_, VerificationVerdict::Failed) => {
            VerificationVerdict::Failed
        }
        (VerificationVerdict::Inconclusive, _) | (_, VerificationVerdict::Inconclusive) => {
            VerificationVerdict::Inconclusive
        }
        (VerificationVerdict::Passed, VerificationVerdict::Passed) => VerificationVerdict::Passed,
    }
}

#[cfg(test)]
mod tests {
    use hameo_protocol::EffectId;
    use hameo_protocol::SessionId;
    use hameo_protocol::ToolCallId;
    use hameo_protocol::TurnId;
    use hameo_tools::EffectClass;
    use hameo_tools::EffectDeclaration;
    use hameo_tools::EffectRecord;
    use hameo_tools::EffectState;

    use super::VerificationContext;
    use super::VerificationGate;
    use super::VerificationVerdict;
    use super::VerifyError;

    #[test]
    fn empty_gate_refuses_to_pass() {
        let gate = VerificationGate::new();
        let sid = SessionId::generate();
        let tid = TurnId::generate();
        let ctx = VerificationContext {
            session_id: &sid,
            turn_id: &tid,
            effects: &[],
            events: &[],
        };
        assert_eq!(gate.evaluate(&ctx), Err(VerifyError::NoVerifiersConfigured));
    }

    #[test]
    fn default_gate_blocks_on_unknown_outcome_effect() {
        let decl = EffectDeclaration {
            effect_class: EffectClass::NonIdempotentExternal,
            resource_scope: "webhook".to_owned(),
            requires_idempotency_key: false,
        };
        let mut record =
            EffectRecord::prepare(EffectId::generate(), ToolCallId::generate(), decl, None)
                .expect("prepare");
        record
            .transition_to(EffectState::Dispatched, None)
            .expect("dispatch");
        record
            .transition_to(EffectState::UnknownOutcome, None)
            .expect("unknown");

        let gate = VerificationGate::with_default_invariants();
        let sid = SessionId::generate();
        let tid = TurnId::generate();
        let effects = [record];
        let ctx = VerificationContext {
            session_id: &sid,
            turn_id: &tid,
            effects: &effects,
            events: &[],
        };

        let report = gate.evaluate(&ctx).expect("evaluate gate");
        assert_eq!(report.overall, VerificationVerdict::Blocked);
    }

    #[test]
    fn structured_output_verifier_checks_json_objects_schemas_and_refusals() {
        use hameo_llm::FinishReason;
        use hameo_llm::JsonSchemaOutputSpec;
        use hameo_llm::Message;
        use hameo_llm::ModelCallSpec;
        use hameo_llm::ModelProtocolFamily;
        use hameo_llm::OutputFormat;
        use hameo_llm::Role;
        use hameo_protocol::EventSeq;
        use hameo_protocol::StepId;
        use hameo_session::SchemaVersion;
        use hameo_session::SessionEventEnvelope;
        use hameo_session::SessionEventPayload;
        use hameo_session::VisibilityScope;
        use serde_json::json;

        let mut gate = VerificationGate::with_default_invariants();
        gate.register(Box::new(super::StructuredOutputVerifier));
        let sid = SessionId::generate();
        let tid = TurnId::generate();
        let step = StepId::generate();

        let dispatched_spec = |output_format: Option<OutputFormat>| {
            let mut spec = ModelCallSpec {
                provider_id: "mock".to_owned(),
                protocol_family: Some(ModelProtocolFamily::Custom("mock".to_owned())),
                model: "m".to_owned(),
                max_output_tokens: 1024,
                options: Default::default(),
            };
            spec.options.output_format = output_format;
            SessionEventEnvelope {
                seq: EventSeq::ZERO,
                timestamp_ms: 1,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::AuditOnly,
                ignorable: false,
                payload: SessionEventPayload::ModelRequestDispatched {
                    turn_id: tid.clone(),
                    step_id: step.clone(),
                    call_spec: Box::new(spec),
                    message_count: 1,
                    tool_names: Vec::new(),
                    cross_model_reasoning: None,
                    reasoning_message_count: None,
                },
            }
        };

        let assistant_ev = |text: &str, refusal: Option<&str>| SessionEventEnvelope {
            seq: EventSeq::new(1),
            timestamp_ms: 2,
            schema_version: SchemaVersion::CURRENT,
            visibility: VisibilityScope::ModelEligible,
            ignorable: false,
            payload: SessionEventPayload::AssistantOutput {
                turn_id: tid.clone(),
                step_id: step.clone(),
                message: Message::text(Role::Assistant, text),
                reasoning: None,
                reasoning_meta: None,
                origin: None,
                refusal: refusal.map(str::to_owned),
                provider_response_id: None,
                usage: None,
                finish_reason: FinishReason::Stop,
            },
        };

        let schema_fmt = Some(OutputFormat::JsonSchema(JsonSchemaOutputSpec {
            name: "res".to_owned(),
            description: None,
            schema: json!({ "type": "object", "properties": { "ok": { "type": "boolean" } } }),
            strict: Some(true),
            normalize_for_strict: false,
        }));

        // Valid JSON object passes.
        let ok_events = [
            dispatched_spec(schema_fmt.clone()),
            assistant_ev("{\"ok\":true}", None),
        ];
        let ok_report = gate
            .evaluate(&VerificationContext {
                session_id: &sid,
                turn_id: &tid,
                effects: &[],
                events: &ok_events,
            })
            .expect("ok eval");
        assert_eq!(ok_report.overall, VerificationVerdict::Passed);

        // Non-JSON fails.
        let bad_json_events = [
            dispatched_spec(schema_fmt.clone()),
            assistant_ev("not json", None),
        ];
        let bad_json = gate
            .evaluate(&VerificationContext {
                session_id: &sid,
                turn_id: &tid,
                effects: &[],
                events: &bad_json_events,
            })
            .expect("bad json eval");
        assert_eq!(bad_json.overall, VerificationVerdict::Failed);

        // Array when object required fails.
        let array_events = [
            dispatched_spec(schema_fmt.clone()),
            assistant_ev("[1,2]", None),
        ];
        let bad_array = gate
            .evaluate(&VerificationContext {
                session_id: &sid,
                turn_id: &tid,
                effects: &[],
                events: &array_events,
            })
            .expect("array eval");
        assert_eq!(bad_array.overall, VerificationVerdict::Failed);

        // Refusal fails.
        let refusal_events = [
            dispatched_spec(schema_fmt),
            assistant_ev("", Some("disallowed")),
        ];
        let refused = gate
            .evaluate(&VerificationContext {
                session_id: &sid,
                turn_id: &tid,
                effects: &[],
                events: &refusal_events,
            })
            .expect("refusal eval");
        assert_eq!(refused.overall, VerificationVerdict::Failed);
    }

    #[test]
    fn default_gate_fails_on_length_truncated_assistant_output() {
        use hameo_llm::FinishReason;
        use hameo_llm::Message;
        use hameo_llm::Role;
        use hameo_protocol::EventSeq;
        use hameo_protocol::StepId;
        use hameo_session::SchemaVersion;
        use hameo_session::SessionEventEnvelope;
        use hameo_session::SessionEventPayload;
        use hameo_session::VisibilityScope;

        let gate = VerificationGate::with_default_invariants();
        let sid = SessionId::generate();
        let tid = TurnId::generate();
        let make_assistant = |finish_reason: FinishReason| SessionEventEnvelope {
            seq: EventSeq::ZERO,
            timestamp_ms: 1,
            schema_version: SchemaVersion::CURRENT,
            visibility: VisibilityScope::ModelEligible,
            ignorable: false,
            payload: SessionEventPayload::AssistantOutput {
                turn_id: tid.clone(),
                step_id: StepId::generate(),
                message: Message::text(Role::Assistant, "partial response"),
                reasoning: None,
                reasoning_meta: None,
                origin: None,
                refusal: None,
                provider_response_id: None,
                usage: None,
                finish_reason,
            },
        };

        let length_events = [make_assistant(FinishReason::Length)];
        let truncated_report = gate
            .evaluate(&VerificationContext {
                session_id: &sid,
                turn_id: &tid,
                effects: &[],
                events: &length_events,
            })
            .expect("eval length");
        assert_eq!(truncated_report.overall, VerificationVerdict::Failed);
        assert!(truncated_report.findings.iter().any(|f| {
            f.verifier_id == "response_not_truncated_v1"
                && f.verdict == VerificationVerdict::Failed
                && f.evidence.as_deref() == Some("finish_reason=length")
        }));

        let stop_events = [make_assistant(FinishReason::Stop)];
        let ok_report = gate
            .evaluate(&VerificationContext {
                session_id: &sid,
                turn_id: &tid,
                effects: &[],
                events: &stop_events,
            })
            .expect("eval stop");
        assert_eq!(ok_report.overall, VerificationVerdict::Passed);
    }
}
