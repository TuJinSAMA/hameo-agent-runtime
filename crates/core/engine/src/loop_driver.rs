use std::collections::BTreeMap;
use std::sync::Arc;

use hameo_context::AcceptEligibleCurator;
use hameo_context::ContextAssembler;
use hameo_context::ContextAssemblyOptions;
use hameo_context::ContextCurator;
use hameo_context::LinearContextAssembler;
use hameo_llm::ContentPart;
use hameo_llm::ContinuationMode;
use hameo_llm::FinishReason;
use hameo_llm::Message;
use hameo_llm::ModelCallRequest;
use hameo_llm::ModelCallSpec;
use hameo_llm::ModelIdentity;
use hameo_llm::ModelProvider;
use hameo_llm::ModelRequest;
use hameo_llm::ReasoningEffort;
use hameo_llm::Role;
use hameo_llm::StreamChunk;
use hameo_llm::collect_model_stream;
use hameo_protocol::CancellationToken;
use hameo_protocol::Clock;
use hameo_protocol::EffectId;
use hameo_protocol::EffectState;
use hameo_protocol::EventSeq;
use hameo_protocol::ReconcileOutcome;
use hameo_protocol::SessionId;
use hameo_protocol::StepId;
use hameo_protocol::SystemClock;
use hameo_protocol::ToolCallId;
use hameo_protocol::TurnId;
use hameo_protocol::TurnState;
use hameo_protocol::VerificationVerdict;
use hameo_session::SchemaVersion;
use hameo_session::SessionEventEnvelope;
use hameo_session::SessionEventPayload;
use hameo_session::SessionStore;
use hameo_session::VisibilityScope;
use hameo_session::project_events;
use hameo_tools::ActivatedToolsProjection;
use hameo_tools::EffectLedgerProjection;
use hameo_tools::EffectRecord;
use hameo_tools::ToolCatalog;
use hameo_tools::ToolPipeline;
use hameo_tools::ToolRegistry;
use hameo_tools::ToolSchemaPolicy;
use hameo_verify::VerificationContext;
use hameo_verify::VerificationGate;
use serde::Deserialize;
use serde::Serialize;

use crate::runtime::EngineError;
use crate::runtime::RuntimeConfigSpec;
use crate::step::StepSnapshot;
use crate::tool_batch::ToolBatchExecutor;
use crate::tool_batch::settle_tool_call;
use crate::turn::ModelResponseAcceptance;
use crate::turn::TurnMachine;
use crate::turn::TurnProjection;
use crate::turn::TurnStateTransition;
use crate::turn::TurnTerminal;
use crate::turn::VerificationTransitionOutcome;

/// Observer receiving live streaming chunks and state transitions during turn execution.
pub trait TurnObserver: Send + Sync {
    /// Invoked whenever a model stream yields a chunk.
    fn on_stream_chunk(&self, _turn_id: &TurnId, _step_id: &StepId, _chunk: &StreamChunk) {}

    /// Invoked immediately after a validated [`TurnStateTransition`] is persisted.
    fn on_state_changed(&self, _turn_id: &TurnId, _transition: &TurnStateTransition) {}
}

/// Default no-op [`TurnObserver`] for headless or test invocations.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopTurnObserver;

impl TurnObserver for NoopTurnObserver {}

/// Input request starting a new turn on a session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurnRunRequest {
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    pub user_message: Message,
    pub model_call: ModelCallRequest,
}

/// Result returned when an agent turn completes, pauses for reconciliation, or stops.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRunResult {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub final_state: TurnState,
    pub steps_executed: u32,
    pub verification_attempts: u32,
    pub terminal: TurnTerminal,
}

/// Per-effect outcome produced by [`AgentRuntime::reconcile_turn`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileItem {
    pub effect_id: EffectId,
    pub call_id: ToolCallId,
    pub outcome: ReconcileOutcome,
    pub resulting_state: EffectState,
}

/// Aggregate reconciliation report for a paused turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileReport {
    pub turn_id: TurnId,
    pub items: Vec<ReconcileItem>,
    pub all_settled: bool,
}

/// Read-only per-step execution context passed to [`StepCallPolicy`].
#[derive(Clone, Copy, Debug)]
pub struct StepPolicyContext<'a> {
    pub session_id: &'a SessionId,
    pub turn_id: &'a TurnId,
    pub step_index: u32,
    pub verification_attempts: u32,
}

/// Optional dynamic hook adjusting per-step [`ModelCallRequest`] parameters before model dispatch.
pub trait StepCallPolicy: Send + Sync {
    /// Computes the call request for the upcoming step from `base`.
    fn adjust_step_call(
        &self,
        ctx: &StepPolicyContext<'_>,
        base: ModelCallRequest,
    ) -> ModelCallRequest;
}

/// Fluent builder assembling an [`AgentRuntime`] from core seams.
pub struct AgentRuntimeBuilder {
    config: RuntimeConfigSpec,
    store: Arc<dyn SessionStore>,
    provider: Arc<dyn ModelProvider>,
    assembler: Arc<dyn ContextAssembler>,
    curator: Arc<dyn ContextCurator>,
    tools: ToolCatalog,
    tool_pipeline: ToolPipeline,
    tool_schema_policy: ToolSchemaPolicy,
    verification_gate: VerificationGate,
    step_policy: Option<Arc<dyn StepCallPolicy>>,
    clock: Arc<dyn Clock>,
}

impl AgentRuntimeBuilder {
    /// Starts constructing an [`AgentRuntime`] with deterministic linear context
    /// defaults and the mandatory [`hameo_verify::EffectSettledVerifier`].
    #[must_use]
    pub fn new(
        config: RuntimeConfigSpec,
        store: Arc<dyn SessionStore>,
        provider: Arc<dyn ModelProvider>,
    ) -> Self {
        Self {
            config,
            store,
            provider,
            assembler: Arc::new(LinearContextAssembler),
            curator: Arc::new(AcceptEligibleCurator),
            tools: ToolCatalog::new(),
            tool_pipeline: ToolPipeline::new(),
            tool_schema_policy: ToolSchemaPolicy::default(),
            verification_gate: VerificationGate::with_default_invariants(),
            step_policy: None,
            clock: Arc::new(SystemClock),
        }
    }

    /// Overrides the context assembler and curator pair.
    #[must_use]
    pub fn with_context(
        mut self,
        assembler: Arc<dyn ContextAssembler>,
        curator: Arc<dyn ContextCurator>,
    ) -> Self {
        self.assembler = assembler;
        self.curator = curator;
        self
    }

    /// Installs a flat [`ToolRegistry`] with every tool registered as [`hameo_tools::ToolExposure::AlwaysLoaded`].
    #[must_use]
    pub fn with_tools(mut self, tools: ToolRegistry) -> Self {
        self.tools = ToolCatalog::from(tools);
        self
    }

    /// Installs a namespace-aware [`ToolCatalog`] supporting always-loaded and deferred tools.
    #[must_use]
    pub fn with_tool_catalog(mut self, catalog: ToolCatalog) -> Self {
        self.tools = catalog;
        self
    }

    /// Installs the guarded tool admission and post-execution pipeline.
    #[must_use]
    pub fn with_tool_pipeline(mut self, tool_pipeline: ToolPipeline) -> Self {
        self.tool_pipeline = tool_pipeline;
        self
    }

    /// Configures the [`ToolSchemaPolicy`] governing sanitization, compaction, and strict lowering.
    #[must_use]
    pub const fn with_tool_schema_policy(mut self, policy: ToolSchemaPolicy) -> Self {
        self.tool_schema_policy = policy;
        self
    }

    /// Replaces the completion [`VerificationGate`].
    #[must_use]
    pub fn with_verification_gate(mut self, verification_gate: VerificationGate) -> Self {
        self.verification_gate = verification_gate;
        self
    }

    /// Installs a per-step call policy dynamically adjusting model call options.
    #[must_use]
    pub fn with_step_policy(mut self, step_policy: Arc<dyn StepCallPolicy>) -> Self {
        self.step_policy = Some(step_policy);
        self
    }

    /// Injects a deterministic or custom [`Clock`].
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Builds the configured [`AgentRuntime`].
    #[must_use]
    pub fn build(self) -> AgentRuntime {
        AgentRuntime {
            config: self.config,
            store: self.store,
            provider: self.provider,
            assembler: self.assembler,
            curator: self.curator,
            tools: self.tools,
            tool_pipeline: self.tool_pipeline,
            tool_schema_policy: self.tool_schema_policy,
            verification_gate: self.verification_gate,
            step_policy: self.step_policy,
            clock: self.clock,
        }
    }
}

/// Core async agent loop orchestrating context assembly, streaming model calls,
/// WAL-recorded side-effect execution, reconciliation, and Verification-First completion.
pub struct AgentRuntime {
    config: RuntimeConfigSpec,
    store: Arc<dyn SessionStore>,
    provider: Arc<dyn ModelProvider>,
    assembler: Arc<dyn ContextAssembler>,
    curator: Arc<dyn ContextCurator>,
    tools: ToolCatalog,
    tool_pipeline: ToolPipeline,
    tool_schema_policy: ToolSchemaPolicy,
    verification_gate: VerificationGate,
    step_policy: Option<Arc<dyn StepCallPolicy>>,
    clock: Arc<dyn Clock>,
}

impl AgentRuntime {
    /// Returns the validated runtime configuration.
    #[must_use]
    pub const fn config(&self) -> &RuntimeConfigSpec {
        &self.config
    }

    /// Explicitly records a mid-session reasoning effort transition marker for `origin`.
    ///
    /// # Errors
    /// Returns [`EngineError`] if reading or appending to the session store fails.
    pub async fn record_effort_change(
        &self,
        session_id: &SessionId,
        origin: ModelIdentity,
        effort: Option<ReasoningEffort>,
    ) -> Result<EventSeq, EngineError> {
        let mut writer = SessionWriter::load(self.store.as_ref(), session_id).await?;
        let previous = last_effort_for_identity(writer.events(), &origin).flatten();
        let seq = writer.next_seq;
        writer
            .append(
                self.clock.as_ref(),
                VisibilityScope::ModelEligible,
                SessionEventPayload::ReasoningEffortChanged {
                    turn_id: None,
                    origin: Some(origin),
                    previous,
                    effort,
                },
            )
            .await?;
        Ok(seq)
    }

    /// Executes a new turn from user input through Verification-First completion or pause.
    ///
    /// # Errors
    /// Returns [`EngineError`] on configuration/provider validation failure, storage error,
    /// or illegal state transition.
    pub async fn run_turn(
        &self,
        req: TurnRunRequest,
        cancel: &CancellationToken,
        observer: &dyn TurnObserver,
    ) -> Result<TurnRunResult, EngineError> {
        let mut base_model_call = req.model_call;
        bind_continuation_scope(&mut base_model_call, &req.session_id);
        let call_spec = self.provider.resolve_call(base_model_call.clone())?;
        let turn_id = req.turn_id.unwrap_or_else(TurnId::generate);
        let mut writer = SessionWriter::load(self.store.as_ref(), &req.session_id).await?;
        let mut machine = TurnMachine::new(turn_id.clone(), self.config.clone());

        writer
            .append(
                self.clock.as_ref(),
                VisibilityScope::AuditOnly,
                SessionEventPayload::TurnStarted {
                    turn_id: turn_id.clone(),
                },
            )
            .await?;

        let start_transition = machine.start()?;
        self.persist_transition(&mut writer, &turn_id, &start_transition, observer)
            .await?;

        writer
            .append(
                self.clock.as_ref(),
                VisibilityScope::ModelEligible,
                SessionEventPayload::UserInput {
                    message: req.user_message,
                },
            )
            .await?;

        self.drive_running_turn(
            &req.session_id,
            &mut writer,
            &mut machine,
            &base_model_call,
            &call_spec,
            cancel,
            observer,
        )
        .await
    }

    /// Reconciles crash-stranded (`Dispatched`) or `UnknownOutcome` effects for a paused turn.
    ///
    /// Never re-executes [`ToolHandler::execute`](hameo_tools::ToolHandler::execute); probes
    /// [`ToolHandler::reconcile`](hameo_tools::ToolHandler::reconcile) instead.
    ///
    /// # Errors
    /// Returns [`EngineError`] if the turn does not exist, is not in an actionable state,
    /// or persistence fails.
    pub async fn reconcile_turn(
        &self,
        session_id: &SessionId,
        turn_id: &TurnId,
    ) -> Result<ReconcileReport, EngineError> {
        let mut writer = SessionWriter::load(self.store.as_ref(), session_id).await?;
        let projected = project_events(writer.events(), TurnProjection::for_turn(turn_id.clone()))?
            .ok_or_else(|| EngineError::TurnNotFound(turn_id.clone()))?;
        if !matches!(
            projected.state,
            TurnState::AwaitingReconcile | TurnState::Interrupted
        ) {
            return Err(EngineError::InvalidTurnState {
                expected: "AwaitingReconcile or Interrupted",
                actual: projected.state,
            });
        }

        let effects = project_events(
            writer.events(),
            EffectLedgerProjection::for_turn(turn_id.clone()),
        )?;
        let mut machine = TurnMachine::from_projection(projected, self.config.clone());
        let metadata = collect_effect_metadata(writer.events(), turn_id);
        let mut items = Vec::new();

        for mut effect in effects {
            if effect.state().is_settled() {
                continue;
            }
            if effect.state() == EffectState::Dispatched {
                let note = "crash-stranded Dispatched effect moved to UnknownOutcome".to_owned();
                effect.transition_to(EffectState::UnknownOutcome, Some(note.clone()))?;
                writer
                    .append(
                        self.clock.as_ref(),
                        VisibilityScope::AuditOnly,
                        SessionEventPayload::EffectTransitioned {
                            turn_id: turn_id.clone(),
                            effect_id: effect.effect_id().clone(),
                            call_id: effect.call_id().clone(),
                            state: EffectState::UnknownOutcome,
                            evidence_note: Some(note),
                        },
                    )
                    .await?;
            }

            let meta = metadata.get(effect.effect_id());
            let outcome = match meta.and_then(|m| self.tools.get(&m.tool_name)) {
                Some(handler) => handler.reconcile(effect.call_id()).await?,
                None => ReconcileOutcome::RequiresManualReview {
                    evidence: "tool handler unavailable for automated reconciliation".to_owned(),
                },
            };

            let step_id = meta.map_or_else(StepId::generate, |m| m.step_id.clone());
            let resulting_state = self
                .apply_reconcile_outcome(
                    &mut writer,
                    &mut machine,
                    turn_id,
                    &step_id,
                    &mut effect,
                    &outcome,
                )
                .await?;
            items.push(ReconcileItem {
                effect_id: effect.effect_id().clone(),
                call_id: effect.call_id().clone(),
                outcome,
                resulting_state,
            });
        }

        if items.is_empty() {
            writer
                .append(
                    self.clock.as_ref(),
                    VisibilityScope::AuditOnly,
                    SessionEventPayload::AuditNote {
                        category: "reconcile_already_settled".to_owned(),
                        detail: format!("turn {turn_id} has no unsettled effects to reconcile"),
                    },
                )
                .await?;
        }

        let updated_effects = project_events(
            writer.events(),
            EffectLedgerProjection::for_turn(turn_id.clone()),
        )?;
        let all_settled = updated_effects.iter().all(|e| e.state().is_settled());

        Ok(ReconcileReport {
            turn_id: turn_id.clone(),
            items,
            all_settled,
        })
    }

    /// Applies an explicit operator decision for an `UnknownOutcome` (or `Dispatched`) effect.
    ///
    /// Settling an already-settled effect is idempotent (records an audit note and
    /// suppresses duplicate settlement events).
    ///
    /// # Errors
    /// Returns [`EngineError`] if the turn or effect is missing or the turn is in an invalid state.
    pub async fn resolve_effect_manually(
        &self,
        session_id: &SessionId,
        turn_id: &TurnId,
        effect_id: &EffectId,
        outcome: ReconcileOutcome,
    ) -> Result<EffectState, EngineError> {
        let mut writer = SessionWriter::load(self.store.as_ref(), session_id).await?;
        let projected = project_events(writer.events(), TurnProjection::for_turn(turn_id.clone()))?
            .ok_or_else(|| EngineError::TurnNotFound(turn_id.clone()))?;
        let mut machine = TurnMachine::from_projection(projected, self.config.clone());

        let effects = project_events(
            writer.events(),
            EffectLedgerProjection::for_turn(turn_id.clone()),
        )?;
        let mut effect = effects
            .into_iter()
            .find(|e| e.effect_id() == effect_id)
            .ok_or_else(|| EngineError::EffectNotFound(effect_id.clone()))?;

        if effect.state().is_settled() {
            writer
                .append(
                    self.clock.as_ref(),
                    VisibilityScope::AuditOnly,
                    SessionEventPayload::AuditNote {
                        category: "duplicate_tool_completion_ignored".to_owned(),
                        detail: format!(
                            "effect {effect_id} (call {}) already settled in {:?}",
                            effect.call_id(),
                            effect.state()
                        ),
                    },
                )
                .await?;
            return Ok(effect.state());
        }

        if !matches!(
            machine.state(),
            TurnState::AwaitingReconcile | TurnState::Interrupted
        ) {
            writer
                .append(
                    self.clock.as_ref(),
                    VisibilityScope::AuditOnly,
                    SessionEventPayload::AuditNote {
                        category: "late_tool_completion_ignored".to_owned(),
                        detail: format!(
                            "turn {turn_id} is in {:?}, ignoring late manual resolution for effect {effect_id}",
                            machine.state()
                        ),
                    },
                )
                .await?;
            return Err(EngineError::InvalidTurnState {
                expected: "AwaitingReconcile or Interrupted",
                actual: machine.state(),
            });
        }

        if effect.state() == EffectState::Dispatched {
            let note = "manual resolution moving Dispatched effect to UnknownOutcome".to_owned();
            effect.transition_to(EffectState::UnknownOutcome, Some(note.clone()))?;
            writer
                .append(
                    self.clock.as_ref(),
                    VisibilityScope::AuditOnly,
                    SessionEventPayload::EffectTransitioned {
                        turn_id: turn_id.clone(),
                        effect_id: effect.effect_id().clone(),
                        call_id: effect.call_id().clone(),
                        state: EffectState::UnknownOutcome,
                        evidence_note: Some(note),
                    },
                )
                .await?;
        }

        let metadata = collect_effect_metadata(writer.events(), turn_id);
        let step_id = metadata
            .get(effect_id)
            .map_or_else(StepId::generate, |m| m.step_id.clone());

        self.apply_reconcile_outcome(
            &mut writer,
            &mut machine,
            turn_id,
            &step_id,
            &mut effect,
            &outcome,
        )
        .await
    }

    /// Resumes a turn paused in [`TurnState::AwaitingReconcile`] once all effects have settled.
    ///
    /// # Errors
    /// Returns [`EngineError::UnsettledEffectsBlockResume`] if any effect remains unsettled.
    pub async fn resume_turn(
        &self,
        session_id: &SessionId,
        turn_id: &TurnId,
        mut model_call: ModelCallRequest,
        cancel: &CancellationToken,
        observer: &dyn TurnObserver,
    ) -> Result<TurnRunResult, EngineError> {
        bind_continuation_scope(&mut model_call, session_id);
        let call_spec = self.provider.resolve_call(model_call.clone())?;
        let mut writer = SessionWriter::load(self.store.as_ref(), session_id).await?;
        let projected = project_events(writer.events(), TurnProjection::for_turn(turn_id.clone()))?
            .ok_or_else(|| EngineError::TurnNotFound(turn_id.clone()))?;
        if projected.state != TurnState::AwaitingReconcile {
            return Err(EngineError::InvalidTurnState {
                expected: "AwaitingReconcile",
                actual: projected.state,
            });
        }

        let effects = project_events(
            writer.events(),
            EffectLedgerProjection::for_turn(turn_id.clone()),
        )?;
        let mut machine = TurnMachine::from_projection(projected, self.config.clone());
        let transition = match machine.resume_after_reconcile(&effects)? {
            Ok(t) => t,
            Err(count) => return Err(EngineError::UnsettledEffectsBlockResume { count }),
        };
        self.persist_transition(&mut writer, turn_id, &transition, observer)
            .await?;

        self.drive_running_turn(
            session_id,
            &mut writer,
            &mut machine,
            &model_call,
            &call_spec,
            cancel,
            observer,
        )
        .await
    }

    async fn apply_reconcile_outcome(
        &self,
        writer: &mut SessionWriter<'_>,
        machine: &mut TurnMachine,
        turn_id: &TurnId,
        step_id: &StepId,
        effect: &mut EffectRecord,
        outcome: &ReconcileOutcome,
    ) -> Result<EffectState, EngineError> {
        match outcome {
            ReconcileOutcome::ConfirmedSucceeded { summary } => {
                effect.transition_to(EffectState::Succeeded, Some(summary.clone()))?;
                writer
                    .append(
                        self.clock.as_ref(),
                        VisibilityScope::AuditOnly,
                        SessionEventPayload::EffectTransitioned {
                            turn_id: turn_id.clone(),
                            effect_id: effect.effect_id().clone(),
                            call_id: effect.call_id().clone(),
                            state: EffectState::Succeeded,
                            evidence_note: Some(summary.clone()),
                        },
                    )
                    .await?;
                settle_tool_call(
                    self.clock.as_ref(),
                    writer,
                    machine,
                    turn_id,
                    step_id,
                    effect.call_id().clone(),
                    summary.clone(),
                    false,
                )
                .await?;
                Ok(EffectState::Succeeded)
            }
            ReconcileOutcome::ConfirmedNotApplied { reason } => {
                effect.transition_to(EffectState::Failed, Some(reason.clone()))?;
                writer
                    .append(
                        self.clock.as_ref(),
                        VisibilityScope::AuditOnly,
                        SessionEventPayload::EffectTransitioned {
                            turn_id: turn_id.clone(),
                            effect_id: effect.effect_id().clone(),
                            call_id: effect.call_id().clone(),
                            state: EffectState::Failed,
                            evidence_note: Some(reason.clone()),
                        },
                    )
                    .await?;
                settle_tool_call(
                    self.clock.as_ref(),
                    writer,
                    machine,
                    turn_id,
                    step_id,
                    effect.call_id().clone(),
                    format!("reconciled as not applied: {reason}"),
                    true,
                )
                .await?;
                Ok(EffectState::Failed)
            }
            ReconcileOutcome::RequiresManualReview { evidence } => {
                writer
                    .append(
                        self.clock.as_ref(),
                        VisibilityScope::AuditOnly,
                        SessionEventPayload::AuditNote {
                            category: "reconcile_manual_review".to_owned(),
                            detail: format!("effect {}: {evidence}", effect.effect_id()),
                        },
                    )
                    .await?;
                Ok(effect.state())
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn drive_running_turn(
        &self,
        session_id: &SessionId,
        writer: &mut SessionWriter<'_>,
        machine: &mut TurnMachine,
        base_model_call: &ModelCallRequest,
        initial_call_spec: &ModelCallSpec,
        cancel: &CancellationToken,
        observer: &dyn TurnObserver,
    ) -> Result<TurnRunResult, EngineError> {
        let turn_id = machine.turn_id().clone();

        loop {
            if cancel.is_cancelled() {
                let reason = "turn cancelled before step start".to_owned();
                let t = machine.mark_interrupted(&reason)?;
                self.persist_transition(writer, &turn_id, &t, observer)
                    .await?;
                self.persist_turn_ended(writer, &turn_id, machine.state(), &reason)
                    .await?;
                return Ok(Self::build_result(
                    session_id,
                    machine,
                    TurnTerminal::Interrupted { reason },
                ));
            }

            let step_id = StepId::generate();
            let step_index = match machine.begin_step_with_id(step_id.clone()) {
                Ok(idx) => idx,
                Err(exhausted) => {
                    let reason = format!(
                        "step budget exhausted after {} of {} steps",
                        exhausted.executed, exhausted.max
                    );
                    let t = machine.mark_failed(&reason)?;
                    self.persist_transition(writer, &turn_id, &t, observer)
                        .await?;
                    self.persist_turn_ended(writer, &turn_id, machine.state(), &reason)
                        .await?;
                    return Ok(Self::build_result(
                        session_id,
                        machine,
                        TurnTerminal::MaxStepsReached {
                            steps_executed: exhausted.executed,
                        },
                    ));
                }
            };

            let step_call_spec = if let Some(policy) = &self.step_policy {
                let mut adjusted = policy.adjust_step_call(
                    &StepPolicyContext {
                        session_id,
                        turn_id: &turn_id,
                        step_index,
                        verification_attempts: machine.verification_attempts(),
                    },
                    base_model_call.clone(),
                );
                bind_continuation_scope(&mut adjusted, session_id);
                self.provider.resolve_call(adjusted)?
            } else {
                initial_call_spec.clone()
            };

            let activated_tools = project_events(writer.events(), ActivatedToolsProjection::new());
            let step_tool_plan = self.tools.plan_for_step(&activated_tools);

            let snapshot = StepSnapshot::capture(
                turn_id.clone(),
                step_id.clone(),
                step_index,
                step_call_spec,
                step_tool_plan.specs().to_vec(),
                &self.tool_schema_policy,
            )?;

            writer
                .append(
                    self.clock.as_ref(),
                    VisibilityScope::AuditOnly,
                    SessionEventPayload::StepStarted {
                        turn_id: turn_id.clone(),
                        step_id: step_id.clone(),
                        step_index,
                    },
                )
                .await?;

            let target_identity = snapshot.call_spec.identity();
            let current_effort = snapshot
                .call_spec
                .options
                .reasoning
                .as_ref()
                .and_then(|r| r.effort.clone());
            if let Some(previous_effort) =
                last_effort_for_identity(writer.events(), &target_identity)
                && previous_effort != current_effort
            {
                writer
                    .append(
                        self.clock.as_ref(),
                        VisibilityScope::ModelEligible,
                        SessionEventPayload::ReasoningEffortChanged {
                            turn_id: Some(turn_id.clone()),
                            origin: Some(target_identity),
                            previous: previous_effort,
                            effort: current_effort,
                        },
                    )
                    .await?;
            }

            let assembly_options = ContextAssemblyOptions {
                target_model: Some(snapshot.call_spec.identity()),
                cross_model_reasoning: self.config.cross_model_reasoning,
            };
            let assembled = self.assembler.assemble_with_options(
                writer.events(),
                self.curator.as_ref(),
                &assembly_options,
            )?;
            let reasoning_message_count = assembled
                .messages
                .iter()
                .filter(|msg| {
                    msg.parts
                        .iter()
                        .any(|part| matches!(part, ContentPart::Reasoning { .. }))
                })
                .count();
            let model_request = ModelRequest {
                call_spec: snapshot.call_spec.clone(),
                messages: assembled.messages,
                tools: snapshot.tools.clone(),
            };

            writer
                .append(
                    self.clock.as_ref(),
                    VisibilityScope::AuditOnly,
                    SessionEventPayload::ModelRequestDispatched {
                        turn_id: turn_id.clone(),
                        step_id: step_id.clone(),
                        call_spec: Box::new(snapshot.call_spec.clone()),
                        message_count: model_request.messages.len(),
                        tool_names: snapshot
                            .tools
                            .iter()
                            .map(|tool| tool.name.clone())
                            .collect(),
                        cross_model_reasoning: Some(self.config.cross_model_reasoning),
                        reasoning_message_count: Some(reasoning_message_count),
                    },
                )
                .await?;

            let stream_result = match self.provider.stream_call(&model_request, cancel).await {
                Ok(stream) => {
                    collect_model_stream(stream, cancel, |chunk| {
                        observer.on_stream_chunk(&turn_id, &step_id, chunk);
                    })
                    .await
                }
                Err(err) => Err(err),
            };

            let model_response = match stream_result {
                Ok(resp) => {
                    if cancel.is_cancelled() {
                        let reason = "late model response ignored after cancellation".to_owned();
                        writer
                            .append(
                                self.clock.as_ref(),
                                VisibilityScope::AuditOnly,
                                SessionEventPayload::AuditNote {
                                    category: "late_model_response_ignored".to_owned(),
                                    detail: reason.clone(),
                                },
                            )
                            .await?;
                        self.persist_step_ended(writer, machine, &turn_id, &step_id, step_index)
                            .await?;
                        let t = machine.mark_interrupted(&reason)?;
                        self.persist_transition(writer, &turn_id, &t, observer)
                            .await?;
                        self.persist_turn_ended(writer, &turn_id, machine.state(), &reason)
                            .await?;
                        return Ok(Self::build_result(
                            session_id,
                            machine,
                            TurnTerminal::Interrupted { reason },
                        ));
                    }
                    match machine.accept_model_response(&step_id) {
                        ModelResponseAcceptance::Accepted => resp,
                        ModelResponseAcceptance::IgnoredLate { reason } => {
                            writer
                                .append(
                                    self.clock.as_ref(),
                                    VisibilityScope::AuditOnly,
                                    SessionEventPayload::AuditNote {
                                        category: "late_model_response_ignored".to_owned(),
                                        detail: reason.clone(),
                                    },
                                )
                                .await?;
                            self.persist_step_ended(
                                writer, machine, &turn_id, &step_id, step_index,
                            )
                            .await?;
                            let t = machine.mark_failed(&reason)?;
                            self.persist_transition(writer, &turn_id, &t, observer)
                                .await?;
                            self.persist_turn_ended(writer, &turn_id, machine.state(), &reason)
                                .await?;
                            return Ok(Self::build_result(
                                session_id,
                                machine,
                                TurnTerminal::Failed { reason },
                            ));
                        }
                    }
                }
                Err(hameo_llm::LlmError::Cancelled) => {
                    let reason = "model stream cancelled".to_owned();
                    writer
                        .append(
                            self.clock.as_ref(),
                            VisibilityScope::AuditOnly,
                            SessionEventPayload::AuditNote {
                                category: "model_cancelled".to_owned(),
                                detail: reason.clone(),
                            },
                        )
                        .await?;
                    self.persist_step_ended(writer, machine, &turn_id, &step_id, step_index)
                        .await?;
                    let t = machine.mark_interrupted(&reason)?;
                    self.persist_transition(writer, &turn_id, &t, observer)
                        .await?;
                    self.persist_turn_ended(writer, &turn_id, machine.state(), &reason)
                        .await?;
                    return Ok(Self::build_result(
                        session_id,
                        machine,
                        TurnTerminal::Interrupted { reason },
                    ));
                }
                Err(err) => {
                    // Model/API errors skip VerificationGate to avoid error-retry spirals.
                    let reason = err.to_string();
                    writer
                        .append(
                            self.clock.as_ref(),
                            VisibilityScope::AuditOnly,
                            SessionEventPayload::AuditNote {
                                category: "model_error".to_owned(),
                                detail: reason.clone(),
                            },
                        )
                        .await?;
                    self.persist_step_ended(writer, machine, &turn_id, &step_id, step_index)
                        .await?;
                    let t = machine.mark_failed(&reason)?;
                    self.persist_transition(writer, &turn_id, &t, observer)
                        .await?;
                    self.persist_turn_ended(writer, &turn_id, machine.state(), &reason)
                        .await?;
                    return Ok(Self::build_result(
                        session_id,
                        machine,
                        TurnTerminal::Failed { reason },
                    ));
                }
            };

            writer
                .append(
                    self.clock.as_ref(),
                    VisibilityScope::ModelEligible,
                    SessionEventPayload::AssistantOutput {
                        turn_id: turn_id.clone(),
                        step_id: step_id.clone(),
                        message: model_response.message.clone(),
                        reasoning: model_response.reasoning.clone(),
                        reasoning_meta: model_response.reasoning_meta.clone(),
                        origin: Some(snapshot.call_spec.identity()),
                        refusal: model_response.refusal.clone(),
                        provider_response_id: model_response.provider_response_id.clone(),
                        usage: model_response.usage,
                        finish_reason: model_response.finish_reason,
                    },
                )
                .await?;

            if model_response.message.has_tool_calls() {
                let batch_executor = ToolBatchExecutor::new(
                    self.clock.as_ref(),
                    &self.tools,
                    &step_tool_plan,
                    &self.tool_pipeline,
                    self.config.max_concurrent_read_only_tools,
                );
                let batch_outcome = if model_response.finish_reason == FinishReason::Length {
                    batch_executor
                        .settle_truncated_tool_calls(
                            writer,
                            machine,
                            &turn_id,
                            &step_id,
                            &model_response.message,
                        )
                        .await?
                } else {
                    batch_executor
                        .execute_batch(
                            session_id,
                            writer,
                            machine,
                            &turn_id,
                            &step_id,
                            &model_response.message,
                            cancel,
                        )
                        .await?
                };
                self.persist_step_ended(writer, machine, &turn_id, &step_id, step_index)
                    .await?;

                if !batch_outcome.unsettled_effect_ids.is_empty() {
                    let reason = format!(
                        "paused for reconciliation of {} unsettled effect(s)",
                        batch_outcome.unsettled_effect_ids.len()
                    );
                    let t = machine.pause_for_reconcile(&reason)?;
                    self.persist_transition(writer, &turn_id, &t, observer)
                        .await?;
                    return Ok(Self::build_result(
                        session_id,
                        machine,
                        TurnTerminal::AwaitingReconcile {
                            unsettled_effect_ids: batch_outcome.unsettled_effect_ids,
                        },
                    ));
                }

                if batch_outcome.interrupted {
                    let reason = "turn interrupted during tool execution".to_owned();
                    let t = machine.mark_interrupted(&reason)?;
                    self.persist_transition(writer, &turn_id, &t, observer)
                        .await?;
                    self.persist_turn_ended(writer, &turn_id, machine.state(), &reason)
                        .await?;
                    return Ok(Self::build_result(
                        session_id,
                        machine,
                        TurnTerminal::Interrupted { reason },
                    ));
                }

                machine.record_tools_settled(batch_outcome.total_calls);
                continue;
            }

            self.persist_step_ended(writer, machine, &turn_id, &step_id, step_index)
                .await?;

            let verify_transition = machine.enter_verifying()?;
            self.persist_transition(writer, &turn_id, &verify_transition, observer)
                .await?;

            let effects = project_events(
                writer.events(),
                EffectLedgerProjection::for_turn(turn_id.clone()),
            )?;
            let unsettled_effect_ids: Vec<EffectId> = effects
                .iter()
                .filter(|effect| !effect.state().is_settled())
                .map(|effect| effect.effect_id().clone())
                .collect();

            let verify_ctx = VerificationContext {
                session_id,
                turn_id: &turn_id,
                effects: &effects,
                events: writer.events(),
            };
            let report = self.verification_gate.evaluate(&verify_ctx)?;
            let summary = format!(
                "overall={:?}, findings={}",
                report.overall,
                report.findings.len()
            );
            writer
                .append(
                    self.clock.as_ref(),
                    VisibilityScope::AuditOnly,
                    SessionEventPayload::VerificationRecorded {
                        turn_id: turn_id.clone(),
                        verdict: report.overall,
                        summary,
                    },
                )
                .await?;

            match machine.apply_verification(&report, unsettled_effect_ids)? {
                VerificationTransitionOutcome::Completed { transitions } => {
                    for t in &transitions {
                        self.persist_transition(writer, &turn_id, t, observer)
                            .await?;
                    }
                    self.persist_turn_ended(writer, &turn_id, machine.state(), "verified complete")
                        .await?;
                    return Ok(Self::build_result(
                        session_id,
                        machine,
                        TurnTerminal::VerifiedComplete {
                            message: model_response.message,
                        },
                    ));
                }
                VerificationTransitionOutcome::PauseForReconcile {
                    transitions,
                    unsettled_effect_ids,
                } => {
                    for t in &transitions {
                        self.persist_transition(writer, &turn_id, t, observer)
                            .await?;
                    }
                    return Ok(Self::build_result(
                        session_id,
                        machine,
                        TurnTerminal::AwaitingReconcile {
                            unsettled_effect_ids,
                        },
                    ));
                }
                VerificationTransitionOutcome::RepairAndContinue {
                    transitions,
                    feedback,
                } => {
                    if let Some((first, rest)) = transitions.split_first() {
                        self.persist_transition(writer, &turn_id, first, observer)
                            .await?;
                        writer
                            .append(
                                self.clock.as_ref(),
                                VisibilityScope::ModelEligible,
                                SessionEventPayload::VerificationFeedback {
                                    turn_id: turn_id.clone(),
                                    message: Message::text(Role::Developer, feedback),
                                },
                            )
                            .await?;
                        for t in rest {
                            self.persist_transition(writer, &turn_id, t, observer)
                                .await?;
                        }
                    }
                }
                VerificationTransitionOutcome::Exhausted { transitions } => {
                    for t in &transitions {
                        self.persist_transition(writer, &turn_id, t, observer)
                            .await?;
                    }
                    let reason = match report.overall {
                        VerificationVerdict::Inconclusive => {
                            "verification verdict inconclusive".to_owned()
                        }
                        _ => format!(
                            "verification failed after {} attempt(s)",
                            machine.verification_attempts()
                        ),
                    };
                    self.persist_turn_ended(writer, &turn_id, machine.state(), &reason)
                        .await?;
                    return Ok(Self::build_result(
                        session_id,
                        machine,
                        TurnTerminal::VerificationFailed { report },
                    ));
                }
            }
        }
    }

    async fn persist_transition(
        &self,
        writer: &mut SessionWriter<'_>,
        turn_id: &TurnId,
        transition: &TurnStateTransition,
        observer: &dyn TurnObserver,
    ) -> Result<(), EngineError> {
        writer
            .append(
                self.clock.as_ref(),
                VisibilityScope::AuditOnly,
                SessionEventPayload::TurnStateChanged {
                    turn_id: turn_id.clone(),
                    from: transition.from,
                    to: transition.to,
                    reason: transition.reason.clone(),
                },
            )
            .await?;
        observer.on_state_changed(turn_id, transition);
        Ok(())
    }

    async fn persist_step_ended(
        &self,
        writer: &mut SessionWriter<'_>,
        machine: &mut TurnMachine,
        turn_id: &TurnId,
        step_id: &StepId,
        step_index: u32,
    ) -> Result<(), EngineError> {
        machine.finish_step(step_id);
        writer
            .append(
                self.clock.as_ref(),
                VisibilityScope::AuditOnly,
                SessionEventPayload::StepEnded {
                    turn_id: turn_id.clone(),
                    step_id: step_id.clone(),
                    step_index,
                },
            )
            .await
    }

    async fn persist_turn_ended(
        &self,
        writer: &mut SessionWriter<'_>,
        turn_id: &TurnId,
        final_state: TurnState,
        reason: &str,
    ) -> Result<(), EngineError> {
        writer
            .append(
                self.clock.as_ref(),
                VisibilityScope::AuditOnly,
                SessionEventPayload::TurnEnded {
                    turn_id: turn_id.clone(),
                    final_state,
                    reason: reason.to_owned(),
                },
            )
            .await
    }

    fn build_result(
        session_id: &SessionId,
        machine: &TurnMachine,
        terminal: TurnTerminal,
    ) -> TurnRunResult {
        TurnRunResult {
            session_id: session_id.clone(),
            turn_id: machine.turn_id().clone(),
            final_state: machine.state(),
            steps_executed: machine.steps_executed(),
            verification_attempts: machine.verification_attempts(),
            terminal,
        }
    }
}

struct EffectMetadata {
    step_id: StepId,
    tool_name: String,
}

fn collect_effect_metadata(
    events: &[SessionEventEnvelope],
    target_turn: &TurnId,
) -> BTreeMap<EffectId, EffectMetadata> {
    let mut tool_names_by_call = BTreeMap::new();
    let mut result = BTreeMap::new();

    for event in events {
        match &event.payload {
            SessionEventPayload::ToolCalled {
                turn_id,
                call_id,
                name,
                ..
            } if turn_id == target_turn => {
                tool_names_by_call.insert(call_id.clone(), name.clone());
            }
            SessionEventPayload::EffectPrepared {
                turn_id,
                step_id,
                effect_id,
                call_id,
                ..
            } if turn_id == target_turn => {
                let tool_name = tool_names_by_call.get(call_id).cloned().unwrap_or_default();
                result.insert(
                    effect_id.clone(),
                    EffectMetadata {
                        step_id: step_id.clone(),
                        tool_name,
                    },
                );
            }
            _ => {}
        }
    }

    result
}

fn bind_continuation_scope(model_call: &mut ModelCallRequest, session_id: &SessionId) {
    if let Some(cont) = model_call.options.continuation.as_mut()
        && matches!(cont.mode, ContinuationMode::AutoChain)
        && cont.scope_key.is_none()
    {
        cont.scope_key = Some(session_id.as_str().to_owned());
    }
}

fn last_effort_for_identity(
    events: &[SessionEventEnvelope],
    target: &ModelIdentity,
) -> Option<Option<ReasoningEffort>> {
    for ev in events.iter().rev() {
        match &ev.payload {
            SessionEventPayload::ReasoningEffortChanged { origin, effort, .. }
                if origin.as_ref() == Some(target) =>
            {
                return Some(effort.clone());
            }
            SessionEventPayload::ModelRequestDispatched { call_spec, .. }
                if &call_spec.identity() == target =>
            {
                return Some(
                    call_spec
                        .options
                        .reasoning
                        .as_ref()
                        .and_then(|r| r.effort.clone()),
                );
            }
            _ => {}
        }
    }
    None
}

pub(crate) struct SessionWriter<'a> {
    store: &'a dyn SessionStore,
    session_id: &'a SessionId,
    events: Vec<SessionEventEnvelope>,
    next_seq: EventSeq,
}

impl<'a> SessionWriter<'a> {
    async fn load(
        store: &'a dyn SessionStore,
        session_id: &'a SessionId,
    ) -> Result<Self, EngineError> {
        let events = store.read_all(session_id).await?;
        let next_seq =
            EventSeq::new(u64::try_from(events.len()).map_err(|_| {
                hameo_session::SessionError::Storage("event count overflow".into())
            })?);
        Ok(Self {
            store,
            session_id,
            events,
            next_seq,
        })
    }

    pub(crate) fn events(&self) -> &[SessionEventEnvelope] {
        &self.events
    }

    pub(crate) async fn append(
        &mut self,
        clock: &dyn Clock,
        visibility: VisibilityScope,
        payload: SessionEventPayload,
    ) -> Result<(), EngineError> {
        let seq = self.next_seq;
        let next = seq
            .next()
            .map_err(|err| hameo_session::SessionError::Storage(err.to_string()))?;
        let envelope = SessionEventEnvelope {
            seq,
            timestamp_ms: clock.now_ms(),
            schema_version: SchemaVersion::CURRENT,
            visibility,
            ignorable: false,
            payload,
        };
        self.store.append(self.session_id, envelope.clone()).await?;
        self.events.push(envelope);
        self.next_seq = next;
        Ok(())
    }
}
