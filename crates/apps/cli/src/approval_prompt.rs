//! Interactive and fail-closed approval / input prompts, stdin reader, and signal listeners.

use std::fmt::Write as _;
use std::io::BufRead as _;

use hameo_protocol::RpcId;
use hameo_protocol::wire::v1::ApprovalRequestParams;
use hameo_protocol::wire::v1::InputRequestParams;
use hameo_protocol::wire::v1::InputRequestResult;
use hameo_protocol::wire::v1::WireApprovalDecision;
use hameo_protocol::wire::v1::WireApprovalScope;
use tokio::sync::mpsc;

use crate::render::format_effect_class;

/// Event emitted by the dedicated blocking `stdin` line reader thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StdinEvent {
    Line(String),
    Eof,
}

/// OS termination or interrupt signal captured by the CLI event loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InterruptSignal {
    SigInt,
    SigTerm,
}

/// Spawns a dedicated blocking OS thread reading `stdin` line-by-line so async tasks
/// never remain parked in `tokio::io::stdin()` during shutdown.
#[must_use]
pub fn spawn_stdin_reader() -> mpsc::UnboundedReceiver<StdinEvent> {
    let (tx, rx) = mpsc::unbounded_channel();
    let spawn_res = std::thread::Builder::new()
        .name("hameo-stdin".to_owned())
        .spawn({
            let tx = tx.clone();
            move || {
                let stdin = std::io::stdin();
                let mut guard = stdin.lock();
                let mut line = String::new();
                loop {
                    line.clear();
                    match guard.read_line(&mut line) {
                        Ok(0) | Err(_) => {
                            let _ = tx.send(StdinEvent::Eof);
                            break;
                        }
                        Ok(_) => {
                            while line.ends_with(['\n', '\r']) {
                                line.pop();
                            }
                            if tx
                                .send(StdinEvent::Line(std::mem::take(&mut line)))
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
            }
        });
    if spawn_res.is_err() {
        let _ = tx.send(StdinEvent::Eof);
    }
    rx
}

/// Spawns an async signal listener forwarding `SIGINT` (Ctrl-C) and Unix `SIGTERM`.
#[must_use]
pub fn spawn_signal_listener() -> mpsc::UnboundedReceiver<InterruptSignal> {
    let (tx, rx) = mpsc::unbounded_channel();
    #[cfg(unix)]
    {
        use tokio::signal::unix::SignalKind;
        use tokio::signal::unix::signal;

        let sigint = signal(SignalKind::interrupt());
        let sigterm = signal(SignalKind::terminate());
        tokio::spawn(async move {
            match (sigint, sigterm) {
                (Ok(mut int_stream), Ok(mut term_stream)) => loop {
                    tokio::select! {
                        sig = int_stream.recv() => {
                            if sig.is_none() || tx.send(InterruptSignal::SigInt).is_err() {
                                break;
                            }
                        }
                        sig = term_stream.recv() => {
                            if sig.is_none() || tx.send(InterruptSignal::SigTerm).is_err() {
                                break;
                            }
                        }
                    }
                },
                _ => {
                    while tokio::signal::ctrl_c().await.is_ok() {
                        if tx.send(InterruptSignal::SigInt).is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }
    #[cfg(not(unix))]
    {
        tokio::spawn(async move {
            while tokio::signal::ctrl_c().await.is_ok() {
                if tx.send(InterruptSignal::SigInt).is_err() {
                    break;
                }
            }
        });
    }
    rx
}

/// Policy determining whether server-initiated `approval/request` and `input/request`
/// prompts may interact with the user or must fail closed immediately.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalPromptPolicy {
    pub interactive: bool,
    pub non_interactive_reason: String,
}

impl ApprovalPromptPolicy {
    /// Computes the fail-closed approval policy for `hameo exec`.
    #[must_use]
    pub fn for_exec(
        stdin_is_tty: bool,
        stderr_is_tty: bool,
        json_mode: bool,
        prompt_from_stdin: bool,
    ) -> Self {
        if json_mode {
            return Self::non_interactive("approval prompts disabled in `--json` mode");
        }
        if prompt_from_stdin {
            return Self::non_interactive(
                "approval prompts disabled when reading prompt from stdin",
            );
        }
        if !stdin_is_tty || !stderr_is_tty {
            return Self::non_interactive(
                "approval prompts disabled without an interactive terminal (TTY)",
            );
        }
        Self::interactive()
    }

    /// Computes the fail-closed approval policy for interactive REPL mode.
    #[must_use]
    pub fn for_repl(stdin_is_tty: bool, stderr_is_tty: bool) -> Self {
        if !stdin_is_tty || !stderr_is_tty {
            return Self::non_interactive(
                "approval prompts disabled without an interactive terminal (TTY)",
            );
        }
        Self::interactive()
    }

    /// Constructs an interactive prompt policy.
    #[must_use]
    pub fn interactive() -> Self {
        Self {
            interactive: true,
            non_interactive_reason: String::new(),
        }
    }

    /// Constructs a fail-closed non-interactive policy explaining why requests are denied.
    #[must_use]
    pub fn non_interactive(reason: impl Into<String>) -> Self {
        Self {
            interactive: false,
            non_interactive_reason: reason.into(),
        }
    }
}

/// Constructs a fail-closed [`WireApprovalDecision::Deny`] with an explanatory reason.
#[must_use]
pub fn fail_closed_deny(reason: impl Into<String>) -> WireApprovalDecision {
    WireApprovalDecision::Deny {
        reason: Some(reason.into()),
    }
}

/// Constructs a fail-closed [`InputRequestResult::Cancelled`] with an explanatory reason.
#[must_use]
pub fn fail_closed_cancel(reason: impl Into<String>) -> InputRequestResult {
    InputRequestResult::Cancelled {
        reason: Some(reason.into()),
    }
}

/// Formats an `approval/request` prompt suitable for printing to `stderr`.
#[must_use]
pub fn format_approval_prompt(params: &ApprovalRequestParams) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "[approval required] tool: `{}`", params.tool_name);
    let _ = writeln!(
        out,
        "  effect: {} | scope: {} | idempotency_key_required: {}",
        format_effect_class(params.effect.effect_class),
        params.effect.resource_scope,
        params.effect.requires_idempotency_key
    );
    let _ = writeln!(out, "  summary: {}", params.summary);
    if let Some(scope) = &params.suggested_scope {
        let _ = writeln!(out, "  suggested_scope: {}", format_scope_inline(scope));
    }
    if let Some(timeout_ms) = params.timeout_ms {
        let _ = writeln!(out, "  timeout_ms: {timeout_ms}");
    }
    out.push_str("Allow? [o]nce / [s]ession / [c]scope / [d]eny (default: deny): ");
    out
}

/// Formats an `input/request` prompt suitable for printing to `stderr`.
#[must_use]
pub fn format_input_prompt(params: &InputRequestParams) -> String {
    let mut out = String::new();
    if params.sensitive {
        let _ = writeln!(out, "[input required (sensitive)] {}", params.prompt);
    } else {
        let _ = writeln!(out, "[input required] {}", params.prompt);
    }
    if !params.choices.is_empty() {
        for (idx, choice) in params.choices.iter().enumerate() {
            let _ = writeln!(out, "  {}. {choice}", idx + 1);
        }
        let _ = writeln!(out, "Enter choice number/value (or `/cancel` to cancel):");
    } else {
        let _ = writeln!(out, "Enter value (empty or `/cancel` cancels):");
    }
    if let Some(timeout_ms) = params.timeout_ms {
        let _ = writeln!(out, "  timeout_ms: {timeout_ms}");
    }
    out.push_str("input> ");
    out
}

/// Result of feeding one user input line into a multi-step prompt state machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptInputOutcome<T> {
    Continue(String),
    Resolved(T),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ApprovalPromptStep {
    ChoosingAction,
    ChoosingScope,
}

/// Non-blocking state machine driving one `approval/request` interaction across `[o]nce`,
/// `[s]ession`, `[c]scope`, and `[d]eny` (defaulting fail-closed to deny).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingApprovalPrompt {
    id: RpcId,
    params: ApprovalRequestParams,
    step: ApprovalPromptStep,
}

impl PendingApprovalPrompt {
    /// Initializes a pending approval prompt for `id` and `params`.
    #[must_use]
    pub const fn new(id: RpcId, params: ApprovalRequestParams) -> Self {
        Self {
            id,
            params,
            step: ApprovalPromptStep::ChoosingAction,
        }
    }

    /// Returns the JSON-RPC request ID to reply to.
    #[must_use]
    pub const fn id(&self) -> &RpcId {
        &self.id
    }

    /// Returns the server-supplied approval request metadata.
    #[must_use]
    pub const fn params(&self) -> &ApprovalRequestParams {
        &self.params
    }

    /// Renders the initial approval prompt text.
    #[must_use]
    pub fn initial_prompt(&self) -> String {
        format_approval_prompt(&self.params)
    }

    /// Consumes one input line and either asks a follow-up question (`Continue`) or yields
    /// the final fail-closed [`WireApprovalDecision`] (`Resolved`).
    pub fn handle_line(&mut self, line: &str) -> PromptInputOutcome<WireApprovalDecision> {
        match self.step {
            ApprovalPromptStep::ChoosingAction => self.handle_action_line(line),
            ApprovalPromptStep::ChoosingScope => {
                PromptInputOutcome::Resolved(parse_scope_spec(&self.params, line))
            }
        }
    }

    fn handle_action_line(&mut self, line: &str) -> PromptInputOutcome<WireApprovalDecision> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return PromptInputOutcome::Resolved(fail_closed_deny(
                "empty approval response (fail-closed)",
            ));
        }

        let lower = trimmed.to_ascii_lowercase();
        match lower.as_str() {
            "o" | "once" | "allow_once" => {
                PromptInputOutcome::Resolved(WireApprovalDecision::AllowOnce)
            }
            "s" | "session" | "allow_session" => {
                PromptInputOutcome::Resolved(WireApprovalDecision::AllowSession)
            }
            "d" | "deny" | "n" | "no" => {
                PromptInputOutcome::Resolved(fail_closed_deny("denied by user"))
            }
            "c" | "scope" | "allow_scope" => {
                self.step = ApprovalPromptStep::ChoosingScope;
                PromptInputOutcome::Continue(self.scope_follow_up_prompt())
            }
            _ => {
                if let Some((head, tail)) = trimmed.split_once(char::is_whitespace) {
                    let head_lower = head.to_ascii_lowercase();
                    let spec = tail.trim();
                    if matches!(head_lower.as_str(), "c" | "scope" | "allow_scope")
                        && !spec.is_empty()
                    {
                        return PromptInputOutcome::Resolved(parse_scope_spec(&self.params, spec));
                    }
                }
                PromptInputOutcome::Resolved(fail_closed_deny(
                    "unrecognized approval choice (fail-closed)",
                ))
            }
        }
    }

    fn scope_follow_up_prompt(&self) -> String {
        match &self.params.suggested_scope {
            Some(suggested) => format!(
                "Scope for `{}` (Enter/`y` accepts {}; or `path:<prefix>`, `cmd:<prefix>`, `cancel`): ",
                self.params.tool_name,
                format_scope_inline(suggested)
            ),
            None => format!(
                "Scope for `{}` (`path:<prefix>`, `cmd:<prefix>`, or `cancel`): ",
                self.params.tool_name
            ),
        }
    }
}

/// Non-blocking state machine resolving one `input/request` interaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingInputPrompt {
    id: RpcId,
    params: InputRequestParams,
}

impl PendingInputPrompt {
    /// Initializes a pending input prompt for `id` and `params`.
    #[must_use]
    pub const fn new(id: RpcId, params: InputRequestParams) -> Self {
        Self { id, params }
    }

    /// Returns the JSON-RPC request ID to reply to.
    #[must_use]
    pub const fn id(&self) -> &RpcId {
        &self.id
    }

    /// Returns the server-supplied input request parameters.
    #[must_use]
    pub const fn params(&self) -> &InputRequestParams {
        &self.params
    }

    /// Renders the interactive prompt text.
    #[must_use]
    pub fn initial_prompt(&self) -> String {
        format_input_prompt(&self.params)
    }

    /// Resolves the input request from one user line, failing closed on empty, invalid, or
    /// cancelled responses without echoing user input.
    #[must_use]
    pub fn handle_line(&self, line: &str) -> InputRequestResult {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("/cancel") {
            return fail_closed_cancel("input cancelled by user");
        }
        if !self.params.choices.is_empty() {
            if let Ok(one_based) = trimmed.parse::<usize>()
                && one_based >= 1
                && let Some(choice) = self.params.choices.get(one_based - 1)
            {
                return InputRequestResult::Submitted {
                    value: choice.clone(),
                };
            }
            if let Some(choice) = self.params.choices.iter().find(|c| c.as_str() == trimmed) {
                return InputRequestResult::Submitted {
                    value: choice.clone(),
                };
            }
            return fail_closed_cancel("invalid choice selection (fail-closed)");
        }
        InputRequestResult::Submitted {
            value: trimmed.to_owned(),
        }
    }
}

fn parse_scope_spec(params: &ApprovalRequestParams, raw: &str) -> WireApprovalDecision {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if matches!(lower.as_str(), "cancel" | "d" | "deny") {
        return fail_closed_deny("scope approval cancelled by user");
    }
    if trimmed.is_empty() || lower == "y" || lower == "yes" {
        return match &params.suggested_scope {
            Some(suggested) => WireApprovalDecision::AllowScope {
                scope: suggested.clone(),
            },
            None => fail_closed_deny(
                "no suggested scope available; specify `path:<prefix>` or `cmd:<prefix>`",
            ),
        };
    }

    if let Some((key, value)) = trimmed.split_once(':') {
        let key_lower = key.trim().to_ascii_lowercase();
        let val = value.trim();
        if matches!(key_lower.as_str(), "path" | "path_prefix") {
            if val.is_empty() {
                return fail_closed_deny("empty path_prefix in scope approval (fail-closed)");
            }
            return WireApprovalDecision::AllowScope {
                scope: WireApprovalScope {
                    tool_name: params.tool_name.clone(),
                    path_prefix: Some(val.to_owned()),
                    command_prefix: None,
                },
            };
        }
        if matches!(key_lower.as_str(), "cmd" | "command" | "command_prefix") {
            if val.is_empty() {
                return fail_closed_deny("empty command_prefix in scope approval (fail-closed)");
            }
            return WireApprovalDecision::AllowScope {
                scope: WireApprovalScope {
                    tool_name: params.tool_name.clone(),
                    path_prefix: None,
                    command_prefix: Some(val.to_owned()),
                },
            };
        }
    }

    match &params.suggested_scope {
        Some(suggested)
            if suggested.command_prefix.is_some() && suggested.path_prefix.is_none() =>
        {
            WireApprovalDecision::AllowScope {
                scope: WireApprovalScope {
                    tool_name: params.tool_name.clone(),
                    path_prefix: None,
                    command_prefix: Some(trimmed.to_owned()),
                },
            }
        }
        Some(suggested) if suggested.path_prefix.is_some() => WireApprovalDecision::AllowScope {
            scope: WireApprovalScope {
                tool_name: params.tool_name.clone(),
                path_prefix: Some(trimmed.to_owned()),
                command_prefix: None,
            },
        },
        _ => fail_closed_deny(
            "unrecognized scope specification; expected `path:<prefix>` or `cmd:<prefix>`",
        ),
    }
}

fn format_scope_inline(scope: &WireApprovalScope) -> String {
    let mut parts = vec![format!("tool={}", scope.tool_name)];
    if let Some(path) = &scope.path_prefix {
        parts.push(format!("path_prefix={path}"));
    }
    if let Some(cmd) = &scope.command_prefix {
        parts.push(format!("command_prefix={cmd}"));
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use hameo_protocol::EffectClass;
    use hameo_protocol::EffectDeclaration;
    use hameo_protocol::RpcId;
    use hameo_protocol::SessionId;
    use hameo_protocol::StepId;
    use hameo_protocol::ToolCallId;
    use hameo_protocol::TurnId;
    use hameo_protocol::wire::v1::ApprovalRequestParams;
    use hameo_protocol::wire::v1::InputRequestParams;
    use hameo_protocol::wire::v1::InputRequestResult;
    use hameo_protocol::wire::v1::WireApprovalDecision;
    use hameo_protocol::wire::v1::WireApprovalScope;

    use super::ApprovalPromptPolicy;
    use super::PendingApprovalPrompt;
    use super::PendingInputPrompt;
    use super::PromptInputOutcome;

    fn sample_approval(suggested: Option<WireApprovalScope>) -> ApprovalRequestParams {
        ApprovalRequestParams {
            session_id: SessionId::generate(),
            turn_id: TurnId::generate(),
            step_id: StepId::generate(),
            call_id: ToolCallId::generate(),
            tool_name: "write_file".to_owned(),
            summary: "write src/lib.rs".to_owned(),
            effect: EffectDeclaration {
                effect_class: EffectClass::IdempotentWrite,
                resource_scope: "workspace".to_owned(),
                requires_idempotency_key: false,
            },
            suggested_scope: suggested,
            timeout_ms: Some(30_000),
        }
    }

    #[test]
    fn policy_enforces_non_tty_json_and_piped_stdin_fail_closed() {
        assert!(ApprovalPromptPolicy::for_exec(true, true, false, false).interactive);
        assert!(!ApprovalPromptPolicy::for_exec(false, true, false, false).interactive);
        assert!(!ApprovalPromptPolicy::for_exec(true, false, false, false).interactive);
        assert!(!ApprovalPromptPolicy::for_exec(true, true, true, false).interactive);
        assert!(!ApprovalPromptPolicy::for_exec(true, true, false, true).interactive);

        assert!(ApprovalPromptPolicy::for_repl(true, true).interactive);
        assert!(!ApprovalPromptPolicy::for_repl(false, true).interactive);
        assert!(!ApprovalPromptPolicy::for_repl(true, false).interactive);
    }

    #[test]
    fn approval_prompt_covers_all_four_decisions_and_fail_closed_defaults() {
        let suggested = WireApprovalScope {
            tool_name: "write_file".to_owned(),
            path_prefix: Some("src/".to_owned()),
            command_prefix: None,
        };

        let mut p_once = PendingApprovalPrompt::new(RpcId::Number(1), sample_approval(None));
        assert_eq!(
            p_once.handle_line("o"),
            PromptInputOutcome::Resolved(WireApprovalDecision::AllowOnce)
        );

        let mut p_session = PendingApprovalPrompt::new(RpcId::Number(2), sample_approval(None));
        assert_eq!(
            p_session.handle_line("session"),
            PromptInputOutcome::Resolved(WireApprovalDecision::AllowSession)
        );

        let mut p_scope_accept =
            PendingApprovalPrompt::new(RpcId::Number(3), sample_approval(Some(suggested.clone())));
        assert!(matches!(
            p_scope_accept.handle_line("c"),
            PromptInputOutcome::Continue(_)
        ));
        assert_eq!(
            p_scope_accept.handle_line(""),
            PromptInputOutcome::Resolved(WireApprovalDecision::AllowScope { scope: suggested })
        );

        let mut p_scope_custom =
            PendingApprovalPrompt::new(RpcId::Number(4), sample_approval(None));
        assert!(matches!(
            p_scope_custom.handle_line("c"),
            PromptInputOutcome::Continue(_)
        ));
        assert_eq!(
            p_scope_custom.handle_line("path:crates/"),
            PromptInputOutcome::Resolved(WireApprovalDecision::AllowScope {
                scope: WireApprovalScope {
                    tool_name: "write_file".to_owned(),
                    path_prefix: Some("crates/".to_owned()),
                    command_prefix: None,
                }
            })
        );

        let mut p_scope_shorthand =
            PendingApprovalPrompt::new(RpcId::Number(5), sample_approval(None));
        assert_eq!(
            p_scope_shorthand.handle_line("c cmd:cargo test"),
            PromptInputOutcome::Resolved(WireApprovalDecision::AllowScope {
                scope: WireApprovalScope {
                    tool_name: "write_file".to_owned(),
                    path_prefix: None,
                    command_prefix: Some("cargo test".to_owned()),
                }
            })
        );

        let mut p_empty = PendingApprovalPrompt::new(RpcId::Number(6), sample_approval(None));
        assert!(matches!(
            p_empty.handle_line(""),
            PromptInputOutcome::Resolved(WireApprovalDecision::Deny { .. })
        ));

        let mut p_invalid = PendingApprovalPrompt::new(RpcId::Number(7), sample_approval(None));
        assert!(matches!(
            p_invalid.handle_line("maybe"),
            PromptInputOutcome::Resolved(WireApprovalDecision::Deny { .. })
        ));

        let mut p_cancel_scope =
            PendingApprovalPrompt::new(RpcId::Number(8), sample_approval(None));
        let _ = p_cancel_scope.handle_line("c");
        assert!(matches!(
            p_cancel_scope.handle_line("cancel"),
            PromptInputOutcome::Resolved(WireApprovalDecision::Deny { .. })
        ));
    }

    #[test]
    fn input_prompt_supports_choices_free_text_and_fail_closed_cancel() {
        let with_choices = PendingInputPrompt::new(
            RpcId::Number(1),
            InputRequestParams {
                session_id: SessionId::generate(),
                turn_id: TurnId::generate(),
                step_id: None,
                request_id: "r1".to_owned(),
                prompt: "Pick env".to_owned(),
                choices: vec!["staging".to_owned(), "prod".to_owned()],
                sensitive: false,
                timeout_ms: None,
            },
        );
        assert_eq!(
            with_choices.handle_line("2"),
            InputRequestResult::Submitted {
                value: "prod".to_owned()
            }
        );
        assert_eq!(
            with_choices.handle_line("staging"),
            InputRequestResult::Submitted {
                value: "staging".to_owned()
            }
        );
        assert!(matches!(
            with_choices.handle_line("3"),
            InputRequestResult::Cancelled { .. }
        ));
        assert!(matches!(
            with_choices.handle_line(""),
            InputRequestResult::Cancelled { .. }
        ));

        let sensitive = PendingInputPrompt::new(
            RpcId::Number(2),
            InputRequestParams {
                session_id: SessionId::generate(),
                turn_id: TurnId::generate(),
                step_id: None,
                request_id: "r2".to_owned(),
                prompt: "Enter OTP".to_owned(),
                choices: Vec::new(),
                sensitive: true,
                timeout_ms: None,
            },
        );
        assert!(sensitive.initial_prompt().contains("(sensitive)"));
        assert_eq!(
            sensitive.handle_line("123456"),
            InputRequestResult::Submitted {
                value: "123456".to_owned()
            }
        );
        assert!(matches!(
            sensitive.handle_line("/cancel"),
            InputRequestResult::Cancelled { .. }
        ));
    }
}
