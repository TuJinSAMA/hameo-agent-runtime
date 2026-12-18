//! Output formatting and event stream renderers for `hameo exec` and REPL modes.

use std::fmt::Write as _;
use std::io::Write;

use hameo_protocol::EffectClass;
use hameo_protocol::EffectState;
use hameo_protocol::ReconcileOutcome;
use hameo_protocol::TurnId;
use hameo_protocol::TurnState;
use hameo_protocol::VerificationVerdict;
use hameo_protocol::wire::v1::KnownSessionEventNotification;
use hameo_protocol::wire::v1::KnownSessionEventPayload;
use hameo_protocol::wire::v1::KnownStreamDelta;
use hameo_protocol::wire::v1::SessionLoadResult;
use hameo_protocol::wire::v1::WireApprovalDecision;
use hameo_protocol::wire::v1::WireApprovalDecisionSource;
use hameo_protocol::wire::v1::WireContentPart;
use hameo_protocol::wire::v1::WireMessage;
use hameo_protocol::wire::v1::WireSessionEventNotification;
use hameo_protocol::wire::v1::WireSessionEventPayload;
use hameo_protocol::wire::v1::WireSessionSummary;
use hameo_protocol::wire::v1::WireStreamDelta;
use hameo_protocol::wire::v1::WireTokenUsage;
use hameo_protocol::wire::v1::WireTurnTerminal;

use crate::error::CliError;
use crate::error::CliExitCode;

const MAX_TOOL_ERROR_PREVIEW_CHARS: usize = 120;

/// Terminal outcome extracted from a turn's `TurnEnded` event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecTurnOutcome {
    pub turn_id: TurnId,
    pub final_state: TurnState,
    pub exit_code: CliExitCode,
    pub final_text: Option<String>,
    pub usage: Option<WireTokenUsage>,
}

/// Maps a `TurnEnded` payload's terminal status (or fallback state) to its Gate C3 exit code.
#[must_use]
pub const fn exit_code_for_turn_ended(
    final_state: TurnState,
    terminal: Option<&WireTurnTerminal>,
) -> CliExitCode {
    match terminal {
        Some(term) => CliExitCode::from_wire_terminal(term),
        None => CliExitCode::from_turn_state(final_state),
    }
}

/// Concatenates all plain-text parts inside a [`WireMessage`].
#[must_use]
pub fn extract_message_text(message: &WireMessage) -> String {
    let mut out = String::new();
    for part in &message.parts {
        if let WireContentPart::Text { text } = part {
            out.push_str(text);
        }
    }
    out
}

/// Formats token counts for human-readable `stderr` summaries.
#[must_use]
pub fn format_token_usage(usage: &WireTokenUsage) -> String {
    match usage.cached_input_tokens {
        Some(cached) if cached > 0 => format!(
            "in={} (cached={cached}), out={}, total={}",
            usage.input_tokens,
            usage.output_tokens,
            usage.total_tokens()
        ),
        _ => format!(
            "in={}, out={}, total={}",
            usage.input_tokens,
            usage.output_tokens,
            usage.total_tokens()
        ),
    }
}

/// Returns the canonical `snake_case` label for an [`EffectClass`].
#[must_use]
pub const fn format_effect_class(class: EffectClass) -> &'static str {
    match class {
        EffectClass::ReadOnly => "read_only",
        EffectClass::IdempotentWrite => "idempotent_write",
        EffectClass::NonIdempotentExternal => "non_idempotent_external",
    }
}

/// Returns the canonical `snake_case` label for an [`EffectState`].
#[must_use]
pub const fn format_effect_state(state: EffectState) -> &'static str {
    match state {
        EffectState::Prepared => "prepared",
        EffectState::Dispatched => "dispatched",
        EffectState::Succeeded => "succeeded",
        EffectState::Failed => "failed",
        EffectState::Cancelled => "cancelled",
        EffectState::UnknownOutcome => "unknown_outcome",
    }
}

/// Returns the canonical `snake_case` label for a [`TurnState`].
#[must_use]
pub const fn format_turn_state(state: TurnState) -> &'static str {
    match state {
        TurnState::Idle => "idle",
        TurnState::Running => "running",
        TurnState::AwaitingReconcile => "awaiting_reconcile",
        TurnState::Verifying => "verifying",
        TurnState::VerifiedComplete => "verified_complete",
        TurnState::VerificationFailed => "verification_failed",
        TurnState::Interrupted => "interrupted",
        TurnState::Failed => "failed",
    }
}

/// Formats a [`WireApprovalDecision`] into a concise single-line summary.
#[must_use]
pub fn format_approval_decision(decision: &WireApprovalDecision) -> String {
    match decision {
        WireApprovalDecision::AllowOnce => "allow_once".to_owned(),
        WireApprovalDecision::AllowSession => "allow_session".to_owned(),
        WireApprovalDecision::AllowScope { scope } => {
            let mut detail = format!("allow_scope(tool={}", scope.tool_name);
            if let Some(path) = &scope.path_prefix {
                let _ = write!(detail, ", path={path}");
            }
            if let Some(cmd) = &scope.command_prefix {
                let _ = write!(detail, ", cmd={cmd}");
            }
            detail.push(')');
            detail
        }
        WireApprovalDecision::Deny { reason: Some(r) } => format!("deny ({r})"),
        WireApprovalDecision::Deny { reason: None } => "deny".to_owned(),
    }
}

/// Returns the canonical `snake_case` label for a [`WireApprovalDecisionSource`].
#[must_use]
pub const fn format_approval_source(source: WireApprovalDecisionSource) -> &'static str {
    match source {
        WireApprovalDecisionSource::PolicyAuto => "policy_auto",
        WireApprovalDecisionSource::ClientResponse => "client_response",
        WireApprovalDecisionSource::CachedGrant => "cached_grant",
        WireApprovalDecisionSource::FailClosedNoApprover => "fail_closed_no_approver",
        WireApprovalDecisionSource::FailClosedTimeout => "fail_closed_timeout",
        WireApprovalDecisionSource::FailClosedDisconnect => "fail_closed_disconnect",
        WireApprovalDecisionSource::FailClosedError => "fail_closed_error",
    }
}

/// Formats a [`ReconcileOutcome`] into a concise diagnostic line.
#[must_use]
pub fn format_reconcile_outcome(outcome: &ReconcileOutcome) -> String {
    match outcome {
        ReconcileOutcome::ConfirmedSucceeded { summary } => {
            format!("confirmed_succeeded ({summary})")
        }
        ReconcileOutcome::ConfirmedNotApplied { reason } => {
            format!("confirmed_not_applied ({reason})")
        }
        ReconcileOutcome::RequiresManualReview { evidence } => {
            format!("requires_manual_review ({evidence})")
        }
    }
}

/// Formats notable persisted session events as concise single-line `stderr` progress notes.
#[must_use]
pub fn format_persisted_progress(payload: &KnownSessionEventPayload) -> Option<String> {
    match payload {
        KnownSessionEventPayload::ToolCalled { name, .. } => Some(format!("[tool] {name}")),
        KnownSessionEventPayload::ToolSettled {
            call_id,
            is_error,
            content,
            ..
        } => {
            if *is_error {
                let preview = truncate_single_line(content, MAX_TOOL_ERROR_PREVIEW_CHARS);
                if preview.is_empty() {
                    Some(format!("[tool error] {call_id}"))
                } else {
                    Some(format!("[tool error] {call_id}: {preview}"))
                }
            } else {
                Some(format!("[tool ok] {call_id}"))
            }
        }
        KnownSessionEventPayload::ApprovalDecided {
            tool_name,
            decision,
            source,
            ..
        } => Some(format!(
            "[approval] {tool_name}: {} ({})",
            format_approval_decision(decision),
            format_approval_source(*source)
        )),
        KnownSessionEventPayload::ProviderRetry {
            attempt,
            max_attempts,
            delay_ms,
            status_code,
            reason,
            invalidated_stream,
            ..
        } => {
            let mut line = format!(
                "[retry] attempt {attempt}/{max_attempts} in {delay_ms}ms: {}",
                truncate_single_line(reason, MAX_TOOL_ERROR_PREVIEW_CHARS)
            );
            if let Some(code) = status_code {
                let _ = write!(line, " (status {code})");
            }
            if *invalidated_stream {
                line.push_str(" [stream invalidated]");
            }
            Some(line)
        }
        KnownSessionEventPayload::ContextCompacted {
            replaced_from_seq,
            replaced_to_seq,
            estimated_tokens_before,
            estimated_tokens_after,
            ..
        } => {
            let mut line = format!("[compact] seq {replaced_from_seq}..={replaced_to_seq}");
            if let (Some(before), Some(after)) = (estimated_tokens_before, estimated_tokens_after) {
                let _ = write!(line, " (~{before} -> ~{after} tokens)");
            }
            Some(line)
        }
        KnownSessionEventPayload::VerificationRecorded {
            verdict, summary, ..
        } => Some(format!(
            "[verify] {}: {summary}",
            format_verification_verdict(*verdict)
        )),
        KnownSessionEventPayload::EffectTransitioned {
            effect_id,
            state: EffectState::UnknownOutcome,
            evidence_note,
            ..
        } => match evidence_note {
            Some(note) if !note.is_empty() => Some(format!(
                "[effect] {effect_id} entered unknown_outcome: {note}"
            )),
            _ => Some(format!("[effect] {effect_id} entered unknown_outcome")),
        },
        _ => None,
    }
}

/// Formats a list of persisted sessions returned by `session/list`.
#[must_use]
pub fn format_session_list(sessions: &[WireSessionSummary]) -> String {
    if sessions.is_empty() {
        return "No sessions found.\n".to_owned();
    }
    let mut out = String::new();
    for session in sessions {
        let last_state = session.last_turn_state.map_or("none", format_turn_state);
        let _ = writeln!(
            out,
            "- {} | state={last_state} | turns={} | events={} | updated_ms={} | usage: {}",
            session.session_id,
            session.turn_count,
            session.event_count,
            session.updated_at_ms,
            format_token_usage(&session.usage)
        );
        if let Some(title) = &session.title
            && !title.trim().is_empty()
        {
            let _ = writeln!(out, "  title: {title}");
        }
    }
    out
}

/// Formats a loaded session summary returned by `session/load`, including unsettled effects.
#[must_use]
pub fn format_session_loaded(loaded: &SessionLoadResult) -> String {
    let last_state = loaded
        .session
        .last_turn_state
        .map_or("none", format_turn_state);
    let mut out = format!(
        "Loaded session `{}` (state={last_state}, turns={}, events={}, usage: {})\n",
        loaded.session.session_id,
        loaded.session.turn_count,
        loaded.session.event_count,
        format_token_usage(&loaded.session.usage)
    );
    if !loaded.unsettled_effects.is_empty() {
        let _ = writeln!(
            out,
            "Warning: {} unsettled effect(s) detected; run `/reconcile` to reconcile and resume:",
            loaded.unsettled_effects.len()
        );
        for effect in &loaded.unsettled_effects {
            let _ = writeln!(
                out,
                "  - effect={} tool={} state={} class={} scope={}",
                effect.effect_id,
                effect.tool_name,
                format_effect_state(effect.state),
                format_effect_class(effect.declaration.effect_class),
                effect.declaration.resource_scope
            );
        }
    }
    out
}

/// Event renderer for headless `hameo exec` (text mode vs `--json` NDJSON mode).
pub struct ExecRenderer {
    target_turn_id: TurnId,
    json_mode: bool,
    last_assistant_text: Option<String>,
}

impl ExecRenderer {
    /// Creates a renderer tracking events belonging to `target_turn_id`.
    #[must_use]
    pub const fn new(target_turn_id: TurnId, json_mode: bool) -> Self {
        Self {
            target_turn_id,
            json_mode,
            last_assistant_text: None,
        }
    }

    /// Processes one `session/event` notification, returning `Some(ExecTurnOutcome)` once the
    /// tracked turn finishes.
    ///
    /// # Errors
    /// Returns [`CliError::Serialization`] when `--json` serialization fails or
    /// [`CliError::Io`] when writing to `stdout` / `stderr` fails.
    pub fn handle_notification<WOut: Write, WErr: Write>(
        &mut self,
        notif: &WireSessionEventNotification,
        stdout: &mut WOut,
        stderr: &mut WErr,
    ) -> Result<Option<ExecTurnOutcome>, CliError> {
        if self.json_mode {
            let line = serde_json::to_string(notif)
                .map_err(|err| CliError::Serialization(err.to_string()))?;
            writeln!(stdout, "{line}")?;
            stdout.flush()?;

            if let WireSessionEventNotification::Known(known_notif) = notif
                && let KnownSessionEventNotification::Persisted { event, .. } = known_notif.as_ref()
                && let WireSessionEventPayload::Known(known_payload) = &event.payload
                && let KnownSessionEventPayload::TurnEnded {
                    turn_id,
                    final_state,
                    terminal,
                    usage,
                    ..
                } = known_payload.as_ref()
                && turn_id == &self.target_turn_id
            {
                let exit_code = exit_code_for_turn_ended(*final_state, terminal.as_ref());
                let final_text = extract_verified_complete_text(terminal.as_ref());
                return Ok(Some(ExecTurnOutcome {
                    turn_id: turn_id.clone(),
                    final_state: *final_state,
                    exit_code,
                    final_text,
                    usage: *usage,
                }));
            }
            return Ok(None);
        }

        let WireSessionEventNotification::Known(known_notif) = notif else {
            return Ok(None);
        };

        match known_notif.as_ref() {
            KnownSessionEventNotification::StreamDelta { .. } => Ok(None),
            KnownSessionEventNotification::StreamInvalidated {
                turn_id,
                attempt,
                reason,
                ..
            } => {
                if turn_id == &self.target_turn_id {
                    writeln!(
                        stderr,
                        "[retry] draft invalidated (attempt {attempt}): {reason}"
                    )?;
                    stderr.flush()?;
                }
                Ok(None)
            }
            KnownSessionEventNotification::Persisted { event, .. } => {
                let WireSessionEventPayload::Known(known_payload) = &event.payload else {
                    return Ok(None);
                };
                match known_payload.as_ref() {
                    KnownSessionEventPayload::AssistantOutput {
                        turn_id, message, ..
                    } => {
                        if turn_id == &self.target_turn_id {
                            let text = extract_message_text(message);
                            if !text.is_empty() {
                                self.last_assistant_text = Some(text);
                            }
                        }
                        Ok(None)
                    }
                    KnownSessionEventPayload::TurnEnded {
                        turn_id,
                        final_state,
                        reason,
                        terminal,
                        usage,
                        ..
                    } => {
                        if turn_id != &self.target_turn_id {
                            return Ok(None);
                        }
                        let exit_code = exit_code_for_turn_ended(*final_state, terminal.as_ref());
                        let terminal_text = extract_verified_complete_text(terminal.as_ref());
                        let final_text = terminal_text.or_else(|| self.last_assistant_text.take());

                        if exit_code == CliExitCode::Success {
                            if let Some(text) = &final_text {
                                stdout.write_all(text.as_bytes())?;
                                if !text.ends_with('\n') {
                                    stdout.write_all(b"\n")?;
                                }
                                stdout.flush()?;
                            }
                        } else {
                            write_terminal_diagnostic(
                                stderr,
                                *final_state,
                                reason,
                                terminal.as_ref(),
                            )?;
                        }

                        if let Some(u) = usage {
                            writeln!(stderr, "[usage] {}", format_token_usage(u))?;
                        }
                        stderr.flush()?;

                        Ok(Some(ExecTurnOutcome {
                            turn_id: turn_id.clone(),
                            final_state: *final_state,
                            exit_code,
                            final_text,
                            usage: *usage,
                        }))
                    }
                    other => {
                        if !payload_belongs_to_turn(other, &self.target_turn_id) {
                            return Ok(None);
                        }
                        if let Some(line) = format_persisted_progress(other) {
                            writeln!(stderr, "{line}")?;
                            stderr.flush()?;
                        }
                        Ok(None)
                    }
                }
            }
            _ => Ok(None),
        }
    }
}

/// Interactive REPL renderer supporting incremental streaming deltas and draft invalidation.
pub struct ReplTurnRenderer {
    active_turn_id: TurnId,
    streamed_step: Option<hameo_protocol::StepId>,
    streamed_any_in_step: bool,
    streamed_trailing_newline: bool,
    last_assistant_text: Option<String>,
}

impl ReplTurnRenderer {
    /// Creates a streaming renderer for `active_turn_id`.
    #[must_use]
    pub const fn new(active_turn_id: TurnId) -> Self {
        Self {
            active_turn_id,
            streamed_step: None,
            streamed_any_in_step: false,
            streamed_trailing_newline: true,
            last_assistant_text: None,
        }
    }

    /// Emits a newline to `stdout` when incremental streaming stopped mid-line so subsequent
    /// prompts or diagnostics start on a clean line.
    ///
    /// # Errors
    /// Returns [`CliError::Io`] if writing or flushing `stdout` fails.
    pub fn ensure_newline_before_prompt<WOut: Write>(
        &mut self,
        stdout: &mut WOut,
    ) -> Result<(), CliError> {
        if self.streamed_any_in_step && !self.streamed_trailing_newline {
            stdout.write_all(b"\n")?;
            stdout.flush()?;
            self.streamed_trailing_newline = true;
        }
        Ok(())
    }

    /// Processes one `session/event` notification for the active REPL turn.
    ///
    /// # Errors
    /// Returns [`CliError::Io`] if writing or flushing `stdout` / `stderr` fails.
    pub fn handle_notification<WOut: Write, WErr: Write>(
        &mut self,
        notif: &WireSessionEventNotification,
        stdout: &mut WOut,
        stderr: &mut WErr,
    ) -> Result<Option<ExecTurnOutcome>, CliError> {
        let WireSessionEventNotification::Known(known_notif) = notif else {
            return Ok(None);
        };

        match known_notif.as_ref() {
            KnownSessionEventNotification::StreamDelta {
                turn_id,
                step_id,
                delta,
                ..
            } => {
                if turn_id != &self.active_turn_id {
                    return Ok(None);
                }
                if let WireStreamDelta::Known(KnownStreamDelta::Text { delta }) = delta {
                    if self.streamed_step.as_ref() != Some(step_id) {
                        self.ensure_newline_before_prompt(stdout)?;
                        self.streamed_step = Some(step_id.clone());
                        self.streamed_any_in_step = false;
                        self.streamed_trailing_newline = true;
                    }
                    if !delta.is_empty() {
                        stdout.write_all(delta.as_bytes())?;
                        stdout.flush()?;
                        self.streamed_any_in_step = true;
                        self.streamed_trailing_newline = delta.ends_with('\n');
                    }
                }
                Ok(None)
            }
            KnownSessionEventNotification::StreamInvalidated {
                turn_id,
                step_id,
                attempt,
                reason,
                ..
            } => {
                if turn_id != &self.active_turn_id {
                    return Ok(None);
                }
                self.ensure_newline_before_prompt(stdout)?;
                writeln!(
                    stderr,
                    "[stream invalidated] step {step_id} draft discarded before retry attempt {attempt}: {reason}"
                )?;
                stderr.flush()?;
                self.streamed_step = None;
                self.streamed_any_in_step = false;
                self.streamed_trailing_newline = true;
                Ok(None)
            }
            KnownSessionEventNotification::Persisted { event, .. } => {
                let WireSessionEventPayload::Known(known_payload) = &event.payload else {
                    return Ok(None);
                };
                match known_payload.as_ref() {
                    KnownSessionEventPayload::AssistantOutput {
                        turn_id,
                        step_id,
                        message,
                        ..
                    } => {
                        if turn_id != &self.active_turn_id {
                            return Ok(None);
                        }
                        let text = extract_message_text(message);
                        if !text.is_empty() {
                            if self.streamed_step.as_ref() == Some(step_id)
                                && self.streamed_any_in_step
                            {
                                self.ensure_newline_before_prompt(stdout)?;
                            } else {
                                self.ensure_newline_before_prompt(stdout)?;
                                stdout.write_all(text.as_bytes())?;
                                if !text.ends_with('\n') {
                                    stdout.write_all(b"\n")?;
                                }
                                stdout.flush()?;
                            }
                            self.last_assistant_text = Some(text);
                        }
                        Ok(None)
                    }
                    KnownSessionEventPayload::TurnEnded {
                        turn_id,
                        final_state,
                        reason,
                        terminal,
                        usage,
                        ..
                    } => {
                        if turn_id != &self.active_turn_id {
                            return Ok(None);
                        }
                        self.ensure_newline_before_prompt(stdout)?;
                        let exit_code = exit_code_for_turn_ended(*final_state, terminal.as_ref());
                        let terminal_text = extract_verified_complete_text(terminal.as_ref());

                        if let Some(text) = &terminal_text
                            && !self.streamed_any_in_step
                            && self.last_assistant_text.is_none()
                        {
                            stdout.write_all(text.as_bytes())?;
                            if !text.ends_with('\n') {
                                stdout.write_all(b"\n")?;
                            }
                            stdout.flush()?;
                        }

                        if exit_code == CliExitCode::Success {
                            if let Some(u) = usage {
                                writeln!(stderr, "[turn] completed ({})", format_token_usage(u))?;
                            } else {
                                writeln!(stderr, "[turn] completed")?;
                            }
                        } else {
                            write_terminal_diagnostic(
                                stderr,
                                *final_state,
                                reason,
                                terminal.as_ref(),
                            )?;
                            if matches!(terminal, Some(WireTurnTerminal::AwaitingReconcile { .. }))
                                || (*final_state == TurnState::AwaitingReconcile
                                    && terminal.is_none())
                            {
                                writeln!(
                                    stderr,
                                    "[hint] run `/reconcile` to reconcile unsettled effects and resume."
                                )?;
                            }
                            if let Some(u) = usage {
                                writeln!(stderr, "[usage] {}", format_token_usage(u))?;
                            }
                        }
                        stderr.flush()?;

                        let final_text = terminal_text.or_else(|| self.last_assistant_text.take());
                        Ok(Some(ExecTurnOutcome {
                            turn_id: turn_id.clone(),
                            final_state: *final_state,
                            exit_code,
                            final_text,
                            usage: *usage,
                        }))
                    }
                    other => {
                        if !payload_belongs_to_turn(other, &self.active_turn_id) {
                            return Ok(None);
                        }
                        if let Some(line) = format_persisted_progress(other) {
                            self.ensure_newline_before_prompt(stdout)?;
                            writeln!(stderr, "{line}")?;
                            stderr.flush()?;
                        }
                        Ok(None)
                    }
                }
            }
            _ => Ok(None),
        }
    }
}

fn extract_verified_complete_text(terminal: Option<&WireTurnTerminal>) -> Option<String> {
    let Some(WireTurnTerminal::VerifiedComplete { message: Some(msg) }) = terminal else {
        return None;
    };
    let text = extract_message_text(msg);
    if text.is_empty() { None } else { Some(text) }
}

fn write_terminal_diagnostic<WErr: Write>(
    stderr: &mut WErr,
    final_state: TurnState,
    reason: &str,
    terminal: Option<&WireTurnTerminal>,
) -> std::io::Result<()> {
    match terminal {
        Some(WireTurnTerminal::VerifiedComplete { .. }) => {
            writeln!(stderr, "[turn] completed")
        }
        Some(WireTurnTerminal::VerificationFailed { summary, findings }) => {
            writeln!(stderr, "[verify failed] {summary}")?;
            for finding in findings {
                writeln!(
                    stderr,
                    "  - {} [{}]: {}",
                    finding.verifier_id,
                    format_verification_verdict(finding.verdict),
                    finding.message
                )?;
            }
            Ok(())
        }
        Some(WireTurnTerminal::AwaitingReconcile {
            unsettled_effect_ids,
        }) => {
            let ids: Vec<String> = unsettled_effect_ids
                .iter()
                .map(ToString::to_string)
                .collect();
            writeln!(
                stderr,
                "[turn] awaiting_reconcile ({} unsettled effect(s)): {}",
                ids.len(),
                ids.join(", ")
            )
        }
        Some(WireTurnTerminal::MaxStepsReached { steps_executed }) => {
            writeln!(stderr, "[turn] max_steps_reached ({steps_executed} steps)")
        }
        Some(WireTurnTerminal::Interrupted { reason }) => {
            writeln!(stderr, "[turn] interrupted: {reason}")
        }
        Some(WireTurnTerminal::Failed { reason, error }) => match error {
            Some(err_data) => {
                writeln!(stderr, "[turn] failed ({:?}): {reason}", err_data.code)
            }
            None => writeln!(stderr, "[turn] failed: {reason}"),
        },
        None => writeln!(
            stderr,
            "[turn] ended ({}): {reason}",
            format_turn_state(final_state)
        ),
    }
}

const fn format_verification_verdict(verdict: VerificationVerdict) -> &'static str {
    match verdict {
        VerificationVerdict::Passed => "passed",
        VerificationVerdict::Failed => "failed",
        VerificationVerdict::Inconclusive => "inconclusive",
        VerificationVerdict::Blocked => "blocked",
    }
}

fn payload_belongs_to_turn(payload: &KnownSessionEventPayload, target: &TurnId) -> bool {
    match payload {
        KnownSessionEventPayload::TurnStarted { turn_id }
        | KnownSessionEventPayload::TurnStateChanged { turn_id, .. }
        | KnownSessionEventPayload::TurnEnded { turn_id, .. }
        | KnownSessionEventPayload::StepStarted { turn_id, .. }
        | KnownSessionEventPayload::StepEnded { turn_id, .. }
        | KnownSessionEventPayload::ModelRequestDispatched { turn_id, .. }
        | KnownSessionEventPayload::AssistantOutput { turn_id, .. }
        | KnownSessionEventPayload::ToolCalled { turn_id, .. }
        | KnownSessionEventPayload::ToolSettled { turn_id, .. }
        | KnownSessionEventPayload::EffectPrepared { turn_id, .. }
        | KnownSessionEventPayload::EffectTransitioned { turn_id, .. }
        | KnownSessionEventPayload::VerificationRecorded { turn_id, .. }
        | KnownSessionEventPayload::VerificationFeedback { turn_id, .. }
        | KnownSessionEventPayload::ToolsActivated { turn_id, .. }
        | KnownSessionEventPayload::ApprovalRequested { turn_id, .. }
        | KnownSessionEventPayload::ApprovalDecided { turn_id, .. }
        | KnownSessionEventPayload::ProviderRetry { turn_id, .. } => turn_id == target,
        KnownSessionEventPayload::UserInput { turn_id, .. }
        | KnownSessionEventPayload::ReasoningEffortChanged { turn_id, .. }
        | KnownSessionEventPayload::ContextCompacted { turn_id, .. } => {
            turn_id.as_ref().is_none_or(|id| id == target)
        }
        KnownSessionEventPayload::SessionCreated { .. }
        | KnownSessionEventPayload::AuditNote { .. }
        | KnownSessionEventPayload::InstructionLoaded { .. } => false,
        _ => false,
    }
}

fn truncate_single_line(raw: &str, max_chars: usize) -> String {
    let normalized = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut end_byte = normalized.len();
    for (count, (idx, _)) in normalized.char_indices().enumerate() {
        if count == max_chars {
            end_byte = idx;
            break;
        }
    }
    if end_byte < normalized.len() {
        format!("{}...", &normalized[..end_byte])
    } else {
        normalized
    }
}

#[cfg(test)]
mod tests {
    use hameo_protocol::EffectId;
    use hameo_protocol::EventSeq;
    use hameo_protocol::SessionId;
    use hameo_protocol::StepId;
    use hameo_protocol::ToolCallId;
    use hameo_protocol::TurnId;
    use hameo_protocol::TurnState;
    use hameo_protocol::wire::v1::KnownSessionEventNotification;
    use hameo_protocol::wire::v1::KnownSessionEventPayload;
    use hameo_protocol::wire::v1::KnownStreamDelta;
    use hameo_protocol::wire::v1::WireContentPart;
    use hameo_protocol::wire::v1::WireFinishReason;
    use hameo_protocol::wire::v1::WireMessage;
    use hameo_protocol::wire::v1::WireRole;
    use hameo_protocol::wire::v1::WireSessionEvent;
    use hameo_protocol::wire::v1::WireSessionEventNotification;
    use hameo_protocol::wire::v1::WireSessionEventPayload;
    use hameo_protocol::wire::v1::WireTokenUsage;
    use hameo_protocol::wire::v1::WireTurnTerminal;
    use hameo_protocol::wire::v1::WireVisibilityScope;
    use serde_json::Map;
    use serde_json::json;

    use super::ExecRenderer;
    use super::ReplTurnRenderer;
    use crate::error::CliExitCode;

    fn persisted_notif(
        session_id: &SessionId,
        seq: u64,
        payload: WireSessionEventPayload,
    ) -> WireSessionEventNotification {
        WireSessionEventNotification::from(KnownSessionEventNotification::Persisted {
            session_id: session_id.clone(),
            event: WireSessionEvent {
                seq: EventSeq::new(seq),
                timestamp_ms: 100,
                schema_version: 1,
                visibility: WireVisibilityScope::ModelEligible,
                ignorable: false,
                payload,
            },
        })
    }

    #[test]
    fn exec_text_mode_isolates_final_answer_and_ignores_unknown_p6() {
        let session_id = SessionId::generate();
        let turn_id = TurnId::generate();
        let step_id = StepId::generate();
        let call_id = ToolCallId::generate();

        let mut renderer = ExecRenderer::new(turn_id.clone(), false);
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        // Unknown notification & delta should be silently tolerated (P6).
        let mut unknown_map = Map::new();
        unknown_map.insert("detail".to_owned(), json!("future"));
        assert_eq!(
            renderer
                .handle_notification(
                    &WireSessionEventNotification::Unknown {
                        kind: "future_kind".to_owned(),
                        payload: unknown_map,
                    },
                    &mut stdout,
                    &mut stderr,
                )
                .expect("unknown notif"),
            None
        );

        let delta =
            WireSessionEventNotification::from(KnownSessionEventNotification::StreamDelta {
                session_id: session_id.clone(),
                turn_id: turn_id.clone(),
                step_id: step_id.clone(),
                delta: KnownStreamDelta::Text {
                    delta: "draft chunk that gets invalidated".to_owned(),
                }
                .into(),
            });
        assert_eq!(
            renderer
                .handle_notification(&delta, &mut stdout, &mut stderr)
                .expect("delta"),
            None
        );
        assert!(stdout.is_empty(), "exec text mode must not stream deltas");

        let inv =
            WireSessionEventNotification::from(KnownSessionEventNotification::StreamInvalidated {
                session_id: session_id.clone(),
                turn_id: turn_id.clone(),
                step_id: step_id.clone(),
                attempt: 1,
                reason: "429".to_owned(),
            });
        renderer
            .handle_notification(&inv, &mut stdout, &mut stderr)
            .expect("invalidated");

        let tool_call = persisted_notif(
            &session_id,
            1,
            KnownSessionEventPayload::ToolCalled {
                turn_id: turn_id.clone(),
                step_id: step_id.clone(),
                call_id,
                name: "read_file".to_owned(),
                arguments_json: "{}".to_owned(),
            }
            .into(),
        );
        renderer
            .handle_notification(&tool_call, &mut stdout, &mut stderr)
            .expect("tool call");
        assert!(stdout.is_empty());

        let assistant = persisted_notif(
            &session_id,
            2,
            KnownSessionEventPayload::AssistantOutput {
                turn_id: turn_id.clone(),
                step_id,
                message: WireMessage {
                    role: WireRole::Assistant,
                    parts: vec![WireContentPart::Text {
                        text: "fallback answer".to_owned(),
                    }],
                },
                reasoning: None,
                refusal: None,
                provider_response_id: None,
                usage: None,
                finish_reason: WireFinishReason::Stop,
            }
            .into(),
        );
        renderer
            .handle_notification(&assistant, &mut stdout, &mut stderr)
            .expect("assistant");
        assert!(stdout.is_empty());

        let ended = persisted_notif(
            &session_id,
            3,
            KnownSessionEventPayload::TurnEnded {
                turn_id,
                final_state: TurnState::VerifiedComplete,
                reason: "done".to_owned(),
                terminal: Some(WireTurnTerminal::VerifiedComplete {
                    message: Some(WireMessage {
                        role: WireRole::Assistant,
                        parts: vec![WireContentPart::Text {
                            text: "authoritative final".to_owned(),
                        }],
                    }),
                }),
                steps_executed: Some(1),
                verification_attempts: Some(1),
                usage: Some(WireTokenUsage {
                    input_tokens: 10,
                    output_tokens: 5,
                    cached_input_tokens: None,
                }),
            }
            .into(),
        );
        let outcome = renderer
            .handle_notification(&ended, &mut stdout, &mut stderr)
            .expect("turn ended")
            .expect("outcome");
        assert_eq!(outcome.exit_code, CliExitCode::Success);
        assert_eq!(String::from_utf8_lossy(&stdout), "authoritative final\n");
        let err_text = String::from_utf8_lossy(&stderr);
        assert!(err_text.contains("[retry] draft invalidated"));
        assert!(err_text.contains("[tool] read_file"));
        assert!(err_text.contains("[usage] in=10, out=5, total=15"));
    }

    #[test]
    fn repl_renderer_streams_handles_invalidation_and_advises_reconcile() {
        let session_id = SessionId::generate();
        let turn_id = TurnId::generate();
        let step1 = StepId::generate();
        let step2 = StepId::generate();

        let mut renderer = ReplTurnRenderer::new(turn_id.clone());
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();

        let delta1 =
            WireSessionEventNotification::from(KnownSessionEventNotification::StreamDelta {
                session_id: session_id.clone(),
                turn_id: turn_id.clone(),
                step_id: step1.clone(),
                delta: KnownStreamDelta::Text {
                    delta: "partial".to_owned(),
                }
                .into(),
            });
        renderer
            .handle_notification(&delta1, &mut stdout, &mut stderr)
            .expect("delta1");
        assert_eq!(String::from_utf8_lossy(&stdout), "partial");

        let inv =
            WireSessionEventNotification::from(KnownSessionEventNotification::StreamInvalidated {
                session_id: session_id.clone(),
                turn_id: turn_id.clone(),
                step_id: step1,
                attempt: 1,
                reason: "503".to_owned(),
            });
        renderer
            .handle_notification(&inv, &mut stdout, &mut stderr)
            .expect("inv");
        assert_eq!(String::from_utf8_lossy(&stdout), "partial\n");
        assert!(String::from_utf8_lossy(&stderr).contains("[stream invalidated]"));

        let delta2 =
            WireSessionEventNotification::from(KnownSessionEventNotification::StreamDelta {
                session_id: session_id.clone(),
                turn_id: turn_id.clone(),
                step_id: step2,
                delta: KnownStreamDelta::Text {
                    delta: "recovered".to_owned(),
                }
                .into(),
            });
        renderer
            .handle_notification(&delta2, &mut stdout, &mut stderr)
            .expect("delta2");

        let ended = persisted_notif(
            &session_id,
            10,
            KnownSessionEventPayload::TurnEnded {
                turn_id,
                final_state: TurnState::AwaitingReconcile,
                reason: "paused".to_owned(),
                terminal: Some(WireTurnTerminal::AwaitingReconcile {
                    unsettled_effect_ids: vec![EffectId::generate()],
                }),
                steps_executed: Some(1),
                verification_attempts: None,
                usage: None,
            }
            .into(),
        );
        let outcome = renderer
            .handle_notification(&ended, &mut stdout, &mut stderr)
            .expect("ended")
            .expect("outcome");
        assert_eq!(outcome.exit_code, CliExitCode::AwaitingReconcile);
        assert_eq!(String::from_utf8_lossy(&stdout), "partial\nrecovered\n");
        assert!(String::from_utf8_lossy(&stderr).contains("/reconcile"));
    }
}
