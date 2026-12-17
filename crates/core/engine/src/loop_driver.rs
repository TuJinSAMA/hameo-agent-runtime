use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use hameo_context::AcceptEligibleCurator;
use hameo_context::ContextAssembler;
use hameo_context::ContextAssemblyOptions;
use hameo_context::ContextCompactor;
use hameo_context::ContextCurator;
use hameo_context::DeterministicLocalCompactor;
use hameo_context::InstructionLoadContext;
use hameo_context::InstructionProvider;
use hameo_context::LinearContextAssembler;
use hameo_context::diff_instructions_against_events;
use hameo_context::plan_compaction;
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
use hameo_llm::TokenUsage;
use hameo_llm::collect_model_stream;
use hameo_protocol::ApprovalMode;
use hameo_protocol::CancellationToken;
use hameo_protocol::Clock;
use hameo_protocol::EffectId;
use hameo_protocol::EffectState;
use hameo_protocol::EventSeq;
use hameo_protocol::InstantSleeper;
use hameo_protocol::ProtocolError;
use hameo_protocol::ReconcileOutcome;
use hameo_protocol::SessionId;
use hameo_protocol::SleepOutcome;
use hameo_protocol::Sleeper;
use hameo_protocol::StepId;
use hameo_protocol::SystemClock;
use hameo_protocol::ToolCallId;
use hameo_protocol::TurnId;
use hameo_protocol::TurnState;
use hameo_protocol::VerificationVerdict;
use hameo_session::SchemaVersion;
use hameo_session::SessionErrorInfo;
use hameo_session::SessionEventEnvelope;
use hameo_session::SessionEventPayload;
use hameo_session::SessionStore;
use hameo_session::UserInputSource;
use hameo_session::VisibilityScope;
use hameo_session::project_events;
use hameo_tools::ActivatedToolsProjection;
use hameo_tools::EffectLedgerProjection;
use hameo_tools::EffectRecord;
use hameo_tools::ToolCatalog;
use hameo_tools::ToolPipeline;
use hameo_tools::ToolRegistry;
use hameo_tools::ToolSchemaPolicy;
use hameo_tools::sha256_digest;
use hameo_verify::VerificationContext;
use hameo_verify::VerificationGate;
use serde::Deserialize;
use serde::Serialize;

use crate::runtime::EngineError;
use crate::runtime::RuntimeConfigSpec;
use crate::steer::SteerCloseGuard;
use crate::steer::SteerInbox;
use crate::step::StepSnapshot;
use crate::tool_batch::ToolBatchExecutor;
use crate::tool_batch::settle_tool_call;
use crate::turn::ModelResponseAcceptance;
use crate::turn::ToolCompletionAcceptance;
use crate::turn::TurnMachine;
use crate::turn::TurnProjection;
use crate::turn::TurnStateTransition;
use crate::turn::TurnTerminal;
use crate::turn::VerificationTransitionOutcome;

/// Observer receiving live streaming chunks, stream invalidations, state transitions,
/// and persisted session events during turn execution.
pub trait TurnObserver: Send + Sync {
    /// Invoked whenever a model stream yields a chunk.
    fn on_stream_chunk(&self, _turn_id: &TurnId, _step_id: &StepId, _chunk: &StreamChunk) {}

    /// Invoked before retrying a failed model stream when deltas were already emitted for `step_id`.
    fn on_stream_invalidated(
        &self,
        _turn_id: &TurnId,
        _step_id: &StepId,
        _attempt: u32,
        _reason: &str,
    ) {
    }

    /// Invoked immediately after a validated [`TurnStateTransition`] is persisted.
    fn on_state_changed(&self, _turn_id: &TurnId, _transition: &TurnStateTransition) {}

    /// Invoked immediately after a [`SessionEventEnvelope`] is durably persisted in the store.
    fn on_event_persisted(&self, _event: &SessionEventEnvelope) {}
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
    #[serde(default)]
    pub usage: TokenUsage,
}

/// Optional per-turn execution overrides supplied at turn start or resume time.
#[derive(Clone, Debug, Default)]
pub struct TurnExecutionOptions {
    pub approval_mode: Option<ApprovalMode>,
    pub steer_inbox: Option<SteerInbox>,
}

impl TurnExecutionOptions {
    /// Overrides the active [`ApprovalMode`] for tool invocations during this turn.
    #[must_use]
    pub const fn with_approval_mode(mut self, mode: ApprovalMode) -> Self {
        self.approval_mode = Some(mode);
        self
    }

    /// Attaches a [`SteerInbox`] for step-boundary mid-turn user message injection.
    #[must_use]
    pub fn with_steer_inbox(mut self, inbox: SteerInbox) -> Self {
        self.steer_inbox = Some(inbox);
        self
    }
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

/// Outcome of [`AgentRuntime::recover_stranded_turn`] closing a turn abandoned by a
/// previous host process.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrandedTurnRecovery {
    pub turn_id: TurnId,
    pub previous_state: TurnState,
    pub recovered_state: TurnState,
    pub unsettled_effect_ids: Vec<EffectId>,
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
    instruction_provider: Option<Arc<dyn InstructionProvider>>,
    compactor: Arc<dyn ContextCompactor>,
    tools: ToolCatalog,
    tool_pipeline: ToolPipeline,
    tool_schema_policy: ToolSchemaPolicy,
    verification_gate: VerificationGate,
    step_policy: Option<Arc<dyn StepCallPolicy>>,
    clock: Arc<dyn Clock>,
    sleeper: Arc<dyn Sleeper>,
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
            instruction_provider: None,
            compactor: Arc::new(DeterministicLocalCompactor),
            tools: ToolCatalog::new(),
            tool_pipeline: ToolPipeline::new(),
            tool_schema_policy: ToolSchemaPolicy::default(),
            verification_gate: VerificationGate::with_default_invariants(),
            step_policy: None,
            clock: Arc::new(SystemClock),
            sleeper: Arc::new(InstantSleeper),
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

    /// Installs an [`InstructionProvider`] loading ordered system/project/environment instructions.
    #[must_use]
    pub fn with_instruction_provider(mut self, provider: Arc<dyn InstructionProvider>) -> Self {
        self.instruction_provider = Some(provider);
        self
    }

    /// Overrides the [`ContextCompactor`] invoked when context usage crosses budget threshold.
    #[must_use]
    pub fn with_compactor(mut self, compactor: Arc<dyn ContextCompactor>) -> Self {
        self.compactor = compactor;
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

    /// Injects an async [`Sleeper`] used for provider retry backoffs and `Retry-After` delays.
    #[must_use]
    pub fn with_sleeper(mut self, sleeper: Arc<dyn Sleeper>) -> Self {
        self.sleeper = sleeper;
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
            instruction_provider: self.instruction_provider,
            compactor: self.compactor,
            tools: self.tools,
            tool_pipeline: self.tool_pipeline,
            tool_schema_policy: self.tool_schema_policy,
            verification_gate: self.verification_gate,
            step_policy: self.step_policy,
            clock: self.clock,
            sleeper: self.sleeper,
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
    instruction_provider: Option<Arc<dyn InstructionProvider>>,
    compactor: Arc<dyn ContextCompactor>,
    tools: ToolCatalog,
    tool_pipeline: ToolPipeline,
    tool_schema_policy: ToolSchemaPolicy,
    verification_gate: VerificationGate,
    step_policy: Option<Arc<dyn StepCallPolicy>>,
    clock: Arc<dyn Clock>,
    sleeper: Arc<dyn Sleeper>,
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
        let mut writer =
            SessionWriter::load(self.store.as_ref(), session_id, &NoopTurnObserver).await?;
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
        self.run_turn_with_options(req, &TurnExecutionOptions::default(), cancel, observer)
            .await
    }

    /// Executes a new turn with explicit per-turn [`TurnExecutionOptions`].
    ///
    /// # Errors
    /// Returns [`EngineError`] on configuration/provider validation failure, instruction loading
    /// failure, storage error, or illegal state transition.
    pub async fn run_turn_with_options(
        &self,
        req: TurnRunRequest,
        options: &TurnExecutionOptions,
        cancel: &CancellationToken,
        observer: &dyn TurnObserver,
    ) -> Result<TurnRunResult, EngineError> {
        let mut base_model_call = req.model_call;
        bind_continuation_scope(&mut base_model_call, &req.session_id);
        let call_spec = self.provider.resolve_call(base_model_call.clone())?;
        let turn_id = req.turn_id.unwrap_or_else(TurnId::generate);
        let mut writer =
            SessionWriter::load(self.store.as_ref(), &req.session_id, observer).await?;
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

        if let Some(provider) = &self.instruction_provider {
            let effective_approval_mode = options
                .approval_mode
                .or_else(|| self.tool_pipeline.approval_mode())
                .unwrap_or(ApprovalMode::Ask);
            let loaded = provider.load_instructions(&InstructionLoadContext {
                session_id: &req.session_id,
                turn_id: &turn_id,
                approval_mode: effective_approval_mode,
                now_ms: self.clock.now_ms(),
            });
            let mut loaded = match loaded {
                Ok(loaded) => loaded,
                Err(err) => {
                    return self
                        .fail_turn_with_error(
                            &req.session_id,
                            &mut writer,
                            &mut machine,
                            None,
                            err.into(),
                            options,
                            observer,
                        )
                        .await;
                }
            };
            for item in &mut loaded {
                if item.digest.trim().is_empty() {
                    item.digest = sha256_digest(item.content.as_bytes());
                }
            }
            let changes = diff_instructions_against_events(writer.events(), loaded);
            for item in changes {
                let visibility = if item.redacted {
                    VisibilityScope::RedactedEvidence
                } else {
                    VisibilityScope::ModelEligible
                };
                writer
                    .append(
                        self.clock.as_ref(),
                        visibility,
                        SessionEventPayload::InstructionLoaded {
                            source_kind: item.source_kind,
                            source_locator: item.source_locator,
                            digest: item.digest,
                            content: item.content,
                            order_index: item.order_index,
                        },
                    )
                    .await?;
            }
        }

        writer
            .append(
                self.clock.as_ref(),
                VisibilityScope::ModelEligible,
                SessionEventPayload::UserInput {
                    message: req.user_message,
                    turn_id: Some(turn_id.clone()),
                    source: Some(UserInputSource::Initial),
                },
            )
            .await?;

        self.drive_running_turn(
            &req.session_id,
            &mut writer,
            &mut machine,
            &base_model_call,
            &call_spec,
            options,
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
        self.reconcile_turn_with_observer(session_id, turn_id, &NoopTurnObserver)
            .await
    }

    /// Reconciles crash-stranded (`Dispatched`) or `UnknownOutcome` effects while notifying
    /// `observer` of every persisted reconciliation event.
    ///
    /// # Errors
    /// Returns [`EngineError`] if the turn does not exist, is not in an actionable state,
    /// or persistence fails.
    pub async fn reconcile_turn_with_observer(
        &self,
        session_id: &SessionId,
        turn_id: &TurnId,
        observer: &dyn TurnObserver,
    ) -> Result<ReconcileReport, EngineError> {
        let mut writer = SessionWriter::load(self.store.as_ref(), session_id, observer).await?;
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
        self.resolve_effect_manually_with_observer(
            session_id,
            turn_id,
            effect_id,
            outcome,
            &NoopTurnObserver,
        )
        .await
    }

    /// Applies an explicit operator decision for an unsettled effect while notifying `observer`
    /// of every persisted resolution event.
    ///
    /// # Errors
    /// Returns [`EngineError`] if the turn or effect is missing or the turn is in an invalid state.
    pub async fn resolve_effect_manually_with_observer(
        &self,
        session_id: &SessionId,
        turn_id: &TurnId,
        effect_id: &EffectId,
        outcome: ReconcileOutcome,
        observer: &dyn TurnObserver,
    ) -> Result<EffectState, EngineError> {
        let mut writer = SessionWriter::load(self.store.as_ref(), session_id, observer).await?;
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
        model_call: ModelCallRequest,
        cancel: &CancellationToken,
        observer: &dyn TurnObserver,
    ) -> Result<TurnRunResult, EngineError> {
        self.resume_turn_with_options(
            session_id,
            turn_id,
            model_call,
            &TurnExecutionOptions::default(),
            cancel,
            observer,
        )
        .await
    }

    /// Resumes a paused turn with explicit [`TurnExecutionOptions`].
    ///
    /// # Errors
    /// Returns [`EngineError::UnsettledEffectsBlockResume`] if any effect remains unsettled.
    pub async fn resume_turn_with_options(
        &self,
        session_id: &SessionId,
        turn_id: &TurnId,
        mut model_call: ModelCallRequest,
        options: &TurnExecutionOptions,
        cancel: &CancellationToken,
        observer: &dyn TurnObserver,
    ) -> Result<TurnRunResult, EngineError> {
        bind_continuation_scope(&mut model_call, session_id);
        let call_spec = self.provider.resolve_call(model_call.clone())?;
        let mut writer = SessionWriter::load(self.store.as_ref(), session_id, observer).await?;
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
            options,
            cancel,
            observer,
        )
        .await
    }

    /// Closes the latest turn of `session_id` when a previous host process stopped before the
    /// turn reached a terminal or paused state.
    ///
    /// Covers turns left `Idle`, `Running`, or `Verifying`, and turns left `VerificationFailed`
    /// in the middle of a repair (no `TurnEnded`). Recovery never executes anything:
    /// - `Prepared` effects never reached `Dispatched`, so they provably did not run and are
    ///   moved to `Cancelled`.
    /// - Tool calls of the interrupted step without a result and without a dispatched effect
    ///   are settled with a synthetic "not executed" error, so the next model request never
    ///   carries a tool call without its result.
    /// - `Dispatched` / `UnknownOutcome` effects are left for [`Self::reconcile_turn`]; the
    ///   turn then pauses in [`TurnState::AwaitingReconcile`]. Otherwise it ends
    ///   [`TurnState::Interrupted`] (or [`TurnState::Failed`] from `VerificationFailed`).
    ///
    /// Precondition: no executor in this process is driving the turn; calling this while a
    /// turn is live would race its writer. Returns `Ok(None)` when the session has no turn
    /// or its latest turn is already paused or terminal.
    ///
    /// # Errors
    /// Returns [`EngineError`] if reading, projecting, or appending to the session log fails.
    pub async fn recover_stranded_turn(
        &self,
        session_id: &SessionId,
        observer: &dyn TurnObserver,
    ) -> Result<Option<StrandedTurnRecovery>, EngineError> {
        const NOT_EXECUTED: &str = "not executed: the host process stopped before this tool ran";

        let mut writer = SessionWriter::load(self.store.as_ref(), session_id, observer).await?;
        let Some(turn_id) = latest_started_turn(writer.events()) else {
            return Ok(None);
        };
        let Some(projected) =
            project_events(writer.events(), TurnProjection::for_turn(turn_id.clone()))?
        else {
            return Ok(None);
        };
        let previous_state = projected.state;
        let stranded = match previous_state {
            TurnState::Idle | TurnState::Running | TurnState::Verifying => true,
            TurnState::VerificationFailed => projected.terminal_reason.is_none(),
            _ => false,
        };
        if !stranded {
            return Ok(None);
        }

        let mut machine = TurnMachine::from_projection(projected, self.config.clone());
        if previous_state == TurnState::Idle {
            // `Idle` has no direct edge to a paused state; replay the start edge first.
            let transition = machine.start()?;
            self.persist_transition(&mut writer, &turn_id, &transition, observer)
                .await?;
        }

        let effects = project_events(
            writer.events(),
            EffectLedgerProjection::for_turn(turn_id.clone()),
        )?;
        let mut unsettled_effect_ids = Vec::new();
        let mut unsettled_call_ids = BTreeSet::new();
        for effect in &effects {
            match effect.state() {
                EffectState::Prepared => {
                    let mut cancelled = effect.clone();
                    cancelled
                        .transition_to(EffectState::Cancelled, Some(NOT_EXECUTED.to_owned()))?;
                    writer
                        .append(
                            self.clock.as_ref(),
                            VisibilityScope::AuditOnly,
                            SessionEventPayload::EffectTransitioned {
                                turn_id: turn_id.clone(),
                                effect_id: effect.effect_id().clone(),
                                call_id: effect.call_id().clone(),
                                state: EffectState::Cancelled,
                                evidence_note: Some(NOT_EXECUTED.to_owned()),
                            },
                        )
                        .await?;
                }
                state if !state.is_settled() => {
                    unsettled_effect_ids.push(effect.effect_id().clone());
                    unsettled_call_ids.insert(effect.call_id().clone());
                }
                _ => {}
            }
        }

        if machine.state() == TurnState::Running
            && let Some(step_id) = machine.active_step_id().cloned()
        {
            let orphans: Vec<(ToolCallId, String, String)> = writer
                .events()
                .iter()
                .filter_map(|event| match &event.payload {
                    SessionEventPayload::AssistantOutput {
                        turn_id: tid,
                        step_id: sid,
                        message,
                        ..
                    } if tid == &turn_id && sid == &step_id => Some(message),
                    _ => None,
                })
                .flat_map(|message| {
                    message.tool_calls().into_iter().map(|call| {
                        (
                            call.call_id.clone(),
                            call.name.to_owned(),
                            call.arguments_json.to_owned(),
                        )
                    })
                })
                .filter(|(call_id, _, _)| {
                    !machine.settled_call_ids().contains(call_id)
                        && !unsettled_call_ids.contains(call_id)
                })
                .collect();
            for (call_id, name, arguments_json) in orphans {
                if !machine.pending_call_ids().contains(&call_id) {
                    if machine.register_tool_call(&step_id, call_id.clone())
                        != ToolCompletionAcceptance::Accepted
                    {
                        continue;
                    }
                    writer
                        .append(
                            self.clock.as_ref(),
                            VisibilityScope::AuditOnly,
                            SessionEventPayload::ToolCalled {
                                turn_id: turn_id.clone(),
                                step_id: step_id.clone(),
                                call_id: call_id.clone(),
                                name,
                                arguments_json,
                            },
                        )
                        .await?;
                }
                settle_tool_call(
                    self.clock.as_ref(),
                    &mut writer,
                    &mut machine,
                    &turn_id,
                    &step_id,
                    call_id,
                    NOT_EXECUTED.to_owned(),
                    true,
                )
                .await?;
            }
        }

        let (transition, terminal, reason) = if previous_state == TurnState::VerificationFailed {
            let reason = "host process stopped while repairing a failed verification".to_owned();
            (
                machine.mark_failed(reason.clone())?,
                TurnTerminal::Failed {
                    reason: reason.clone(),
                },
                reason,
            )
        } else if unsettled_effect_ids.is_empty() {
            let reason = "host process stopped before the turn finished".to_owned();
            (
                machine.mark_interrupted(reason.clone())?,
                TurnTerminal::Interrupted {
                    reason: reason.clone(),
                },
                reason,
            )
        } else {
            let reason =
                "host process stopped with unsettled effects; reconcile before resuming".to_owned();
            (
                machine.pause_for_reconcile(reason.clone())?,
                TurnTerminal::AwaitingReconcile {
                    unsettled_effect_ids: unsettled_effect_ids.clone(),
                },
                reason,
            )
        };
        self.persist_transition(&mut writer, &turn_id, &transition, observer)
            .await?;
        let usage = sum_turn_usage(writer.events(), &turn_id);
        self.persist_turn_ended(&mut writer, &machine, &terminal, &reason, None, usage)
            .await?;

        Ok(Some(StrandedTurnRecovery {
            turn_id,
            previous_state,
            recovered_state: machine.state(),
            unsettled_effect_ids,
        }))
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
        options: &TurnExecutionOptions,
        cancel: &CancellationToken,
        observer: &dyn TurnObserver,
    ) -> Result<TurnRunResult, EngineError> {
        let _steer_close_guard = SteerCloseGuard(options.steer_inbox.as_ref());
        let turn_id = machine.turn_id().clone();
        let mut turn_usage = sum_turn_usage(writer.events(), &turn_id);

        loop {
            if cancel.is_cancelled() {
                let reason = "turn cancelled before step start".to_owned();
                let t = machine.mark_interrupted(&reason)?;
                self.persist_transition(writer, &turn_id, &t, observer)
                    .await?;
                let terminal = TurnTerminal::Interrupted {
                    reason: reason.clone(),
                };
                self.flush_unread_steers(writer, &turn_id, options.steer_inbox.as_ref())
                    .await?;
                self.persist_turn_ended(writer, machine, &terminal, &reason, None, turn_usage)
                    .await?;
                return Ok(Self::build_result(
                    session_id, machine, terminal, turn_usage,
                ));
            }

            if let Some(inbox) = &options.steer_inbox {
                for msg in inbox.drain() {
                    writer
                        .append(
                            self.clock.as_ref(),
                            VisibilityScope::ModelEligible,
                            SessionEventPayload::UserInput {
                                message: msg,
                                turn_id: Some(turn_id.clone()),
                                source: Some(UserInputSource::Steer),
                            },
                        )
                        .await?;
                }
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
                    let terminal = TurnTerminal::MaxStepsReached {
                        steps_executed: exhausted.executed,
                    };
                    self.flush_unread_steers(writer, &turn_id, options.steer_inbox.as_ref())
                        .await?;
                    self.persist_turn_ended(writer, machine, &terminal, &reason, None, turn_usage)
                        .await?;
                    return Ok(Self::build_result(
                        session_id, machine, terminal, turn_usage,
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
            let compaction = match &self.config.context_budget {
                Some(budget) => plan_compaction(
                    writer.events(),
                    writer.next_seq(),
                    self.assembler.as_ref(),
                    self.curator.as_ref(),
                    &assembly_options,
                    budget,
                    self.compactor.as_ref(),
                ),
                None => Ok(None),
            };
            let compaction = match compaction {
                Ok(plan) => plan,
                Err(err) => {
                    return self
                        .fail_turn_with_error(
                            session_id,
                            writer,
                            machine,
                            Some((&step_id, step_index)),
                            err.into(),
                            options,
                            observer,
                        )
                        .await;
                }
            };
            if let Some(plan) = compaction {
                writer
                    .append(
                        self.clock.as_ref(),
                        VisibilityScope::ModelEligible,
                        SessionEventPayload::ContextCompacted {
                            turn_id: Some(turn_id.clone()),
                            replaced_from_seq: plan.replaced_from_seq,
                            replaced_to_seq: plan.replaced_to_seq,
                            summary_source: plan.summary_source,
                            summary_text: plan.summary_text,
                            estimated_tokens_before: Some(plan.estimated_tokens_before),
                            estimated_tokens_after: Some(plan.estimated_tokens_after),
                        },
                    )
                    .await?;
            }

            let assembled = match self.assembler.assemble_with_options(
                writer.events(),
                self.curator.as_ref(),
                &assembly_options,
            ) {
                Ok(assembled) => assembled,
                Err(err) => {
                    return self
                        .fail_turn_with_error(
                            session_id,
                            writer,
                            machine,
                            Some((&step_id, step_index)),
                            err.into(),
                            options,
                            observer,
                        )
                        .await;
                }
            };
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

            let mut retry_attempt: u32 = 0;
            let mut cumulative_delay_ms: u64 = 0;
            let mut first_failure_ms: Option<u64> = None;

            let stream_result = loop {
                if cancel.is_cancelled() {
                    break Err(hameo_llm::LlmError::Cancelled);
                }
                let mut emitted_stream_deltas = false;
                let attempt_result = match self.provider.stream_call(&model_request, cancel).await {
                    Ok(stream) => {
                        collect_model_stream(stream, cancel, |chunk| {
                            if matches!(
                                chunk,
                                StreamChunk::TextDelta { .. }
                                    | StreamChunk::RefusalDelta { .. }
                                    | StreamChunk::ReasoningDelta { .. }
                                    | StreamChunk::ToolCallDelta { .. }
                            ) {
                                emitted_stream_deltas = true;
                            }
                            observer.on_stream_chunk(&turn_id, &step_id, chunk);
                        })
                        .await
                    }
                    Err(err) => Err(err),
                };

                match attempt_result {
                    Ok(resp) => break Ok(resp),
                    Err(hameo_llm::LlmError::Cancelled) => {
                        break Err(hameo_llm::LlmError::Cancelled);
                    }
                    Err(err) => {
                        let now = self.clock.now_ms();
                        let first_ms = *first_failure_ms.get_or_insert(now);
                        let spent_ms = cumulative_delay_ms.max(now.saturating_sub(first_ms));
                        let entropy = now ^ u64::from(step_index);
                        let Some(decision) = self.config.retry_policy.next_retry(
                            &err,
                            retry_attempt.saturating_add(1),
                            spent_ms,
                            entropy,
                        ) else {
                            break Err(err);
                        };

                        retry_attempt = decision.attempt;
                        let reason = err.to_string();
                        if emitted_stream_deltas {
                            observer.on_stream_invalidated(
                                &turn_id,
                                &step_id,
                                decision.attempt,
                                &reason,
                            );
                        }
                        writer
                            .append(
                                self.clock.as_ref(),
                                VisibilityScope::AuditOnly,
                                SessionEventPayload::ProviderRetry {
                                    turn_id: turn_id.clone(),
                                    step_id: step_id.clone(),
                                    attempt: decision.attempt,
                                    max_attempts: decision.max_attempts,
                                    delay_ms: decision.delay_ms,
                                    retry_after_ms: decision.retry_after_ms,
                                    status_code: decision.status_code,
                                    reason,
                                    invalidated_stream: emitted_stream_deltas,
                                },
                            )
                            .await?;

                        match self.sleeper.sleep_ms(decision.delay_ms, cancel).await {
                            SleepOutcome::Elapsed => {
                                cumulative_delay_ms =
                                    cumulative_delay_ms.saturating_add(decision.delay_ms);
                            }
                            SleepOutcome::Cancelled => {
                                break Err(hameo_llm::LlmError::Cancelled);
                            }
                        }
                    }
                }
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
                        let terminal = TurnTerminal::Interrupted {
                            reason: reason.clone(),
                        };
                        self.flush_unread_steers(writer, &turn_id, options.steer_inbox.as_ref())
                            .await?;
                        self.persist_turn_ended(
                            writer, machine, &terminal, &reason, None, turn_usage,
                        )
                        .await?;
                        return Ok(Self::build_result(
                            session_id, machine, terminal, turn_usage,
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
                            let terminal = TurnTerminal::Failed {
                                reason: reason.clone(),
                            };
                            self.flush_unread_steers(
                                writer,
                                &turn_id,
                                options.steer_inbox.as_ref(),
                            )
                            .await?;
                            self.persist_turn_ended(
                                writer, machine, &terminal, &reason, None, turn_usage,
                            )
                            .await?;
                            return Ok(Self::build_result(
                                session_id, machine, terminal, turn_usage,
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
                    let terminal = TurnTerminal::Interrupted {
                        reason: reason.clone(),
                    };
                    self.flush_unread_steers(writer, &turn_id, options.steer_inbox.as_ref())
                        .await?;
                    self.persist_turn_ended(writer, machine, &terminal, &reason, None, turn_usage)
                        .await?;
                    return Ok(Self::build_result(
                        session_id, machine, terminal, turn_usage,
                    ));
                }
                Err(err) => {
                    // Model/API errors skip VerificationGate to avoid error-retry spirals.
                    let reason = err.to_string();
                    let pe = ProtocolError::from(err);
                    let error_info = Some(SessionErrorInfo {
                        code: pe.code(),
                        kind: pe.kind(),
                    });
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
                    let terminal = TurnTerminal::Failed {
                        reason: reason.clone(),
                    };
                    self.flush_unread_steers(writer, &turn_id, options.steer_inbox.as_ref())
                        .await?;
                    self.persist_turn_ended(
                        writer, machine, &terminal, &reason, error_info, turn_usage,
                    )
                    .await?;
                    return Ok(Self::build_result(
                        session_id, machine, terminal, turn_usage,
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
            if let Some(usage) = model_response.usage {
                turn_usage.accumulate(&usage);
            }

            if model_response.message.has_tool_calls() {
                let batch_executor = ToolBatchExecutor::new(
                    self.clock.as_ref(),
                    &self.tools,
                    &step_tool_plan,
                    &self.tool_pipeline,
                    self.config.max_concurrent_read_only_tools,
                    options.approval_mode,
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
                    let terminal = TurnTerminal::AwaitingReconcile {
                        unsettled_effect_ids: batch_outcome.unsettled_effect_ids,
                    };
                    self.flush_unread_steers(writer, &turn_id, options.steer_inbox.as_ref())
                        .await?;
                    self.persist_turn_ended(writer, machine, &terminal, &reason, None, turn_usage)
                        .await?;
                    return Ok(Self::build_result(
                        session_id, machine, terminal, turn_usage,
                    ));
                }

                if batch_outcome.interrupted {
                    let reason = "turn interrupted during tool execution".to_owned();
                    let t = machine.mark_interrupted(&reason)?;
                    self.persist_transition(writer, &turn_id, &t, observer)
                        .await?;
                    let terminal = TurnTerminal::Interrupted {
                        reason: reason.clone(),
                    };
                    self.flush_unread_steers(writer, &turn_id, options.steer_inbox.as_ref())
                        .await?;
                    self.persist_turn_ended(writer, machine, &terminal, &reason, None, turn_usage)
                        .await?;
                    return Ok(Self::build_result(
                        session_id, machine, terminal, turn_usage,
                    ));
                }

                machine.record_tools_settled(batch_outcome.total_calls);
                continue;
            }

            self.persist_step_ended(writer, machine, &turn_id, &step_id, step_index)
                .await?;

            if !cancel.is_cancelled()
                && let Some(inbox) = &options.steer_inbox
            {
                let steers = inbox.drain_or_close();
                if !steers.is_empty() {
                    let count = steers.len();
                    for msg in steers {
                        writer
                            .append(
                                self.clock.as_ref(),
                                VisibilityScope::ModelEligible,
                                SessionEventPayload::UserInput {
                                    message: msg,
                                    turn_id: Some(turn_id.clone()),
                                    source: Some(UserInputSource::Steer),
                                },
                            )
                            .await?;
                    }
                    machine.record_steer_injected(count);
                    continue;
                }
            }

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
                    let terminal = TurnTerminal::VerifiedComplete {
                        message: model_response.message,
                    };
                    self.flush_unread_steers(writer, &turn_id, options.steer_inbox.as_ref())
                        .await?;
                    self.persist_turn_ended(
                        writer,
                        machine,
                        &terminal,
                        "verified complete",
                        None,
                        turn_usage,
                    )
                    .await?;
                    return Ok(Self::build_result(
                        session_id, machine, terminal, turn_usage,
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
                    let reason = transitions.last().map_or_else(
                        || "paused for reconciliation".to_owned(),
                        |t| t.reason.clone(),
                    );
                    let terminal = TurnTerminal::AwaitingReconcile {
                        unsettled_effect_ids,
                    };
                    self.flush_unread_steers(writer, &turn_id, options.steer_inbox.as_ref())
                        .await?;
                    self.persist_turn_ended(writer, machine, &terminal, &reason, None, turn_usage)
                        .await?;
                    return Ok(Self::build_result(
                        session_id, machine, terminal, turn_usage,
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
                    if let Some(inbox) = &options.steer_inbox {
                        inbox.reopen();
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
                    let terminal = TurnTerminal::VerificationFailed { report };
                    self.flush_unread_steers(writer, &turn_id, options.steer_inbox.as_ref())
                        .await?;
                    self.persist_turn_ended(writer, machine, &terminal, &reason, None, turn_usage)
                        .await?;
                    return Ok(Self::build_result(
                        session_id, machine, terminal, turn_usage,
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

    /// Ends a running turn as `Failed` after a context-layer error (instruction loading,
    /// compaction, or request assembly), so the log and the client always see a `TurnEnded`.
    ///
    /// `step` is the active step, if one was started; it is closed before the terminal edge.
    #[allow(clippy::too_many_arguments)]
    async fn fail_turn_with_error(
        &self,
        session_id: &SessionId,
        writer: &mut SessionWriter<'_>,
        machine: &mut TurnMachine,
        step: Option<(&StepId, u32)>,
        err: EngineError,
        options: &TurnExecutionOptions,
        observer: &dyn TurnObserver,
    ) -> Result<TurnRunResult, EngineError> {
        let turn_id = machine.turn_id().clone();
        let reason = err.to_string();
        let protocol_error = ProtocolError::from(err);
        writer
            .append(
                self.clock.as_ref(),
                VisibilityScope::AuditOnly,
                SessionEventPayload::AuditNote {
                    category: "context_error".to_owned(),
                    detail: reason.clone(),
                },
            )
            .await?;
        if let Some((step_id, step_index)) = step {
            self.persist_step_ended(writer, machine, &turn_id, step_id, step_index)
                .await?;
        }
        let transition = machine.mark_failed(&reason)?;
        self.persist_transition(writer, &turn_id, &transition, observer)
            .await?;
        let terminal = TurnTerminal::Failed {
            reason: reason.clone(),
        };
        let usage = sum_turn_usage(writer.events(), &turn_id);
        self.flush_unread_steers(writer, &turn_id, options.steer_inbox.as_ref())
            .await?;
        self.persist_turn_ended(
            writer,
            machine,
            &terminal,
            &reason,
            Some(SessionErrorInfo {
                code: protocol_error.code(),
                kind: protocol_error.kind(),
            }),
            usage,
        )
        .await?;
        Ok(Self::build_result(session_id, machine, terminal, usage))
    }

    /// Closes the steer inbox and logs every message it accepted but never injected.
    ///
    /// Must run before each `TurnEnded` of a driven turn: `turn/steer` already told the
    /// client these messages were accepted, so they are kept as history instead of dropped.
    async fn flush_unread_steers(
        &self,
        writer: &mut SessionWriter<'_>,
        turn_id: &TurnId,
        steer_inbox: Option<&SteerInbox>,
    ) -> Result<(), EngineError> {
        let Some(inbox) = steer_inbox else {
            return Ok(());
        };
        for message in inbox.close_and_drain() {
            writer
                .append(
                    self.clock.as_ref(),
                    VisibilityScope::ModelEligible,
                    SessionEventPayload::UserInput {
                        message,
                        turn_id: Some(turn_id.clone()),
                        source: Some(UserInputSource::Steer),
                    },
                )
                .await?;
        }
        Ok(())
    }

    async fn persist_turn_ended(
        &self,
        writer: &mut SessionWriter<'_>,
        machine: &TurnMachine,
        terminal: &TurnTerminal,
        reason: &str,
        error_info: Option<SessionErrorInfo>,
        usage: TokenUsage,
    ) -> Result<(), EngineError> {
        writer
            .append(
                self.clock.as_ref(),
                VisibilityScope::AuditOnly,
                SessionEventPayload::TurnEnded {
                    turn_id: machine.turn_id().clone(),
                    final_state: machine.state(),
                    reason: reason.to_owned(),
                    terminal: Some(terminal.to_session_terminal(error_info)),
                    steps_executed: Some(machine.steps_executed()),
                    verification_attempts: Some(machine.verification_attempts()),
                    usage: Some(usage),
                },
            )
            .await
    }

    fn build_result(
        session_id: &SessionId,
        machine: &TurnMachine,
        terminal: TurnTerminal,
        usage: TokenUsage,
    ) -> TurnRunResult {
        TurnRunResult {
            session_id: session_id.clone(),
            turn_id: machine.turn_id().clone(),
            final_state: machine.state(),
            steps_executed: machine.steps_executed(),
            verification_attempts: machine.verification_attempts(),
            terminal,
            usage,
        }
    }
}

struct EffectMetadata {
    step_id: StepId,
    tool_name: String,
}

fn latest_started_turn(events: &[SessionEventEnvelope]) -> Option<TurnId> {
    events.iter().rev().find_map(|event| match &event.payload {
        SessionEventPayload::TurnStarted { turn_id } => Some(turn_id.clone()),
        _ => None,
    })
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

fn sum_turn_usage(events: &[SessionEventEnvelope], target_turn: &TurnId) -> TokenUsage {
    let mut total = TokenUsage::default();
    for event in events {
        if let SessionEventPayload::AssistantOutput {
            turn_id,
            usage: Some(u),
            ..
        } = &event.payload
            && turn_id == target_turn
        {
            total.accumulate(u);
        }
    }
    total
}

pub(crate) struct SessionWriter<'a> {
    store: &'a dyn SessionStore,
    session_id: &'a SessionId,
    observer: &'a dyn TurnObserver,
    events: Vec<SessionEventEnvelope>,
    next_seq: EventSeq,
}

impl<'a> SessionWriter<'a> {
    async fn load(
        store: &'a dyn SessionStore,
        session_id: &'a SessionId,
        observer: &'a dyn TurnObserver,
    ) -> Result<Self, EngineError> {
        let events = store.read_all(session_id).await?;
        let next_seq =
            EventSeq::new(u64::try_from(events.len()).map_err(|_| {
                hameo_session::SessionError::Storage("event count overflow".into())
            })?);
        Ok(Self {
            store,
            session_id,
            observer,
            events,
            next_seq,
        })
    }

    pub(crate) fn events(&self) -> &[SessionEventEnvelope] {
        &self.events
    }

    pub(crate) const fn next_seq(&self) -> EventSeq {
        self.next_seq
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
        self.observer.on_event_persisted(&envelope);
        self.events.push(envelope);
        self.next_seq = next;
        Ok(())
    }
}
