use std::collections::BTreeSet;

use hameo_llm::Message;
use hameo_protocol::EffectId;
use hameo_protocol::StepId;
use hameo_protocol::ToolCallId;
use hameo_protocol::TurnId;
pub use hameo_protocol::TurnState;
pub use hameo_protocol::TurnTransitionError;
use hameo_protocol::VerificationVerdict;
use hameo_session::SessionErrorInfo;
use hameo_session::SessionEventEnvelope;
use hameo_session::SessionEventPayload;
use hameo_session::SessionProjection;
use hameo_session::SessionTurnTerminal;
use hameo_session::SessionVerificationFinding;
use hameo_tools::EffectRecord;
use hameo_verify::VerificationReport;
use serde::Deserialize;
use serde::Serialize;

use crate::runtime::RuntimeConfigSpec;

/// Explicit reason why the agent loop advanced to another step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnContinueReason {
    ToolCallsSettled { tool_count: usize },
    VerificationRepair { attempt: u32 },
    ResumedFromReconcile,
    SteerInjected { message_count: usize },
}

/// Strongly-typed terminal or paused exit reason returned by an agent turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnTerminal {
    VerifiedComplete { message: Message },
    AwaitingReconcile { unsettled_effect_ids: Vec<EffectId> },
    VerificationFailed { report: VerificationReport },
    Interrupted { reason: String },
    Failed { reason: String },
    MaxStepsReached { steps_executed: u32 },
}

impl TurnTerminal {
    /// Projects this engine terminal outcome into the persistent [`SessionTurnTerminal`] schema.
    #[must_use]
    pub fn to_session_terminal(&self, error_info: Option<SessionErrorInfo>) -> SessionTurnTerminal {
        match self {
            Self::VerifiedComplete { message } => SessionTurnTerminal::VerifiedComplete {
                message: Some(message.clone()),
            },
            Self::AwaitingReconcile {
                unsettled_effect_ids,
            } => SessionTurnTerminal::AwaitingReconcile {
                unsettled_effect_ids: unsettled_effect_ids.clone(),
            },
            Self::VerificationFailed { report } => {
                let failed_msgs: Vec<&str> = report
                    .findings
                    .iter()
                    .filter(|f| f.verdict != VerificationVerdict::Passed)
                    .map(|f| f.message.as_str())
                    .collect();
                let summary = if failed_msgs.is_empty() {
                    format!("verification verdict: {:?}", report.overall)
                } else {
                    failed_msgs.join("; ")
                };
                let findings = report
                    .findings
                    .iter()
                    .map(|f| SessionVerificationFinding {
                        verifier_id: f.verifier_id.clone(),
                        verdict: f.verdict,
                        message: f.message.clone(),
                        evidence: f.evidence.clone(),
                    })
                    .collect();
                SessionTurnTerminal::VerificationFailed { summary, findings }
            }
            Self::Interrupted { reason } => SessionTurnTerminal::Interrupted {
                reason: reason.clone(),
            },
            Self::Failed { reason } => SessionTurnTerminal::Failed {
                reason: reason.clone(),
                error: error_info,
            },
            Self::MaxStepsReached { steps_executed } => SessionTurnTerminal::MaxStepsReached {
                steps_executed: *steps_executed,
            },
        }
    }
}

/// Single validated transition emitted by [`TurnMachine`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnStateTransition {
    pub from: TurnState,
    pub to: TurnState,
    pub reason: String,
}

/// Error returned when a turn reaches its configured `max_steps_per_turn` limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StepBudgetExhausted {
    pub executed: u32,
    pub max: u32,
}

/// Decision returned by [`TurnMachine::accept_model_response`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelResponseAcceptance {
    Accepted,
    IgnoredLate { reason: String },
}

/// Decision returned by [`TurnMachine::register_tool_call`] and
/// [`TurnMachine::accept_tool_completion`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolCompletionAcceptance {
    Accepted,
    IgnoredLate { reason: String },
    IgnoredDuplicate { call_id: ToolCallId },
}

/// Outcome produced by [`TurnMachine::apply_verification`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerificationTransitionOutcome {
    Completed {
        transitions: Vec<TurnStateTransition>,
    },
    PauseForReconcile {
        transitions: Vec<TurnStateTransition>,
        unsettled_effect_ids: Vec<EffectId>,
    },
    RepairAndContinue {
        transitions: Vec<TurnStateTransition>,
        feedback: String,
    },
    Exhausted {
        transitions: Vec<TurnStateTransition>,
    },
}

/// Turn state reconstructed by folding committed session events through [`TurnProjection`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectedTurnState {
    pub turn_id: TurnId,
    pub state: TurnState,
    pub steps_executed: u32,
    pub verification_attempts: u32,
    pub active_step_id: Option<StepId>,
    pub pending_call_ids: BTreeSet<ToolCallId>,
    pub settled_call_ids: BTreeSet<ToolCallId>,
    pub duplicate_tool_completions: usize,
    pub terminal_reason: Option<String>,
}

/// Deterministic, synchronous turn state machine enforcing Verification-First
/// and Effect-First invariants as well as late-response and duplicate-completion guards.
#[derive(Clone, Debug)]
pub struct TurnMachine {
    turn_id: TurnId,
    state: TurnState,
    steps_executed: u32,
    verification_attempts: u32,
    config: RuntimeConfigSpec,
    last_continue_reason: Option<TurnContinueReason>,
    active_step_id: Option<StepId>,
    pending_call_ids: BTreeSet<ToolCallId>,
    settled_call_ids: BTreeSet<ToolCallId>,
}

impl TurnMachine {
    /// Creates a new turn machine in [`TurnState::Idle`].
    #[must_use]
    pub const fn new(turn_id: TurnId, config: RuntimeConfigSpec) -> Self {
        Self {
            turn_id,
            state: TurnState::Idle,
            steps_executed: 0,
            verification_attempts: 0,
            config,
            last_continue_reason: None,
            active_step_id: None,
            pending_call_ids: BTreeSet::new(),
            settled_call_ids: BTreeSet::new(),
        }
    }

    /// Reconstructs a turn machine from a committed [`ProjectedTurnState`].
    #[must_use]
    pub fn from_projection(projected: ProjectedTurnState, config: RuntimeConfigSpec) -> Self {
        Self {
            turn_id: projected.turn_id,
            state: projected.state,
            steps_executed: projected.steps_executed,
            verification_attempts: projected.verification_attempts,
            config,
            last_continue_reason: None,
            active_step_id: projected.active_step_id,
            pending_call_ids: projected.pending_call_ids,
            settled_call_ids: projected.settled_call_ids,
        }
    }

    /// Returns the turn identifier.
    #[must_use]
    pub const fn turn_id(&self) -> &TurnId {
        &self.turn_id
    }

    /// Returns the current [`TurnState`].
    #[must_use]
    pub const fn state(&self) -> TurnState {
        self.state
    }

    /// Returns the number of steps started in this turn.
    #[must_use]
    pub const fn steps_executed(&self) -> u32 {
        self.steps_executed
    }

    /// Returns the number of failed verification attempts recorded so far.
    #[must_use]
    pub const fn verification_attempts(&self) -> u32 {
        self.verification_attempts
    }

    /// Returns the most recent continuation reason, if any.
    #[must_use]
    pub const fn last_continue_reason(&self) -> Option<&TurnContinueReason> {
        self.last_continue_reason.as_ref()
    }

    /// Returns the currently active step identifier while a step is in flight.
    #[must_use]
    pub const fn active_step_id(&self) -> Option<&StepId> {
        self.active_step_id.as_ref()
    }

    /// Returns tool call identifiers awaiting settlement in this turn.
    #[must_use]
    pub const fn pending_call_ids(&self) -> &BTreeSet<ToolCallId> {
        &self.pending_call_ids
    }

    /// Returns tool call identifiers already settled in this turn.
    #[must_use]
    pub const fn settled_call_ids(&self) -> &BTreeSet<ToolCallId> {
        &self.settled_call_ids
    }

    fn apply_transition(
        &mut self,
        next: TurnState,
        reason: impl Into<String>,
    ) -> Result<TurnStateTransition, TurnTransitionError> {
        let from = self.state;
        let to = from.transition_to(next)?;
        self.state = to;
        Ok(TurnStateTransition {
            from,
            to,
            reason: reason.into(),
        })
    }

    /// Starts the turn by transitioning `Idle -> Running`.
    ///
    /// # Errors
    /// Returns [`TurnTransitionError`] if the machine is not in [`TurnState::Idle`].
    pub fn start(&mut self) -> Result<TurnStateTransition, TurnTransitionError> {
        self.apply_transition(TurnState::Running, "turn started")
    }

    /// Consumes one step from the turn budget, binds `step_id` as the active step,
    /// and returns its 1-based step index.
    ///
    /// # Errors
    /// Returns [`StepBudgetExhausted`] when `steps_executed >= config.max_steps_per_turn`.
    pub fn begin_step_with_id(&mut self, step_id: StepId) -> Result<u32, StepBudgetExhausted> {
        if self.steps_executed >= self.config.max_steps_per_turn {
            return Err(StepBudgetExhausted {
                executed: self.steps_executed,
                max: self.config.max_steps_per_turn,
            });
        }
        self.steps_executed += 1;
        self.active_step_id = Some(step_id);
        Ok(self.steps_executed)
    }

    /// Consumes one step from the turn budget with a freshly generated [`StepId`].
    ///
    /// # Errors
    /// Returns [`StepBudgetExhausted`] when `steps_executed >= config.max_steps_per_turn`.
    pub fn begin_step(&mut self) -> Result<u32, StepBudgetExhausted> {
        self.begin_step_with_id(StepId::generate())
    }

    /// Clears `active_step_id` when the step matches `step_id`, leaving any unresolved
    /// `UnknownOutcome` calls in `pending_call_ids` for later reconciliation.
    pub fn finish_step(&mut self, step_id: &StepId) {
        if self.active_step_id.as_ref() == Some(step_id) {
            self.active_step_id = None;
        }
    }

    /// Checks whether a model response arriving for `step_id` belongs to the
    /// active step of a running turn.
    #[must_use]
    pub fn accept_model_response(&self, step_id: &StepId) -> ModelResponseAcceptance {
        if self.state != TurnState::Running {
            return ModelResponseAcceptance::IgnoredLate {
                reason: format!(
                    "model response for step `{step_id}` arrived while turn is in {:?}",
                    self.state
                ),
            };
        }
        if self.active_step_id.as_ref() != Some(step_id) {
            return ModelResponseAcceptance::IgnoredLate {
                reason: format!(
                    "model response for stale step `{step_id}` (active step: {:?})",
                    self.active_step_id
                ),
            };
        }
        ModelResponseAcceptance::Accepted
    }

    /// Registers a tool call for `step_id`, rejecting duplicate `call_id`s and
    /// calls targeting stale steps or non-running turns.
    pub fn register_tool_call(
        &mut self,
        step_id: &StepId,
        call_id: ToolCallId,
    ) -> ToolCompletionAcceptance {
        if self.settled_call_ids.contains(&call_id) || self.pending_call_ids.contains(&call_id) {
            return ToolCompletionAcceptance::IgnoredDuplicate { call_id };
        }
        if self.state != TurnState::Running {
            return ToolCompletionAcceptance::IgnoredLate {
                reason: format!(
                    "tool call `{call_id}` for step `{step_id}` arrived while turn is in {:?}",
                    self.state
                ),
            };
        }
        if self.active_step_id.as_ref() != Some(step_id) {
            return ToolCompletionAcceptance::IgnoredLate {
                reason: format!(
                    "tool call `{call_id}` for stale step `{step_id}` (active step: {:?})",
                    self.active_step_id
                ),
            };
        }
        self.pending_call_ids.insert(call_id);
        ToolCompletionAcceptance::Accepted
    }

    /// Validates and records settlement of `call_id`, rejecting duplicate
    /// completions and late completions outside the active step or reconciliation window.
    pub fn accept_tool_completion(
        &mut self,
        step_id: &StepId,
        call_id: &ToolCallId,
    ) -> ToolCompletionAcceptance {
        if self.settled_call_ids.contains(call_id) {
            return ToolCompletionAcceptance::IgnoredDuplicate {
                call_id: call_id.clone(),
            };
        }

        match self.state {
            TurnState::AwaitingReconcile => {
                if self.pending_call_ids.remove(call_id) {
                    self.settled_call_ids.insert(call_id.clone());
                    ToolCompletionAcceptance::Accepted
                } else {
                    ToolCompletionAcceptance::IgnoredLate {
                        reason: format!(
                            "tool completion for `{call_id}` is not pending reconciliation"
                        ),
                    }
                }
            }
            TurnState::Running => {
                if self.active_step_id.as_ref() != Some(step_id) {
                    return ToolCompletionAcceptance::IgnoredLate {
                        reason: format!(
                            "tool completion for `{call_id}` arrived for stale step `{step_id}` (active step: {:?})",
                            self.active_step_id
                        ),
                    };
                }
                if self.pending_call_ids.remove(call_id) {
                    self.settled_call_ids.insert(call_id.clone());
                    ToolCompletionAcceptance::Accepted
                } else {
                    ToolCompletionAcceptance::IgnoredLate {
                        reason: format!(
                            "tool completion for `{call_id}` has no matching pending tool call"
                        ),
                    }
                }
            }
            other => ToolCompletionAcceptance::IgnoredLate {
                reason: format!(
                    "tool completion for `{call_id}` arrived while turn is in {other:?}"
                ),
            },
        }
    }

    /// Records that all tool calls in the current step settled cleanly and the loop continues.
    pub fn record_tools_settled(&mut self, tool_count: usize) {
        self.last_continue_reason = Some(TurnContinueReason::ToolCallsSettled { tool_count });
    }

    /// Records that mid-turn steer message(s) were injected at a step boundary.
    pub fn record_steer_injected(&mut self, message_count: usize) {
        self.last_continue_reason = Some(TurnContinueReason::SteerInjected { message_count });
    }

    /// Transitions `Running -> Verifying` when the model emits no further tool calls.
    ///
    /// # Errors
    /// Returns [`TurnTransitionError`] if the machine is not in [`TurnState::Running`].
    pub fn enter_verifying(&mut self) -> Result<TurnStateTransition, TurnTransitionError> {
        self.apply_transition(TurnState::Verifying, "model finished without tool calls")
    }

    /// Applies a [`VerificationReport`] while strictly enforcing unsettled-effect invariants.
    ///
    /// P0 Invariant: if `unsettled_effect_ids` is non-empty, completion is blocked
    /// even if a custom report passed, pausing the turn in [`TurnState::AwaitingReconcile`].
    ///
    /// # Errors
    /// Returns [`TurnTransitionError`] if the machine is not in [`TurnState::Verifying`].
    pub fn apply_verification(
        &mut self,
        report: &VerificationReport,
        unsettled_effect_ids: Vec<EffectId>,
    ) -> Result<VerificationTransitionOutcome, TurnTransitionError> {
        if self.state != TurnState::Verifying {
            return Err(TurnTransitionError {
                from: self.state,
                to: TurnState::VerifiedComplete,
            });
        }

        if !unsettled_effect_ids.is_empty() || report.overall == VerificationVerdict::Blocked {
            let reason = format!(
                "verification blocked by {} unsettled effect(s)",
                unsettled_effect_ids.len()
            );
            let t = self.apply_transition(TurnState::AwaitingReconcile, reason)?;
            return Ok(VerificationTransitionOutcome::PauseForReconcile {
                transitions: vec![t],
                unsettled_effect_ids,
            });
        }

        match report.overall {
            VerificationVerdict::Passed => {
                let t =
                    self.apply_transition(TurnState::VerifiedComplete, "verification gate passed")?;
                Ok(VerificationTransitionOutcome::Completed {
                    transitions: vec![t],
                })
            }
            VerificationVerdict::Failed => {
                self.verification_attempts += 1;
                let failed_reason = format!(
                    "verification failed (attempt {}/{})",
                    self.verification_attempts, self.config.max_verification_attempts
                );
                let t_fail = self.apply_transition(TurnState::VerificationFailed, failed_reason)?;

                if self.verification_attempts < self.config.max_verification_attempts {
                    let t_repair = self.apply_transition(
                        TurnState::Running,
                        format!(
                            "retrying after verification failure attempt {}",
                            self.verification_attempts
                        ),
                    )?;
                    self.last_continue_reason = Some(TurnContinueReason::VerificationRepair {
                        attempt: self.verification_attempts,
                    });
                    let feedback = format_verification_feedback(report);
                    Ok(VerificationTransitionOutcome::RepairAndContinue {
                        transitions: vec![t_fail, t_repair],
                        feedback,
                    })
                } else {
                    Ok(VerificationTransitionOutcome::Exhausted {
                        transitions: vec![t_fail],
                    })
                }
            }
            VerificationVerdict::Inconclusive => {
                let t_fail = self.apply_transition(
                    TurnState::VerificationFailed,
                    "verification verdict inconclusive",
                )?;
                Ok(VerificationTransitionOutcome::Exhausted {
                    transitions: vec![t_fail],
                })
            }
            VerificationVerdict::Blocked => unreachable!("handled above"),
        }
    }

    /// Transitions into [`TurnState::AwaitingReconcile`] when an effect enters `UnknownOutcome`.
    ///
    /// # Errors
    /// Returns [`TurnTransitionError`] if transitioning to `AwaitingReconcile` is illegal.
    pub fn pause_for_reconcile(
        &mut self,
        reason: impl Into<String>,
    ) -> Result<TurnStateTransition, TurnTransitionError> {
        self.apply_transition(TurnState::AwaitingReconcile, reason)
    }

    /// Attempts to resume from [`TurnState::AwaitingReconcile`] to [`TurnState::Running`].
    ///
    /// Returns `Ok(Err(unsettled_count))` without changing state if any effect in `effects`
    /// remains unsettled.
    ///
    /// # Errors
    /// Returns [`TurnTransitionError`] if the machine is not in [`TurnState::AwaitingReconcile`].
    pub fn resume_after_reconcile(
        &mut self,
        effects: &[EffectRecord],
    ) -> Result<Result<TurnStateTransition, usize>, TurnTransitionError> {
        if self.state != TurnState::AwaitingReconcile {
            return Err(TurnTransitionError {
                from: self.state,
                to: TurnState::Running,
            });
        }
        let unsettled = effects.iter().filter(|e| !e.state().is_settled()).count();
        if unsettled > 0 {
            return Ok(Err(unsettled));
        }
        let t = self.apply_transition(TurnState::Running, "resumed after effect reconciliation")?;
        self.last_continue_reason = Some(TurnContinueReason::ResumedFromReconcile);
        Ok(Ok(t))
    }

    /// Transitions into [`TurnState::Interrupted`].
    ///
    /// # Errors
    /// Returns [`TurnTransitionError`] if transitioning to `Interrupted` is illegal.
    pub fn mark_interrupted(
        &mut self,
        reason: impl Into<String>,
    ) -> Result<TurnStateTransition, TurnTransitionError> {
        self.apply_transition(TurnState::Interrupted, reason)
    }

    /// Transitions into [`TurnState::Failed`].
    ///
    /// # Errors
    /// Returns [`TurnTransitionError`] if transitioning to `Failed` is illegal.
    pub fn mark_failed(
        &mut self,
        reason: impl Into<String>,
    ) -> Result<TurnStateTransition, TurnTransitionError> {
        self.apply_transition(TurnState::Failed, reason)
    }
}

fn format_verification_feedback(report: &VerificationReport) -> String {
    let details: Vec<String> = report
        .findings
        .iter()
        .filter(|f| f.verdict != VerificationVerdict::Passed)
        .map(|f| match &f.evidence {
            Some(ev) => format!("[{}: {:?}] {} ({ev})", f.verifier_id, f.verdict, f.message),
            None => format!("[{}: {:?}] {}", f.verifier_id, f.verdict, f.message),
        })
        .collect();
    if details.is_empty() {
        "Verification failed. Review your work and resolve remaining issues.".to_owned()
    } else {
        format!(
            "Verification failed; resolve the following findings before finishing:\n- {}",
            details.join("\n- ")
        )
    }
}

/// Event-sourced projection reconstructing [`ProjectedTurnState`] for one turn.
#[derive(Debug)]
pub struct TurnProjection {
    target_turn: TurnId,
    projected: Option<ProjectedTurnState>,
    error: Option<TurnTransitionError>,
}

impl TurnProjection {
    /// Creates a projection targeting `turn_id`.
    #[must_use]
    pub const fn for_turn(turn_id: TurnId) -> Self {
        Self {
            target_turn: turn_id,
            projected: None,
            error: None,
        }
    }
}

impl SessionProjection for TurnProjection {
    type Output = Result<Option<ProjectedTurnState>, TurnTransitionError>;

    fn apply(&mut self, event: &SessionEventEnvelope) {
        if self.error.is_some() {
            return;
        }

        match &event.payload {
            SessionEventPayload::TurnStarted { turn_id } if turn_id == &self.target_turn => {
                self.projected = Some(ProjectedTurnState {
                    turn_id: turn_id.clone(),
                    state: TurnState::Idle,
                    steps_executed: 0,
                    verification_attempts: 0,
                    active_step_id: None,
                    pending_call_ids: BTreeSet::new(),
                    settled_call_ids: BTreeSet::new(),
                    duplicate_tool_completions: 0,
                    terminal_reason: None,
                });
            }
            SessionEventPayload::TurnStateChanged {
                turn_id, from, to, ..
            } if turn_id == &self.target_turn => {
                let Some(state) = self.projected.as_mut() else {
                    self.error = Some(TurnTransitionError {
                        from: *from,
                        to: *to,
                    });
                    return;
                };
                if state.state != *from {
                    self.error = Some(TurnTransitionError {
                        from: state.state,
                        to: *to,
                    });
                    return;
                }
                match state.state.transition_to(*to) {
                    Ok(next) => state.state = next,
                    Err(err) => self.error = Some(err),
                }
            }
            SessionEventPayload::StepStarted {
                turn_id,
                step_id,
                step_index,
            } if turn_id == &self.target_turn => {
                if let Some(state) = self.projected.as_mut() {
                    state.steps_executed = state.steps_executed.max(*step_index);
                    state.active_step_id = Some(step_id.clone());
                }
            }
            SessionEventPayload::StepEnded {
                turn_id, step_id, ..
            } if turn_id == &self.target_turn => {
                if let Some(state) = self.projected.as_mut()
                    && state.active_step_id.as_ref() == Some(step_id)
                {
                    state.active_step_id = None;
                }
            }
            SessionEventPayload::ToolCalled {
                turn_id, call_id, ..
            } if turn_id == &self.target_turn => {
                if let Some(state) = self.projected.as_mut()
                    && !state.settled_call_ids.contains(call_id)
                {
                    state.pending_call_ids.insert(call_id.clone());
                }
            }
            SessionEventPayload::ToolSettled {
                turn_id, call_id, ..
            } if turn_id == &self.target_turn => {
                if let Some(state) = self.projected.as_mut() {
                    if state.settled_call_ids.contains(call_id) {
                        state.duplicate_tool_completions += 1;
                    } else {
                        state.pending_call_ids.remove(call_id);
                        state.settled_call_ids.insert(call_id.clone());
                    }
                }
            }
            SessionEventPayload::VerificationRecorded {
                turn_id, verdict, ..
            } if turn_id == &self.target_turn => {
                if *verdict == VerificationVerdict::Failed
                    && let Some(state) = self.projected.as_mut()
                {
                    state.verification_attempts += 1;
                }
            }
            SessionEventPayload::TurnEnded {
                turn_id,
                final_state,
                reason,
                ..
            } if turn_id == &self.target_turn => {
                if let Some(state) = self.projected.as_mut() {
                    if state.state != *final_state {
                        self.error = Some(TurnTransitionError {
                            from: state.state,
                            to: *final_state,
                        });
                        return;
                    }
                    state.terminal_reason = Some(reason.clone());
                }
            }
            _ => {}
        }
    }

    fn finish(self) -> Self::Output {
        match self.error {
            Some(err) => Err(err),
            None => Ok(self.projected),
        }
    }
}

#[cfg(test)]
mod tests {
    use hameo_protocol::EffectClass;
    use hameo_protocol::EffectDeclaration;
    use hameo_protocol::EffectId;
    use hameo_protocol::EffectState;
    use hameo_protocol::EventSeq;
    use hameo_protocol::StepId;
    use hameo_protocol::ToolCallId;
    use hameo_protocol::TurnId;
    use hameo_protocol::VerificationVerdict;
    use hameo_session::SchemaVersion;
    use hameo_session::SessionEventEnvelope;
    use hameo_session::SessionEventPayload;
    use hameo_session::VisibilityScope;
    use hameo_session::project_events;
    use hameo_tools::EffectRecord;
    use hameo_verify::VerificationFinding;
    use hameo_verify::VerificationReport;

    use super::ModelResponseAcceptance;
    use super::StepBudgetExhausted;
    use super::ToolCompletionAcceptance;
    use super::TurnContinueReason;
    use super::TurnMachine;
    use super::TurnProjection;
    use super::TurnState;
    use super::TurnTransitionError;
    use super::VerificationTransitionOutcome;
    use crate::runtime::RuntimeConfigRequest;

    fn test_config(steps: u32, verify_attempts: u32) -> crate::runtime::RuntimeConfigSpec {
        RuntimeConfigRequest {
            max_steps_per_turn: Some(steps),
            max_verification_attempts: Some(verify_attempts),
            ..RuntimeConfigRequest::default()
        }
        .resolve()
        .expect("resolve config")
    }

    fn envelope(seq: u64, payload: SessionEventPayload) -> SessionEventEnvelope {
        SessionEventEnvelope {
            seq: EventSeq::new(seq),
            timestamp_ms: seq + 1,
            schema_version: SchemaVersion::CURRENT,
            visibility: VisibilityScope::AuditOnly,
            ignorable: false,
            payload,
        }
    }

    #[test]
    fn running_cannot_skip_verification_gate() {
        assert_eq!(
            TurnState::Running.transition_to(TurnState::VerifiedComplete),
            Err(TurnTransitionError {
                from: TurnState::Running,
                to: TurnState::VerifiedComplete,
            })
        );
    }

    #[test]
    fn enforces_step_budget_and_verification_self_repair_exhaustion() {
        let mut machine = TurnMachine::new(TurnId::generate(), test_config(2, 2));
        machine.start().expect("start");
        assert_eq!(machine.begin_step(), Ok(1));
        assert_eq!(machine.begin_step(), Ok(2));
        assert_eq!(
            machine.begin_step(),
            Err(StepBudgetExhausted {
                executed: 2,
                max: 2
            })
        );

        let fail_report = VerificationReport {
            overall: VerificationVerdict::Failed,
            findings: vec![VerificationFinding {
                verifier_id: "test_v1".to_owned(),
                verdict: VerificationVerdict::Failed,
                message: "missing test".to_owned(),
                evidence: None,
            }],
        };

        machine.enter_verifying().expect("enter verifying 1");
        let outcome1 = machine
            .apply_verification(&fail_report, vec![])
            .expect("apply verification 1");
        assert!(matches!(
            outcome1,
            VerificationTransitionOutcome::RepairAndContinue { .. }
        ));
        assert_eq!(machine.state(), TurnState::Running);
        assert_eq!(
            machine.last_continue_reason(),
            Some(&TurnContinueReason::VerificationRepair { attempt: 1 })
        );

        machine.enter_verifying().expect("enter verifying 2");
        let outcome2 = machine
            .apply_verification(&fail_report, vec![])
            .expect("apply verification 2");
        assert!(matches!(
            outcome2,
            VerificationTransitionOutcome::Exhausted { .. }
        ));
        assert_eq!(machine.state(), TurnState::VerificationFailed);
    }

    #[test]
    fn unsettled_effects_block_completion_and_resume() {
        let mut machine = TurnMachine::new(TurnId::generate(), test_config(4, 2));
        machine.start().expect("start");
        machine.enter_verifying().expect("verifying");

        let effect_id = EffectId::generate();
        let passed_report = VerificationReport {
            overall: VerificationVerdict::Passed,
            findings: vec![],
        };
        let outcome = machine
            .apply_verification(&passed_report, vec![effect_id.clone()])
            .expect("blocked by unsettled effect");
        assert!(matches!(
            outcome,
            VerificationTransitionOutcome::PauseForReconcile { .. }
        ));
        assert_eq!(machine.state(), TurnState::AwaitingReconcile);

        let mut effect = EffectRecord::prepare(
            effect_id,
            ToolCallId::generate(),
            EffectDeclaration {
                effect_class: EffectClass::NonIdempotentExternal,
                resource_scope: "pay".to_owned(),
                requires_idempotency_key: false,
            },
            None,
        )
        .expect("prepare");
        effect
            .transition_to(EffectState::Dispatched, None)
            .expect("dispatch");
        effect
            .transition_to(EffectState::UnknownOutcome, None)
            .expect("unknown");

        assert_eq!(
            machine.resume_after_reconcile(&[effect.clone()]),
            Ok(Err(1))
        );
        assert_eq!(machine.state(), TurnState::AwaitingReconcile);

        effect
            .transition_to(EffectState::Succeeded, Some("confirmed".to_owned()))
            .expect("settle");
        assert!(matches!(
            machine.resume_after_reconcile(&[effect]),
            Ok(Ok(_))
        ));
        assert_eq!(machine.state(), TurnState::Running);
    }

    #[test]
    fn inconclusive_verdict_terminates_without_retrying() {
        let mut machine = TurnMachine::new(TurnId::generate(), test_config(4, 3));
        machine.start().expect("start");
        machine.enter_verifying().expect("verifying");
        let report = VerificationReport {
            overall: VerificationVerdict::Inconclusive,
            findings: vec![],
        };
        let outcome = machine
            .apply_verification(&report, vec![])
            .expect("apply inconclusive");
        assert!(matches!(
            outcome,
            VerificationTransitionOutcome::Exhausted { .. }
        ));
        assert_eq!(machine.state(), TurnState::VerificationFailed);
    }

    #[test]
    fn rejects_late_model_and_duplicate_or_stale_tool_completions() {
        let mut machine = TurnMachine::new(TurnId::generate(), test_config(4, 2));
        let stale_step = StepId::generate();
        assert!(matches!(
            machine.accept_model_response(&stale_step),
            ModelResponseAcceptance::IgnoredLate { .. }
        ));

        machine.start().expect("start");
        let step1 = StepId::generate();
        machine
            .begin_step_with_id(step1.clone())
            .expect("begin step1");

        assert_eq!(
            machine.accept_model_response(&step1),
            ModelResponseAcceptance::Accepted
        );
        assert!(matches!(
            machine.accept_model_response(&stale_step),
            ModelResponseAcceptance::IgnoredLate { .. }
        ));

        let call1 = ToolCallId::new("call-1").expect("call1");
        assert!(matches!(
            machine.register_tool_call(&stale_step, call1.clone()),
            ToolCompletionAcceptance::IgnoredLate { .. }
        ));
        assert_eq!(
            machine.register_tool_call(&step1, call1.clone()),
            ToolCompletionAcceptance::Accepted
        );
        assert_eq!(
            machine.register_tool_call(&step1, call1.clone()),
            ToolCompletionAcceptance::IgnoredDuplicate {
                call_id: call1.clone()
            }
        );

        assert!(matches!(
            machine.accept_tool_completion(&stale_step, &call1),
            ToolCompletionAcceptance::IgnoredLate { .. }
        ));
        assert_eq!(
            machine.accept_tool_completion(&step1, &call1),
            ToolCompletionAcceptance::Accepted
        );
        assert_eq!(
            machine.accept_tool_completion(&step1, &call1),
            ToolCompletionAcceptance::IgnoredDuplicate {
                call_id: call1.clone()
            }
        );

        // AwaitingReconcile allows settling pending calls once, then marks duplicates.
        let call2 = ToolCallId::new("call-2").expect("call2");
        assert_eq!(
            machine.register_tool_call(&step1, call2.clone()),
            ToolCompletionAcceptance::Accepted
        );
        machine.finish_step(&step1);
        machine.pause_for_reconcile("timeout").expect("pause");
        assert_eq!(
            machine.accept_tool_completion(&step1, &call2),
            ToolCompletionAcceptance::Accepted
        );
        assert_eq!(
            machine.accept_tool_completion(&step1, &call2),
            ToolCompletionAcceptance::IgnoredDuplicate {
                call_id: call2.clone()
            }
        );

        // Post-terminal states reject both model responses and tool completions.
        let step2 = StepId::generate();
        machine.mark_interrupted("cancelled").expect("interrupt");
        assert!(matches!(
            machine.accept_model_response(&step2),
            ModelResponseAcceptance::IgnoredLate { .. }
        ));
        assert!(matches!(
            machine.accept_tool_completion(&step1, &ToolCallId::new("call-3").expect("c3")),
            ToolCompletionAcceptance::IgnoredLate { .. }
        ));
    }

    #[test]
    fn turn_projection_tracks_calls_duplicates_and_rejects_illegal_history() {
        let turn_id = TurnId::generate();
        let step_id = StepId::generate();
        let call_id = ToolCallId::new("call-proj").expect("call id");
        let events = vec![
            envelope(
                0,
                SessionEventPayload::TurnStarted {
                    turn_id: turn_id.clone(),
                },
            ),
            envelope(
                1,
                SessionEventPayload::TurnStateChanged {
                    turn_id: turn_id.clone(),
                    from: TurnState::Idle,
                    to: TurnState::Running,
                    reason: "start".to_owned(),
                },
            ),
            envelope(
                2,
                SessionEventPayload::StepStarted {
                    turn_id: turn_id.clone(),
                    step_id: step_id.clone(),
                    step_index: 1,
                },
            ),
            envelope(
                3,
                SessionEventPayload::ToolCalled {
                    turn_id: turn_id.clone(),
                    step_id: step_id.clone(),
                    call_id: call_id.clone(),
                    name: "read".to_owned(),
                    arguments_json: "{}".to_owned(),
                },
            ),
            envelope(
                4,
                SessionEventPayload::ToolSettled {
                    turn_id: turn_id.clone(),
                    step_id: step_id.clone(),
                    call_id: call_id.clone(),
                    content: "ok".to_owned(),
                    parts: Vec::new(),
                    is_error: false,
                },
            ),
            envelope(
                5,
                SessionEventPayload::ToolSettled {
                    turn_id: turn_id.clone(),
                    step_id: step_id.clone(),
                    call_id: call_id.clone(),
                    content: "dup".to_owned(),
                    parts: Vec::new(),
                    is_error: false,
                },
            ),
            envelope(
                6,
                SessionEventPayload::StepEnded {
                    turn_id: turn_id.clone(),
                    step_id,
                    step_index: 1,
                },
            ),
            envelope(
                7,
                SessionEventPayload::TurnStateChanged {
                    turn_id: turn_id.clone(),
                    from: TurnState::Running,
                    to: TurnState::AwaitingReconcile,
                    reason: "timeout".to_owned(),
                },
            ),
        ];

        let projected = project_events(&events, TurnProjection::for_turn(turn_id.clone()))
            .expect("project valid turn")
            .expect("turn present");
        assert_eq!(projected.state, TurnState::AwaitingReconcile);
        assert_eq!(projected.steps_executed, 1);
        assert_eq!(projected.active_step_id, None);
        assert!(projected.pending_call_ids.is_empty());
        assert!(projected.settled_call_ids.contains(&call_id));
        assert_eq!(projected.duplicate_tool_completions, 1);

        let illegal = vec![
            events[0].clone(),
            events[1].clone(),
            envelope(
                2,
                SessionEventPayload::TurnStateChanged {
                    turn_id: turn_id.clone(),
                    from: TurnState::Running,
                    to: TurnState::VerifiedComplete,
                    reason: "illegal skip".to_owned(),
                },
            ),
        ];
        assert_eq!(
            project_events(&illegal, TurnProjection::for_turn(turn_id)),
            Err(TurnTransitionError {
                from: TurnState::Running,
                to: TurnState::VerifiedComplete,
            })
        );
    }
}
