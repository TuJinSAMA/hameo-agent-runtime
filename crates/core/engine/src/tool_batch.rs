use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;

use hameo_llm::FinishReason;
use hameo_llm::Message;
use hameo_llm::ToolResultPart;
use hameo_llm::split_tool_result_parts;
use hameo_protocol::ApprovalMode;
use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_protocol::Clock;
use hameo_protocol::EffectClass;
use hameo_protocol::EffectId;
use hameo_protocol::EffectState;
use hameo_protocol::IdempotencyKey;
use hameo_protocol::SessionId;
use hameo_protocol::StepId;
use hameo_protocol::ToolCallId;
use hameo_protocol::TurnId;
use hameo_session::SessionEventPayload;
use hameo_session::VisibilityScope;
use hameo_session::project_events;
use hameo_tools::ActivatedToolsProjection;
use hameo_tools::ConcurrencyMode;
use hameo_tools::EffectRecord;
use hameo_tools::PipelineDisposition;
use hameo_tools::StepToolPlan;
use hameo_tools::TOOL_SEARCH_NAME;
use hameo_tools::ToolCallContext;
use hameo_tools::ToolCatalog;
use hameo_tools::ToolError;
use hameo_tools::ToolExecutionOutput;
use hameo_tools::ToolExecutionRequest;
use hameo_tools::ToolHandler;
use hameo_tools::ToolPipeline;
use hameo_tools::ToolSpec;
use hameo_tools::effective_concurrency_mode;
use hameo_tools::extract_tool_search_activation;

use crate::loop_driver::SessionWriter;
use crate::runtime::EngineError;
use crate::turn::ToolCompletionAcceptance;
use crate::turn::TurnMachine;

/// Summary produced after executing or blocking all tool calls emitted in one assistant step.
pub(crate) struct ToolBatchOutcome {
    pub(crate) total_calls: usize,
    pub(crate) unsettled_effect_ids: Vec<EffectId>,
    pub(crate) interrupted: bool,
}

struct RawToolCall {
    call_id: ToolCallId,
    name: String,
    arguments_json: String,
}

struct DispatchedCall {
    call_id: ToolCallId,
    handler: Arc<dyn ToolHandler>,
    spec: ToolSpec,
    effect_id: EffectId,
    record: EffectRecord,
    call_ctx: ToolCallContext,
    exec_req: ToolExecutionRequest,
}

enum Stage1Slot {
    AlreadySettledOrIgnored,
    DeferredSettle {
        skipped_spec: Option<ToolSpec>,
        audit_note: Option<(&'static str, String)>,
        effect_outcome: Option<(EffectRecord, EffectState, Option<String>)>,
        settle_content: String,
        is_error: bool,
        mark_interrupted: bool,
    },
    Dispatched(DispatchedCall),
}

/// Pure-`std`, zero-`unsafe` bounded future joiner polling boxed futures concurrently while
/// returning results strictly in input order.
struct JoinAllBoxed<'a, T> {
    slots: Vec<JoinSlot<'a, T>>,
}

enum JoinSlot<'a, T> {
    Pending(BoxFuture<'a, T>),
    Ready(Option<T>),
}

impl<T> Unpin for JoinAllBoxed<'_, T> {}

impl<'a, T> JoinAllBoxed<'a, T> {
    fn new(futures: Vec<BoxFuture<'a, T>>) -> Self {
        Self {
            slots: futures.into_iter().map(JoinSlot::Pending).collect(),
        }
    }
}

impl<T> Future for JoinAllBoxed<'_, T> {
    type Output = Vec<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut all_ready = true;

        for slot in &mut this.slots {
            if let JoinSlot::Pending(fut) = slot {
                match fut.as_mut().poll(cx) {
                    Poll::Ready(val) => *slot = JoinSlot::Ready(Some(val)),
                    Poll::Pending => all_ready = false,
                }
            }
        }

        if all_ready {
            let results = this
                .slots
                .iter_mut()
                .filter_map(|slot| match slot {
                    JoinSlot::Ready(opt) => opt.take(),
                    JoinSlot::Pending(_) => None,
                })
                .collect();
            Poll::Ready(results)
        } else {
            Poll::Pending
        }
    }
}

/// Orchestrates wave-based concurrent read-only tool execution, exclusive serialization for
/// mutating tools, and `FinishReason::Length` truncation guards while keeping WAL persistence
/// in deterministic assistant call order.
pub(crate) struct ToolBatchExecutor<'a> {
    clock: &'a dyn Clock,
    tools: &'a ToolCatalog,
    step_tool_plan: &'a StepToolPlan,
    tool_pipeline: &'a ToolPipeline,
    max_concurrent_read_only_tools: usize,
    approval_mode_override: Option<ApprovalMode>,
}

impl<'a> ToolBatchExecutor<'a> {
    pub(crate) const fn new(
        clock: &'a dyn Clock,
        tools: &'a ToolCatalog,
        step_tool_plan: &'a StepToolPlan,
        tool_pipeline: &'a ToolPipeline,
        max_concurrent_read_only_tools: usize,
        approval_mode_override: Option<ApprovalMode>,
    ) -> Self {
        Self {
            clock,
            tools,
            step_tool_plan,
            tool_pipeline,
            max_concurrent_read_only_tools,
            approval_mode_override,
        }
    }

    /// Blocks tool execution pre-WAL when a model step stopped with [`FinishReason::Length`],
    /// preserving wire `tool_use`/`tool_result` pairing without preparing or dispatching effects.
    pub(crate) async fn settle_truncated_tool_calls(
        &self,
        writer: &mut SessionWriter<'_>,
        machine: &mut TurnMachine,
        turn_id: &TurnId,
        step_id: &StepId,
        assistant_message: &Message,
    ) -> Result<ToolBatchOutcome, EngineError> {
        let calls = extract_calls(assistant_message);
        let total_calls = calls.len();

        writer
            .append(
                self.clock,
                VisibilityScope::AuditOnly,
                SessionEventPayload::AuditNote {
                    category: "truncated_tool_calls_blocked".to_owned(),
                    detail: format!(
                        "blocked {total_calls} tool call(s) because model stopped with finish_reason={:?}",
                        FinishReason::Length
                    ),
                },
            )
            .await?;

        for raw in calls {
            if !self
                .register_and_log_call(writer, machine, turn_id, step_id, &raw)
                .await?
            {
                continue;
            }
            let message = format!(
                "tool call `{}` was not executed because the model response was truncated (finish_reason=length); retry with smaller or incremental tool calls",
                raw.name
            );
            settle_tool_call(
                self.clock,
                writer,
                machine,
                turn_id,
                step_id,
                raw.call_id,
                message,
                true,
            )
            .await?;
        }

        Ok(ToolBatchOutcome {
            total_calls,
            unsettled_effect_ids: Vec::new(),
            interrupted: false,
        })
    }

    /// Executes one assistant step's tool calls using lazy wave partitioning capped by
    /// `max_concurrent_read_only_tools`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn execute_batch(
        &self,
        session_id: &SessionId,
        writer: &mut SessionWriter<'_>,
        machine: &mut TurnMachine,
        turn_id: &TurnId,
        step_id: &StepId,
        assistant_message: &Message,
        cancel: &CancellationToken,
    ) -> Result<ToolBatchOutcome, EngineError> {
        let calls = extract_calls(assistant_message);
        let total_calls = calls.len();
        let mut unsettled_effect_ids = Vec::new();
        let mut interrupted = false;
        let mut cursor = 0usize;

        while cursor < calls.len() {
            let can_wave = unsettled_effect_ids.is_empty()
                && !interrupted
                && !cancel.is_cancelled()
                && self.max_concurrent_read_only_tools > 1
                && self.is_concurrent_eligible(&calls[cursor]);

            let wave_end = if can_wave {
                self.next_concurrent_wave_end(&calls, cursor)
            } else {
                cursor + 1
            };

            self.execute_wave(
                &calls[cursor..wave_end],
                session_id,
                writer,
                machine,
                turn_id,
                step_id,
                cancel,
                &mut unsettled_effect_ids,
                &mut interrupted,
            )
            .await?;

            cursor = wave_end;
        }

        Ok(ToolBatchOutcome {
            total_calls,
            unsettled_effect_ids,
            interrupted,
        })
    }

    fn is_concurrent_eligible(&self, call: &RawToolCall) -> bool {
        if !self.step_tool_plan.is_active(&call.name) {
            return false;
        }
        let Some(handler) = self.tools.get(&call.name) else {
            return false;
        };
        if !handler.spec().effect.is_concurrency_safe() {
            return false;
        }
        let Ok(arguments) = serde_json::from_str::<serde_json::Value>(&call.arguments_json) else {
            return false;
        };
        if handler.validate_arguments(&arguments).is_err() {
            return false;
        }
        let req = ToolExecutionRequest {
            call_id: call.call_id.clone(),
            tool_name: call.name.clone(),
            arguments,
        };
        effective_concurrency_mode(handler.as_ref(), &req) == ConcurrencyMode::Concurrent
    }

    fn next_concurrent_wave_end(&self, calls: &[RawToolCall], start: usize) -> usize {
        let limit = self.max_concurrent_read_only_tools.max(1);
        let mut end = start + 1;
        while end < calls.len() && (end - start) < limit && self.is_concurrent_eligible(&calls[end])
        {
            end += 1;
        }
        end
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_wave(
        &self,
        wave: &[RawToolCall],
        session_id: &SessionId,
        writer: &mut SessionWriter<'_>,
        machine: &mut TurnMachine,
        turn_id: &TurnId,
        step_id: &StepId,
        cancel: &CancellationToken,
        unsettled_effect_ids: &mut Vec<EffectId>,
        interrupted: &mut bool,
    ) -> Result<(), EngineError> {
        let mut slots = Vec::with_capacity(wave.len());
        let mut dispatched_indices = Vec::new();
        let mut dispatched_calls = Vec::new();

        // Stage 1 (sequential, assistant call order): registration, validation, WAL EffectPrepared,
        // admission pipeline, and WAL EffectTransitioned(Dispatched).
        for raw in wave {
            let slot = self
                .prepare_call_slot(
                    raw,
                    session_id,
                    writer,
                    machine,
                    turn_id,
                    step_id,
                    cancel,
                    unsettled_effect_ids,
                    interrupted,
                )
                .await?;
            match slot {
                Stage1Slot::Dispatched(call) => {
                    dispatched_indices.push(slots.len());
                    dispatched_calls.push(call);
                    slots.push(Stage1Slot::AlreadySettledOrIgnored);
                }
                other => slots.push(other),
            }
        }

        // Stage 2 (concurrent for read-only waves > 1): execute dispatched calls cleanly in parallel.
        let mut exec_outcomes: Vec<Option<Result<ToolExecutionOutput, ToolError>>> =
            if dispatched_calls.len() <= 1 {
                let mut single = Vec::with_capacity(dispatched_calls.len());
                if let Some(entry) = dispatched_calls.first() {
                    let res = entry
                        .handler
                        .execute(&entry.call_ctx, &entry.exec_req, cancel)
                        .await;
                    single.push(Some(res));
                }
                single
            } else {
                let mut futures: Vec<BoxFuture<'_, Result<ToolExecutionOutput, ToolError>>> =
                    Vec::with_capacity(dispatched_calls.len());
                for entry in &dispatched_calls {
                    futures.push(
                        entry
                            .handler
                            .execute(&entry.call_ctx, &entry.exec_req, cancel),
                    );
                }
                JoinAllBoxed::new(futures)
                    .await
                    .into_iter()
                    .map(Some)
                    .collect()
            };

        let mut dispatched_iter = dispatched_calls.into_iter().zip(exec_outcomes.iter_mut());
        let mut next_dispatched_idx = 0usize;

        // Stage 3 (sequential, exact original assistant call order): run post-hooks and persist WAL settlements.
        for (slot_idx, slot) in slots.into_iter().enumerate() {
            if dispatched_indices.get(next_dispatched_idx) == Some(&slot_idx) {
                next_dispatched_idx += 1;
                if let Some((entry, outcome_opt)) = dispatched_iter.next()
                    && let Some(exec_result) = outcome_opt.take()
                {
                    self.finish_dispatched_call(
                        writer,
                        machine,
                        turn_id,
                        step_id,
                        entry,
                        exec_result,
                        cancel,
                        unsettled_effect_ids,
                        interrupted,
                    )
                    .await?;
                }
                continue;
            }

            if let Stage1Slot::DeferredSettle {
                skipped_spec,
                audit_note,
                effect_outcome,
                settle_content,
                is_error,
                mark_interrupted,
            } = slot
            {
                if let Some(spec) = skipped_spec {
                    record_skipped_effect(
                        self.clock,
                        writer,
                        turn_id,
                        step_id,
                        &wave[slot_idx].call_id,
                        &spec,
                        &settle_content,
                    )
                    .await?;
                }
                if let Some((mut record, state, evidence_note)) = effect_outcome {
                    record.transition_to(state, evidence_note.clone())?;
                    writer
                        .append(
                            self.clock,
                            VisibilityScope::AuditOnly,
                            SessionEventPayload::EffectTransitioned {
                                turn_id: turn_id.clone(),
                                effect_id: record.effect_id().clone(),
                                call_id: wave[slot_idx].call_id.clone(),
                                state,
                                evidence_note,
                            },
                        )
                        .await?;
                }
                if let Some((category, detail)) = audit_note {
                    writer
                        .append(
                            self.clock,
                            VisibilityScope::AuditOnly,
                            SessionEventPayload::AuditNote {
                                category: category.to_owned(),
                                detail,
                            },
                        )
                        .await?;
                }
                settle_tool_call(
                    self.clock,
                    writer,
                    machine,
                    turn_id,
                    step_id,
                    wave[slot_idx].call_id.clone(),
                    settle_content,
                    is_error,
                )
                .await?;
                if mark_interrupted {
                    *interrupted = true;
                }
            }
        }

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn prepare_call_slot(
        &self,
        raw: &RawToolCall,
        session_id: &SessionId,
        writer: &mut SessionWriter<'_>,
        machine: &mut TurnMachine,
        turn_id: &TurnId,
        step_id: &StepId,
        cancel: &CancellationToken,
        unsettled_effect_ids: &[EffectId],
        interrupted: &mut bool,
    ) -> Result<Stage1Slot, EngineError> {
        if !self
            .register_and_log_call(writer, machine, turn_id, step_id, raw)
            .await?
        {
            return Ok(Stage1Slot::AlreadySettledOrIgnored);
        }

        if !unsettled_effect_ids.is_empty() || *interrupted || cancel.is_cancelled() {
            let mark_interrupted = cancel.is_cancelled() && unsettled_effect_ids.is_empty();
            let reason = if !unsettled_effect_ids.is_empty() {
                "skipped because earlier side effect entered UnknownOutcome".to_owned()
            } else {
                "skipped due to turn cancellation".to_owned()
            };
            let skipped_spec = if self.step_tool_plan.is_active(&raw.name) {
                self.tools.get(&raw.name).map(|h| h.spec().clone())
            } else {
                None
            };
            return Ok(Stage1Slot::DeferredSettle {
                skipped_spec,
                audit_note: None,
                effect_outcome: None,
                settle_content: reason,
                is_error: true,
                mark_interrupted,
            });
        }

        if self.tools.is_deferred(&raw.name) && !self.step_tool_plan.is_active(&raw.name) {
            let msg = format!(
                "tool `{}` is deferred and not yet activated; call `{TOOL_SEARCH_NAME}` to activate it before invoking",
                raw.name
            );
            return Ok(Stage1Slot::DeferredSettle {
                skipped_spec: None,
                audit_note: Some(("tool_not_activated", msg.clone())),
                effect_outcome: None,
                settle_content: msg,
                is_error: true,
                mark_interrupted: false,
            });
        }

        let Some(handler) = self.tools.get(&raw.name) else {
            let msg = format!("unknown tool `{}`", raw.name);
            return Ok(Stage1Slot::DeferredSettle {
                skipped_spec: None,
                audit_note: Some(("unknown_tool", msg.clone())),
                effect_outcome: None,
                settle_content: msg,
                is_error: true,
                mark_interrupted: false,
            });
        };

        let arguments = match serde_json::from_str::<serde_json::Value>(&raw.arguments_json) {
            Ok(val) => val,
            Err(err) => {
                let msg = format!("invalid tool arguments JSON for `{}`: {err}", raw.name);
                return Ok(Stage1Slot::DeferredSettle {
                    skipped_spec: None,
                    audit_note: Some(("invalid_tool_arguments", msg.clone())),
                    effect_outcome: None,
                    settle_content: msg,
                    is_error: true,
                    mark_interrupted: false,
                });
            }
        };

        if let Err(err) = handler.validate_arguments(&arguments) {
            let msg = err.to_string();
            return Ok(Stage1Slot::DeferredSettle {
                skipped_spec: None,
                audit_note: Some(("invalid_tool_arguments", msg.clone())),
                effect_outcome: None,
                settle_content: msg,
                is_error: true,
                mark_interrupted: false,
            });
        }

        let spec = handler.spec().clone();
        let effect_id = EffectId::generate();
        let idempotency_key = build_idempotency_key(turn_id, step_id, &raw.call_id, &spec)?;
        let mut record = EffectRecord::prepare(
            effect_id.clone(),
            raw.call_id.clone(),
            spec.effect.clone(),
            idempotency_key.clone(),
        )?;

        let call_ctx = ToolCallContext {
            session_id: session_id.clone(),
            turn_id: turn_id.clone(),
            step_id: step_id.clone(),
            call_id: raw.call_id.clone(),
            idempotency_key: idempotency_key.clone(),
        };

        // WAL: persist Prepared strictly before evaluating admission or executing.
        writer
            .append(
                self.clock,
                VisibilityScope::AuditOnly,
                SessionEventPayload::EffectPrepared {
                    turn_id: turn_id.clone(),
                    step_id: step_id.clone(),
                    effect_id: effect_id.clone(),
                    call_id: raw.call_id.clone(),
                    declaration: spec.effect.clone(),
                    idempotency_key,
                },
            )
            .await?;

        let exec_req = ToolExecutionRequest {
            call_id: raw.call_id.clone(),
            tool_name: raw.name.clone(),
            arguments,
        };

        // An interrupt must not wait on (or be overridden by) a pending approval prompt: the
        // admission future is dropped on cancel and the call fails closed before Dispatched.
        let admission = {
            let mut admission = std::pin::pin!(self.tool_pipeline.evaluate_admission_with_mode(
                &call_ctx,
                &exec_req,
                &spec,
                self.approval_mode_override,
            ));
            let mut cancelled = std::pin::pin!(cancel.cancelled());
            std::future::poll_fn(|cx| {
                if let Poll::Ready(outcome) = admission.as_mut().poll(cx) {
                    return Poll::Ready(Some(outcome));
                }
                if cancelled.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(None);
                }
                Poll::Pending
            })
            .await
        };
        let Some(admission) = admission else {
            return Ok(Self::interrupted_before_dispatch(record));
        };

        match admission {
            Ok(report) => {
                if let Some(audit) = report.approval_audit {
                    if audit.requested {
                        writer
                            .append(
                                self.clock,
                                VisibilityScope::AuditOnly,
                                SessionEventPayload::ApprovalRequested {
                                    turn_id: turn_id.clone(),
                                    step_id: step_id.clone(),
                                    call_id: raw.call_id.clone(),
                                    tool_name: audit.tool_name.clone(),
                                    summary: audit.summary,
                                    effect: audit.effect,
                                    approval_mode: audit.approval_mode,
                                },
                            )
                            .await?;
                    }
                    writer
                        .append(
                            self.clock,
                            VisibilityScope::AuditOnly,
                            SessionEventPayload::ApprovalDecided {
                                turn_id: turn_id.clone(),
                                step_id: step_id.clone(),
                                call_id: raw.call_id.clone(),
                                tool_name: audit.tool_name,
                                decision: audit.decision,
                                source: audit.source,
                            },
                        )
                        .await?;
                }
                match report.disposition {
                    PipelineDisposition::Proceed => {}
                    PipelineDisposition::Denied { reason } => {
                        return Ok(Stage1Slot::DeferredSettle {
                            skipped_spec: None,
                            audit_note: Some(("tool_denied", reason.clone())),
                            effect_outcome: Some((
                                record,
                                EffectState::Cancelled,
                                Some(reason.clone()),
                            )),
                            settle_content: format!("tool execution denied: {reason}"),
                            is_error: true,
                            mark_interrupted: cancel.is_cancelled(),
                        });
                    }
                }
            }
            Err(err) => {
                let reason = err.to_string();
                return Ok(Stage1Slot::DeferredSettle {
                    skipped_spec: None,
                    audit_note: None,
                    effect_outcome: Some((record, EffectState::Failed, Some(reason.clone()))),
                    settle_content: format!("tool admission error: {reason}"),
                    is_error: true,
                    mark_interrupted: false,
                });
            }
        }

        if cancel.is_cancelled() {
            return Ok(Self::interrupted_before_dispatch(record));
        }

        // WAL: persist Dispatched strictly before invoking ToolHandler::execute.
        record.transition_to(EffectState::Dispatched, None)?;
        writer
            .append(
                self.clock,
                VisibilityScope::AuditOnly,
                SessionEventPayload::EffectTransitioned {
                    turn_id: turn_id.clone(),
                    effect_id: effect_id.clone(),
                    call_id: raw.call_id.clone(),
                    state: EffectState::Dispatched,
                    evidence_note: None,
                },
            )
            .await?;

        Ok(Stage1Slot::Dispatched(DispatchedCall {
            call_id: raw.call_id.clone(),
            handler,
            spec,
            effect_id,
            record,
            call_ctx,
            exec_req,
        }))
    }

    /// Fails a `Prepared` call closed because the turn was interrupted before dispatch.
    ///
    /// The effect is cancelled without ever reaching `Dispatched`, so it can never be
    /// replayed or need reconciliation.
    fn interrupted_before_dispatch(record: EffectRecord) -> Stage1Slot {
        let reason = "turn interrupted before the tool was dispatched".to_owned();
        Stage1Slot::DeferredSettle {
            skipped_spec: None,
            audit_note: Some(("tool_denied", reason.clone())),
            effect_outcome: Some((record, EffectState::Cancelled, Some(reason.clone()))),
            settle_content: format!("tool execution denied: {reason}"),
            is_error: true,
            mark_interrupted: true,
        }
    }

    async fn register_and_log_call(
        &self,
        writer: &mut SessionWriter<'_>,
        machine: &mut TurnMachine,
        turn_id: &TurnId,
        step_id: &StepId,
        raw: &RawToolCall,
    ) -> Result<bool, EngineError> {
        match machine.register_tool_call(step_id, raw.call_id.clone()) {
            ToolCompletionAcceptance::Accepted => {}
            ToolCompletionAcceptance::IgnoredDuplicate { call_id } => {
                writer
                    .append(
                        self.clock,
                        VisibilityScope::AuditOnly,
                        SessionEventPayload::AuditNote {
                            category: "duplicate_tool_call_ignored".to_owned(),
                            detail: format!("ignored duplicate tool call `{call_id}`"),
                        },
                    )
                    .await?;
                return Ok(false);
            }
            ToolCompletionAcceptance::IgnoredLate { reason } => {
                writer
                    .append(
                        self.clock,
                        VisibilityScope::AuditOnly,
                        SessionEventPayload::AuditNote {
                            category: "late_tool_call_ignored".to_owned(),
                            detail: reason,
                        },
                    )
                    .await?;
                return Ok(false);
            }
        }

        writer
            .append(
                self.clock,
                VisibilityScope::AuditOnly,
                SessionEventPayload::ToolCalled {
                    turn_id: turn_id.clone(),
                    step_id: step_id.clone(),
                    call_id: raw.call_id.clone(),
                    name: raw.name.clone(),
                    arguments_json: raw.arguments_json.clone(),
                },
            )
            .await?;
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_dispatched_call(
        &self,
        writer: &mut SessionWriter<'_>,
        machine: &mut TurnMachine,
        turn_id: &TurnId,
        step_id: &StepId,
        mut entry: DispatchedCall,
        exec_result: Result<ToolExecutionOutput, ToolError>,
        cancel: &CancellationToken,
        unsettled_effect_ids: &mut Vec<EffectId>,
        interrupted: &mut bool,
    ) -> Result<(), EngineError> {
        let call_id = entry.call_id;
        let effect_id = entry.effect_id;

        match exec_result {
            Ok(_output) if cancel.is_cancelled() => {
                writer
                    .append(
                        self.clock,
                        VisibilityScope::AuditOnly,
                        SessionEventPayload::AuditNote {
                            category: "late_tool_response_after_cancel".to_owned(),
                            detail: format!(
                                "tool `{}` returned after cancellation",
                                entry.exec_req.tool_name
                            ),
                        },
                    )
                    .await?;
                if entry.spec.effect.effect_class == EffectClass::NonIdempotentExternal {
                    let note =
                        "non-idempotent external tool returned late response after cancellation"
                            .to_owned();
                    entry
                        .record
                        .transition_to(EffectState::UnknownOutcome, Some(note.clone()))?;
                    writer
                        .append(
                            self.clock,
                            VisibilityScope::AuditOnly,
                            SessionEventPayload::EffectTransitioned {
                                turn_id: turn_id.clone(),
                                effect_id: effect_id.clone(),
                                call_id,
                                state: EffectState::UnknownOutcome,
                                evidence_note: Some(note),
                            },
                        )
                        .await?;
                    unsettled_effect_ids.push(effect_id);
                } else {
                    let note = "late tool response ignored after cancellation".to_owned();
                    entry
                        .record
                        .transition_to(EffectState::Cancelled, Some(note.clone()))?;
                    writer
                        .append(
                            self.clock,
                            VisibilityScope::AuditOnly,
                            SessionEventPayload::EffectTransitioned {
                                turn_id: turn_id.clone(),
                                effect_id,
                                call_id: call_id.clone(),
                                state: EffectState::Cancelled,
                                evidence_note: Some(note),
                            },
                        )
                        .await?;
                    settle_tool_call(
                        self.clock,
                        writer,
                        machine,
                        turn_id,
                        step_id,
                        call_id,
                        "tool execution cancelled (late response ignored)".to_owned(),
                        true,
                    )
                    .await?;
                    *interrupted = true;
                }
            }
            Ok(output) => match self
                .tool_pipeline
                .run_post_hooks(&entry.call_ctx, &entry.exec_req, output)
                .await
            {
                Ok(final_output) => {
                    let activation = if entry.exec_req.tool_name == TOOL_SEARCH_NAME
                        && !final_output.is_error
                        && self.tools.has_deferred_tools()
                    {
                        extract_tool_search_activation(&final_output)
                    } else {
                        None
                    };
                    let next_state = if final_output.is_error {
                        EffectState::Failed
                    } else {
                        EffectState::Succeeded
                    };
                    let audit_note = final_output.effective_audit_note();
                    entry.record.transition_to(next_state, audit_note.clone())?;
                    writer
                        .append(
                            self.clock,
                            VisibilityScope::AuditOnly,
                            SessionEventPayload::EffectTransitioned {
                                turn_id: turn_id.clone(),
                                effect_id,
                                call_id: call_id.clone(),
                                state: next_state,
                                evidence_note: audit_note,
                            },
                        )
                        .await?;
                    settle_tool_output(
                        self.clock,
                        writer,
                        machine,
                        turn_id,
                        step_id,
                        call_id,
                        final_output,
                    )
                    .await?;
                    if let Some(activation) = activation {
                        let already_active: BTreeSet<String> =
                            project_events(writer.events(), ActivatedToolsProjection::new())
                                .into_iter()
                                .collect();
                        let mut seen_new = BTreeSet::new();
                        let mut newly_activated = Vec::new();
                        for name in activation.tool_names {
                            if self.tools.is_deferred(&name)
                                && !already_active.contains(&name)
                                && seen_new.insert(name.clone())
                            {
                                newly_activated.push(name);
                            }
                        }
                        if !newly_activated.is_empty() {
                            writer
                                .append(
                                    self.clock,
                                    VisibilityScope::AuditOnly,
                                    SessionEventPayload::ToolsActivated {
                                        turn_id: turn_id.clone(),
                                        step_id: step_id.clone(),
                                        tool_names: newly_activated,
                                        query: activation.query,
                                    },
                                )
                                .await?;
                        }
                    }
                }
                Err(post_err) => {
                    let reason = post_err.to_string();
                    entry
                        .record
                        .transition_to(EffectState::Failed, Some(reason.clone()))?;
                    writer
                        .append(
                            self.clock,
                            VisibilityScope::AuditOnly,
                            SessionEventPayload::EffectTransitioned {
                                turn_id: turn_id.clone(),
                                effect_id,
                                call_id: call_id.clone(),
                                state: EffectState::Failed,
                                evidence_note: Some(reason.clone()),
                            },
                        )
                        .await?;
                    settle_tool_call(
                        self.clock,
                        writer,
                        machine,
                        turn_id,
                        step_id,
                        call_id,
                        format!("tool post-processing error: {reason}"),
                        true,
                    )
                    .await?;
                }
            },
            Err(err) if err.is_unknown_outcome() => {
                let note = err.to_string();
                entry
                    .record
                    .transition_to(EffectState::UnknownOutcome, Some(note.clone()))?;
                writer
                    .append(
                        self.clock,
                        VisibilityScope::AuditOnly,
                        SessionEventPayload::EffectTransitioned {
                            turn_id: turn_id.clone(),
                            effect_id: effect_id.clone(),
                            call_id,
                            state: EffectState::UnknownOutcome,
                            evidence_note: Some(note.clone()),
                        },
                    )
                    .await?;
                writer
                    .append(
                        self.clock,
                        VisibilityScope::AuditOnly,
                        SessionEventPayload::AuditNote {
                            category: "effect_unknown_outcome".to_owned(),
                            detail: format!("effect {effect_id}: {note}"),
                        },
                    )
                    .await?;
                unsettled_effect_ids.push(effect_id);
            }
            Err(ToolError::Cancelled) => {
                if entry.spec.effect.effect_class == EffectClass::NonIdempotentExternal {
                    let note = "non-idempotent external effect cancelled after dispatch".to_owned();
                    entry
                        .record
                        .transition_to(EffectState::UnknownOutcome, Some(note.clone()))?;
                    writer
                        .append(
                            self.clock,
                            VisibilityScope::AuditOnly,
                            SessionEventPayload::EffectTransitioned {
                                turn_id: turn_id.clone(),
                                effect_id: effect_id.clone(),
                                call_id,
                                state: EffectState::UnknownOutcome,
                                evidence_note: Some(note),
                            },
                        )
                        .await?;
                    unsettled_effect_ids.push(effect_id);
                } else {
                    let note = "tool execution cancelled".to_owned();
                    entry
                        .record
                        .transition_to(EffectState::Cancelled, Some(note.clone()))?;
                    writer
                        .append(
                            self.clock,
                            VisibilityScope::AuditOnly,
                            SessionEventPayload::EffectTransitioned {
                                turn_id: turn_id.clone(),
                                effect_id,
                                call_id: call_id.clone(),
                                state: EffectState::Cancelled,
                                evidence_note: Some(note.clone()),
                            },
                        )
                        .await?;
                    settle_tool_call(
                        self.clock, writer, machine, turn_id, step_id, call_id, note, true,
                    )
                    .await?;
                    *interrupted = true;
                }
            }
            Err(err) => {
                let note = err.to_string();
                entry
                    .record
                    .transition_to(EffectState::Failed, Some(note.clone()))?;
                writer
                    .append(
                        self.clock,
                        VisibilityScope::AuditOnly,
                        SessionEventPayload::EffectTransitioned {
                            turn_id: turn_id.clone(),
                            effect_id,
                            call_id: call_id.clone(),
                            state: EffectState::Failed,
                            evidence_note: Some(note.clone()),
                        },
                    )
                    .await?;
                settle_tool_call(
                    self.clock,
                    writer,
                    machine,
                    turn_id,
                    step_id,
                    call_id,
                    format!("tool execution error: {note}"),
                    true,
                )
                .await?;
            }
        }

        Ok(())
    }
}

fn extract_calls(assistant_message: &Message) -> Vec<RawToolCall> {
    assistant_message
        .tool_calls()
        .into_iter()
        .map(|tc| RawToolCall {
            call_id: tc.call_id.clone(),
            name: tc.name.to_owned(),
            arguments_json: tc.arguments_json.to_owned(),
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn settle_tool_call(
    clock: &dyn Clock,
    writer: &mut SessionWriter<'_>,
    machine: &mut TurnMachine,
    turn_id: &TurnId,
    step_id: &StepId,
    call_id: ToolCallId,
    content: String,
    is_error: bool,
) -> Result<(), EngineError> {
    let output = ToolExecutionOutput::from_parts(vec![ToolResultPart::text(content)], is_error);
    settle_tool_output(clock, writer, machine, turn_id, step_id, call_id, output).await
}

async fn settle_tool_output(
    clock: &dyn Clock,
    writer: &mut SessionWriter<'_>,
    machine: &mut TurnMachine,
    turn_id: &TurnId,
    step_id: &StepId,
    call_id: ToolCallId,
    output: ToolExecutionOutput,
) -> Result<(), EngineError> {
    match machine.accept_tool_completion(step_id, &call_id) {
        ToolCompletionAcceptance::Accepted => {
            let visibility = if output.has_redacted_evidence() {
                VisibilityScope::RedactedEvidence
            } else {
                VisibilityScope::ModelEligible
            };
            let (content, parts) = split_tool_result_parts(output.parts);
            writer
                .append(
                    clock,
                    visibility,
                    SessionEventPayload::ToolSettled {
                        turn_id: turn_id.clone(),
                        step_id: step_id.clone(),
                        call_id,
                        content,
                        parts,
                        is_error: output.is_error,
                    },
                )
                .await
        }
        ToolCompletionAcceptance::IgnoredDuplicate { call_id } => {
            writer
                .append(
                    clock,
                    VisibilityScope::AuditOnly,
                    SessionEventPayload::AuditNote {
                        category: "duplicate_tool_completion_ignored".to_owned(),
                        detail: format!("ignored duplicate settlement for call `{call_id}`"),
                    },
                )
                .await
        }
        ToolCompletionAcceptance::IgnoredLate { reason } => {
            writer
                .append(
                    clock,
                    VisibilityScope::AuditOnly,
                    SessionEventPayload::AuditNote {
                        category: "late_tool_completion_ignored".to_owned(),
                        detail: reason,
                    },
                )
                .await
        }
    }
}

async fn record_skipped_effect(
    clock: &dyn Clock,
    writer: &mut SessionWriter<'_>,
    turn_id: &TurnId,
    step_id: &StepId,
    call_id: &ToolCallId,
    spec: &ToolSpec,
    reason: &str,
) -> Result<(), EngineError> {
    let effect_id = EffectId::generate();
    let idempotency_key = build_idempotency_key(turn_id, step_id, call_id, spec)?;
    let mut record = EffectRecord::prepare(
        effect_id.clone(),
        call_id.clone(),
        spec.effect.clone(),
        idempotency_key.clone(),
    )?;
    record.transition_to(EffectState::Cancelled, Some(reason.to_owned()))?;
    writer
        .append(
            clock,
            VisibilityScope::AuditOnly,
            SessionEventPayload::EffectPrepared {
                turn_id: turn_id.clone(),
                step_id: step_id.clone(),
                effect_id: effect_id.clone(),
                call_id: call_id.clone(),
                declaration: spec.effect.clone(),
                idempotency_key,
            },
        )
        .await?;
    writer
        .append(
            clock,
            VisibilityScope::AuditOnly,
            SessionEventPayload::EffectTransitioned {
                turn_id: turn_id.clone(),
                effect_id,
                call_id: call_id.clone(),
                state: EffectState::Cancelled,
                evidence_note: Some(reason.to_owned()),
            },
        )
        .await?;
    Ok(())
}

fn build_idempotency_key(
    turn_id: &TurnId,
    step_id: &StepId,
    call_id: &ToolCallId,
    spec: &ToolSpec,
) -> Result<Option<IdempotencyKey>, EngineError> {
    if spec.effect.requires_idempotency_key
        || !matches!(spec.effect.effect_class, EffectClass::ReadOnly)
    {
        let key = IdempotencyKey::new(format!("{turn_id}:{step_id}:{call_id}"))
            .map_err(|err| EngineError::InvalidConfig(err.to_string()))?;
        Ok(Some(key))
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::task::Context;
    use std::task::Poll;
    use std::task::Wake;
    use std::task::Waker;
    use std::thread;

    use hameo_protocol::BoxFuture;
    use hameo_protocol::CancellationToken;
    use hameo_protocol::EffectClass;
    use hameo_protocol::EffectDeclaration;
    use hameo_protocol::SystemClock;
    use hameo_protocol::ToolCallId;
    use hameo_tools::ConcurrencyMode;
    use hameo_tools::ToolCallContext;
    use hameo_tools::ToolCatalog;
    use hameo_tools::ToolError;
    use hameo_tools::ToolExecutionOutput;
    use hameo_tools::ToolExecutionRequest;
    use hameo_tools::ToolHandler;
    use hameo_tools::ToolPipeline;
    use hameo_tools::ToolRegistrationOptions;
    use hameo_tools::ToolSpec;
    use serde_json::json;

    use super::JoinAllBoxed;
    use super::RawToolCall;
    use super::ToolBatchExecutor;

    struct ThreadWaker(thread::Thread);
    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        let mut pinned = std::pin::pin!(future);
        let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
        let mut cx = Context::from_waker(&waker);
        loop {
            match pinned.as_mut().poll(&mut cx) {
                Poll::Ready(output) => return output,
                Poll::Pending => thread::park(),
            }
        }
    }

    struct WaitForFlagFuture {
        ready: Arc<AtomicBool>,
        polls: Arc<AtomicUsize>,
    }

    impl Future for WaitForFlagFuture {
        type Output = &'static str;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            self.polls.fetch_add(1, Ordering::SeqCst);
            if self.ready.load(Ordering::SeqCst) {
                Poll::Ready("slow-first-slot")
            } else {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }
    }

    struct SetFlagFuture {
        ready: Arc<AtomicBool>,
    }

    impl Future for SetFlagFuture {
        type Output = &'static str;

        fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
            self.ready.store(true, Ordering::SeqCst);
            Poll::Ready("fast-second-slot")
        }
    }

    #[test]
    fn join_all_boxed_polls_concurrently_and_preserves_input_order() {
        let ready = Arc::new(AtomicBool::new(false));
        let slow_polls = Arc::new(AtomicUsize::new(0));
        let f0: BoxFuture<'_, &'static str> = Box::pin(WaitForFlagFuture {
            ready: ready.clone(),
            polls: slow_polls.clone(),
        });
        let f1: BoxFuture<'_, &'static str> = Box::pin(SetFlagFuture { ready });

        let out = block_on(JoinAllBoxed::new(vec![f0, f1]));
        assert_eq!(out, vec!["slow-first-slot", "fast-second-slot"]);
        assert!(slow_polls.load(Ordering::SeqCst) >= 2);
    }

    struct TestModeTool {
        spec: ToolSpec,
        mode: ConcurrencyMode,
    }

    impl ToolHandler for TestModeTool {
        fn spec(&self) -> &ToolSpec {
            &self.spec
        }

        fn validate_arguments(&self, arguments: &serde_json::Value) -> Result<(), ToolError> {
            if arguments.get("invalid").is_some() {
                return Err(ToolError::InvalidArguments("marked invalid".to_owned()));
            }
            Ok(())
        }

        fn concurrency_mode(&self, _request: &ToolExecutionRequest) -> ConcurrencyMode {
            self.mode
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

    #[test]
    fn wave_partition_splits_around_exclusive_tools_and_respects_cap() {
        let mut catalog = ToolCatalog::new();
        catalog
            .register(Arc::new(TestModeTool {
                spec: ToolSpec {
                    name: "ro_conc".to_owned(),
                    description: "concurrent read".to_owned(),
                    parameters_schema: json!({"type": "object"}),
                    effect: EffectDeclaration {
                        effect_class: EffectClass::ReadOnly,
                        resource_scope: "test".to_owned(),
                        requires_idempotency_key: false,
                    },
                    strict: None,
                },
                mode: ConcurrencyMode::Concurrent,
            }))
            .expect("register ro_conc");
        catalog
            .register(Arc::new(TestModeTool {
                spec: ToolSpec {
                    name: "ro_excl".to_owned(),
                    description: "exclusive read".to_owned(),
                    parameters_schema: json!({"type": "object"}),
                    effect: EffectDeclaration {
                        effect_class: EffectClass::ReadOnly,
                        resource_scope: "test".to_owned(),
                        requires_idempotency_key: false,
                    },
                    strict: None,
                },
                mode: ConcurrencyMode::Exclusive,
            }))
            .expect("register ro_excl");
        catalog
            .register(Arc::new(TestModeTool {
                spec: ToolSpec {
                    name: "mut_claim_conc".to_owned(),
                    description: "mutating claiming concurrent".to_owned(),
                    parameters_schema: json!({"type": "object"}),
                    effect: EffectDeclaration {
                        effect_class: EffectClass::IdempotentWrite,
                        resource_scope: "test".to_owned(),
                        requires_idempotency_key: true,
                    },
                    strict: None,
                },
                // Mutating tool must still be clamped to Exclusive wave barrier.
                mode: ConcurrencyMode::Concurrent,
            }))
            .expect("register mut");
        catalog
            .register_with_options(
                Arc::new(TestModeTool {
                    spec: ToolSpec {
                        name: "deferred_ro".to_owned(),
                        description: "deferred concurrent read".to_owned(),
                        parameters_schema: json!({"type": "object"}),
                        effect: EffectDeclaration {
                            effect_class: EffectClass::ReadOnly,
                            resource_scope: "test".to_owned(),
                            requires_idempotency_key: false,
                        },
                        strict: None,
                    },
                    mode: ConcurrencyMode::Concurrent,
                }),
                ToolRegistrationOptions::deferred().with_namespace("ops"),
            )
            .expect("register deferred_ro");

        let pipeline = ToolPipeline::new();
        let clock = SystemClock;
        let initial_plan = catalog.plan_for_step(&[]);
        let executor = ToolBatchExecutor::new(&clock, &catalog, &initial_plan, &pipeline, 2, None);

        let raw = |id: &str, name: &str, args: &str| RawToolCall {
            call_id: ToolCallId::new(id).expect("call id"),
            name: name.to_owned(),
            arguments_json: args.to_owned(),
        };
        let calls = vec![
            raw("c0", "ro_conc", "{}"),
            raw("c1", "ro_conc", "{}"),
            raw("c2", "ro_conc", "{}"),
            raw("c3", "mut_claim_conc", "{}"),
            raw("c4", "ro_excl", "{}"),
            raw("c5", "ro_conc", "{\"invalid\":true}"),
            raw("c6", "unknown", "{}"),
            raw("c7", "ro_conc", "{}"),
            raw("c8", "deferred_ro", "{}"),
        ];

        assert!(executor.is_concurrent_eligible(&calls[0]));
        assert!(executor.is_concurrent_eligible(&calls[1]));
        assert!(executor.is_concurrent_eligible(&calls[2]));
        assert!(!executor.is_concurrent_eligible(&calls[3]));
        assert!(!executor.is_concurrent_eligible(&calls[4]));
        assert!(!executor.is_concurrent_eligible(&calls[5]));
        assert!(!executor.is_concurrent_eligible(&calls[6]));
        assert!(executor.is_concurrent_eligible(&calls[7]));
        // Unactivated deferred tool is NOT concurrent-eligible.
        assert!(!executor.is_concurrent_eligible(&calls[8]));

        // Starting at 0 with cap=2 yields wave [0..2), leaving c2 as next wave.
        assert_eq!(executor.next_concurrent_wave_end(&calls, 0), 2);
        // Starting at 2 stops at mut_claim_conc (index 3).
        assert_eq!(executor.next_concurrent_wave_end(&calls, 2), 3);

        // Once activated in the step plan, deferred_ro IS concurrent-eligible.
        let activated_plan = catalog.plan_for_step(&["deferred_ro".to_owned()]);
        let activated_executor =
            ToolBatchExecutor::new(&clock, &catalog, &activated_plan, &pipeline, 2, None);
        assert!(activated_executor.is_concurrent_eligible(&calls[8]));
    }
}
