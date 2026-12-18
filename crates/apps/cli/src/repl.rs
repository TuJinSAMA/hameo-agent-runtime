//! Interactive line-mode REPL driver implementing Gate C4.

use std::collections::VecDeque;
use std::io::IsTerminal as _;
use std::io::Write;

use hameo_protocol::JSON_RPC_METHOD_NOT_FOUND;
use hameo_protocol::SessionId;
use hameo_protocol::TurnId;
use hameo_protocol::wire::v1::InitializeResult;
use hameo_protocol::wire::v1::SessionCreateParams;
use hameo_protocol::wire::v1::SessionLoadParams;
use hameo_protocol::wire::v1::TurnInterruptParams;
use hameo_protocol::wire::v1::TurnStartParams;
use hameo_protocol::wire::v1::TurnSteerParams;
use hameo_protocol::wire::v1::WireContentPart;
use tokio::sync::mpsc;

use crate::approval_prompt::ApprovalPromptPolicy;
use crate::approval_prompt::InterruptSignal;
use crate::approval_prompt::PendingApprovalPrompt;
use crate::approval_prompt::PendingInputPrompt;
use crate::approval_prompt::PromptInputOutcome;
use crate::approval_prompt::StdinEvent;
use crate::approval_prompt::fail_closed_cancel;
use crate::approval_prompt::fail_closed_deny;
use crate::approval_prompt::spawn_signal_listener;
use crate::approval_prompt::spawn_stdin_reader;
use crate::cli::ReplSpec;
use crate::cli::approval_mode_as_str;
use crate::commands::CommandOutcome;
use crate::commands::ReplSessionState;
use crate::commands::execute_repl_command;
use crate::commands::parse_repl_command;
use crate::error::CliError;
use crate::error::CliExitCode;
use crate::render::ReplTurnRenderer;
use crate::render::format_approval_decision;
use crate::render::format_session_loaded;
use crate::rpc::ClientInboundEvent;
use crate::rpc::ConnectedServer;
use crate::rpc::RpcChannels;
use crate::rpc::RpcClient;
use crate::rpc::ServerInboundRequest;

const REPL_PROMPT: &str = "hameo> ";

/// Input-routing state of the interactive REPL.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReplInputMode {
    Idle,
    RunningTurn,
    AwaitingApproval,
    AwaitingInput,
}

/// Output sinks and interactivity mode injected into [`run_repl_with_client`].
pub struct ReplIo<WOut, WErr> {
    pub stdout: WOut,
    pub stderr: WErr,
    pub interactive_prompts: bool,
}

impl<WOut, WErr> ReplIo<WOut, WErr> {
    /// Constructs a [`ReplIo`] wrapper around `stdout`, `stderr`, and prompt interactivity.
    #[must_use]
    pub const fn new(stdout: WOut, stderr: WErr, interactive_prompts: bool) -> Self {
        Self {
            stdout,
            stderr,
            interactive_prompts,
        }
    }
}

enum PendingServerPrompt {
    Approval(PendingApprovalPrompt),
    Input(PendingInputPrompt),
}

struct ActiveTurnState {
    turn_id: TurnId,
    renderer: ReplTurnRenderer,
    interrupt_requested: bool,
    pending_prompt: Option<PendingServerPrompt>,
    queued_requests: VecDeque<ServerInboundRequest>,
}

impl ActiveTurnState {
    fn new(turn_id: TurnId) -> Self {
        let renderer = ReplTurnRenderer::new(turn_id.clone());
        Self {
            turn_id,
            renderer,
            interrupt_requested: false,
            pending_prompt: None,
            queued_requests: VecDeque::new(),
        }
    }

    #[cfg(test)]
    const fn input_mode(&self) -> ReplInputMode {
        match &self.pending_prompt {
            Some(PendingServerPrompt::Approval(_)) => ReplInputMode::AwaitingApproval,
            Some(PendingServerPrompt::Input(_)) => ReplInputMode::AwaitingInput,
            None => ReplInputMode::RunningTurn,
        }
    }
}

/// Runs the interactive line-mode REPL against a newly spawned `hameo-server`.
///
/// Guarantees zero-orphan child server shutdown on normal exit (`/exit`, EOF, double Ctrl-C),
/// signals, and errors.
#[must_use]
pub async fn run_repl(spec: ReplSpec) -> CliExitCode {
    let mut interrupt_rx = spawn_signal_listener();
    let policy = ApprovalPromptPolicy::for_repl(
        std::io::stdin().is_terminal(),
        std::io::stderr().is_terminal(),
    );

    let server = match ConnectedServer::connect(&spec.server).await {
        Ok(server) => server,
        Err(err) => {
            eprintln!("hameo: {err}");
            return err.exit_code();
        }
    };

    let ConnectedServer {
        mut process,
        client,
        mut channels,
        initialize,
    } = server;

    let mut stdin_rx = spawn_stdin_reader();
    let mut io = ReplIo::new(std::io::stdout(), std::io::stderr(), policy.interactive);

    let outcome = run_repl_with_client(
        &spec,
        &initialize,
        &client,
        &mut channels,
        &mut io,
        &mut stdin_rx,
        &mut interrupt_rx,
    )
    .await;

    client.close().await;
    if let Err(err) = process.shutdown().await {
        eprintln!("hameo: warning: failed waiting for server shutdown: {err}");
    }

    match outcome {
        Ok(code) => code,
        Err(err) => {
            eprintln!("hameo: {err}");
            err.exit_code()
        }
    }
}

/// Core testable REPL event loop running over an initialized [`RpcClient`], stdin stream,
/// and signal stream.
///
/// # Errors
/// Returns [`CliError`] on connection drop, protocol violation, session initialization failure,
/// or `stdout` / `stderr` I/O failure.
#[allow(clippy::too_many_lines)]
pub async fn run_repl_with_client<WOut: Write, WErr: Write>(
    spec: &ReplSpec,
    init: &InitializeResult,
    client: &RpcClient,
    channels: &mut RpcChannels,
    io: &mut ReplIo<WOut, WErr>,
    stdin_rx: &mut mpsc::UnboundedReceiver<StdinEvent>,
    interrupt_rx: &mut mpsc::UnboundedReceiver<InterruptSignal>,
) -> Result<CliExitCode, CliError> {
    writeln!(
        io.stderr,
        "Connected to {} {} (protocol {}). Type `/help` for commands.",
        init.server.name, init.server.version, init.protocol_version
    )?;

    let mut state = match &spec.session_id {
        Some(existing) => {
            let loaded = client
                .session_load(&SessionLoadParams {
                    session_id: existing.clone(),
                    from_seq: None,
                })
                .await?;
            write!(io.stderr, "{}", format_session_loaded(&loaded))?;
            ReplSessionState::new(existing.clone(), spec.server.approval_mode, None)
        }
        None => {
            let created = client
                .session_create(&SessionCreateParams {
                    session_id: None,
                    title: None,
                    approval_mode: spec.server.approval_mode,
                })
                .await?;
            writeln!(
                io.stderr,
                "Session `{}` ready (approval_mode={}).",
                created.session_id,
                approval_mode_as_str(created.approval_mode)
            )?;
            ReplSessionState::new(
                created.session_id,
                spec.server.approval_mode,
                Some(created.approval_mode),
            )
        }
    };

    write!(io.stderr, "{REPL_PROMPT}")?;
    io.stderr.flush()?;

    let mut active_turn: Option<ActiveTurnState> = None;
    let mut exit_on_next_idle_ctrl_c = false;
    let mut interrupt_closed = false;

    loop {
        tokio::select! {
            maybe_event = channels.events.recv() => {
                match maybe_event {
                    Some(ClientInboundEvent::SessionEvent(notif)) => {
                        let finished = if let Some(active) = active_turn.as_mut() {
                            active
                                .renderer
                                .handle_notification(&notif, &mut io.stdout, &mut io.stderr)?
                                .is_some()
                        } else {
                            false
                        };
                        if finished && let Some(mut active) = active_turn.take() {
                            fail_close_remaining(
                                "turn already ended",
                                client,
                                &mut io.stderr,
                                &mut active,
                            )?;
                            exit_on_next_idle_ctrl_c = active.interrupt_requested;
                            if active.interrupt_requested {
                                writeln!(
                                    io.stderr,
                                    "[hint] press Ctrl-C again or type `/exit` to quit."
                                )?;
                            }
                            write!(io.stderr, "{REPL_PROMPT}")?;
                            io.stderr.flush()?;
                        }
                    }
                    Some(ClientInboundEvent::UnknownNotification { .. }) => {}
                    Some(ClientInboundEvent::ProtocolViolation { detail, .. }) => {
                        return Err(CliError::ProtocolViolation { detail });
                    }
                    Some(ClientInboundEvent::Disconnected) | None => {
                        return Err(CliError::ServerDisconnected {
                            detail: "server disconnected".to_owned(),
                        });
                    }
                }
            }
            maybe_req = channels.requests.recv() => {
                if let Some(req) = maybe_req {
                    handle_server_request(
                        req,
                        client,
                        io,
                        active_turn.as_mut(),
                    )?;
                }
            }
            maybe_line = stdin_rx.recv() => {
                match maybe_line {
                    None | Some(StdinEvent::Eof) => {
                        if let Some(mut active) = active_turn.take() {
                            fail_close_remaining(
                                "stdin reached EOF",
                                client,
                                &mut io.stderr,
                                &mut active,
                            )?;
                            spawn_turn_interrupt(
                                client.clone(),
                                state.active_session_id.clone(),
                                active.turn_id,
                                None,
                                &mut VecDeque::new(),
                                "stdin reached EOF",
                            );
                        }
                        writeln!(io.stderr)?;
                        io.stderr.flush()?;
                        return Ok(CliExitCode::Success);
                    }
                    Some(StdinEvent::Line(raw_line)) => {
                        if let Some(active) = active_turn.as_mut() {
                            if active.pending_prompt.is_some() {
                                exit_on_next_idle_ctrl_c = false;
                                advance_pending_prompt(
                                    &raw_line,
                                    client,
                                    io,
                                    active,
                                )?;
                            } else {
                                let trimmed = raw_line.trim();
                                if trimmed.is_empty() {
                                    continue;
                                }
                                exit_on_next_idle_ctrl_c = false;
                                if active.interrupt_requested {
                                    writeln!(
                                        io.stderr,
                                        "[interrupt] waiting for turn `{}` to finish interrupting...",
                                        active.turn_id
                                    )?;
                                    io.stderr.flush()?;
                                    continue;
                                }
                                match client
                                    .turn_steer(&TurnSteerParams {
                                        session_id: state.active_session_id.clone(),
                                        turn_id: active.turn_id.clone(),
                                        input: vec![WireContentPart::Text { text: raw_line }],
                                    })
                                    .await
                                {
                                    Ok(res) => {
                                        if res.accepted {
                                            writeln!(
                                                io.stderr,
                                                "[steer] queued input for turn `{}`",
                                                res.turn_id
                                            )?;
                                        } else {
                                            writeln!(
                                                io.stderr,
                                                "[steer] server declined steering for turn `{}`",
                                                res.turn_id
                                            )?;
                                        }
                                        io.stderr.flush()?;
                                    }
                                    Err(err) if err.exit_code() == CliExitCode::ServerConnection => {
                                        return Err(err);
                                    }
                                    Err(err) => {
                                        writeln!(io.stderr, "[steer error] {err}")?;
                                        io.stderr.flush()?;
                                    }
                                }
                            }
                            continue;
                        }

                        // Idle mode
                        let trimmed = raw_line.trim();
                        if trimmed.is_empty() {
                            write!(io.stderr, "{REPL_PROMPT}")?;
                            io.stderr.flush()?;
                            continue;
                        }
                        exit_on_next_idle_ctrl_c = false;

                        if trimmed.starts_with('/') {
                            match parse_repl_command(trimmed) {
                                Ok(cmd) => {
                                    match execute_repl_command(
                                        cmd,
                                        &mut state,
                                        client,
                                        channels,
                                        &mut io.stderr,
                                        io.interactive_prompts,
                                        stdin_rx,
                                        interrupt_rx,
                                        &mut interrupt_closed,
                                    )
                                    .await
                                    {
                                        Ok(CommandOutcome::Exit) => {
                                            return Ok(CliExitCode::Success);
                                        }
                                        Ok(CommandOutcome::Continue) => {
                                            write!(io.stderr, "{REPL_PROMPT}")?;
                                            io.stderr.flush()?;
                                        }
                                        Ok(CommandOutcome::TurnResumed(turn_id)) => {
                                            active_turn = Some(ActiveTurnState::new(turn_id));
                                        }
                                        Err(err)
                                            if err.exit_code() == CliExitCode::ServerConnection =>
                                        {
                                            return Err(err);
                                        }
                                        Err(CliError::Interrupted) => {
                                            return Err(CliError::Interrupted);
                                        }
                                        Err(err) => {
                                            writeln!(io.stderr, "[command error] {err}")?;
                                            write!(io.stderr, "{REPL_PROMPT}")?;
                                            io.stderr.flush()?;
                                        }
                                    }
                                }
                                Err(msg) => {
                                    writeln!(io.stderr, "[command error] {msg}")?;
                                    write!(io.stderr, "{REPL_PROMPT}")?;
                                    io.stderr.flush()?;
                                }
                            }
                            continue;
                        }

                        match client
                            .turn_start(&TurnStartParams {
                                session_id: state.active_session_id.clone(),
                                turn_id: None,
                                input: vec![WireContentPart::Text { text: raw_line }],
                                approval_mode: state.approval_override,
                                model_override: None,
                            })
                            .await
                        {
                            Ok(started) => {
                                active_turn = Some(ActiveTurnState::new(started.turn_id));
                            }
                            Err(err) if err.exit_code() == CliExitCode::ServerConnection => {
                                return Err(err);
                            }
                            Err(err) => {
                                writeln!(io.stderr, "[error] {err}")?;
                                if err.exit_code() == CliExitCode::AwaitingReconcile {
                                    writeln!(
                                        io.stderr,
                                        "[hint] run `/reconcile` to reconcile unsettled effects before starting a new turn."
                                    )?;
                                }
                                write!(io.stderr, "{REPL_PROMPT}")?;
                                io.stderr.flush()?;
                            }
                        }
                    }
                }
            }
            maybe_sig = interrupt_rx.recv(), if !interrupt_closed => {
                match maybe_sig {
                    None => {
                        interrupt_closed = true;
                    }
                    Some(InterruptSignal::SigInt) => {
                        if let Some(active) = active_turn.as_mut() {
                            if !active.interrupt_requested {
                                active.interrupt_requested = true;
                                active.renderer.ensure_newline_before_prompt(&mut io.stdout)?;
                                writeln!(
                                    io.stderr,
                                    "\n[interrupt] interrupting active turn `{}`...",
                                    active.turn_id
                                )?;
                                io.stderr.flush()?;
                                let taken = active.pending_prompt.take();
                                spawn_turn_interrupt(
                                    client.clone(),
                                    state.active_session_id.clone(),
                                    active.turn_id.clone(),
                                    taken,
                                    &mut active.queued_requests,
                                    "interrupted by Ctrl-C",
                                );
                            } else {
                                writeln!(io.stderr, "\n[interrupt] forcing shutdown...")?;
                                io.stderr.flush()?;
                                return Ok(CliExitCode::Interrupted);
                            }
                        } else if exit_on_next_idle_ctrl_c {
                            writeln!(io.stderr, "\n[exit] shutting down...")?;
                            io.stderr.flush()?;
                            return Ok(CliExitCode::Success);
                        } else {
                            exit_on_next_idle_ctrl_c = true;
                            writeln!(
                                io.stderr,
                                "\nPress Ctrl-C again or type `/exit` to quit."
                            )?;
                            write!(io.stderr, "{REPL_PROMPT}")?;
                            io.stderr.flush()?;
                        }
                    }
                    Some(InterruptSignal::SigTerm) => {
                        writeln!(io.stderr, "\n[signal] received SIGTERM, shutting down...")?;
                        io.stderr.flush()?;
                        if let Some(mut active) = active_turn.take() {
                            let taken = active.pending_prompt.take();
                            spawn_turn_interrupt(
                                client.clone(),
                                state.active_session_id.clone(),
                                active.turn_id,
                                taken,
                                &mut active.queued_requests,
                                "interrupted by SIGTERM",
                            );
                        }
                        return Ok(CliExitCode::Interrupted);
                    }
                }
            }
        }
    }
}

fn handle_server_request<WOut: Write, WErr: Write>(
    req: ServerInboundRequest,
    client: &RpcClient,
    io: &mut ReplIo<WOut, WErr>,
    active_turn: Option<&mut ActiveTurnState>,
) -> Result<(), CliError> {
    if let ServerInboundRequest::Unknown { id, method, .. } = req {
        let _ = client.respond_error(
            id,
            JSON_RPC_METHOD_NOT_FOUND,
            format!("unsupported client method `{method}`"),
            None,
        );
        return Ok(());
    }

    if !io.interactive_prompts {
        reply_fail_closed(
            req,
            client,
            &mut io.stderr,
            "approval prompts disabled without an interactive terminal (TTY)",
        )?;
        return Ok(());
    }

    let Some(active) = active_turn else {
        reply_fail_closed(
            req,
            client,
            &mut io.stderr,
            "no active turn for inbound request",
        )?;
        return Ok(());
    };

    if active.pending_prompt.is_none() {
        active
            .renderer
            .ensure_newline_before_prompt(&mut io.stdout)?;
        activate_prompt(req, client, &mut io.stderr, active)?;
    } else {
        active.queued_requests.push_back(req);
    }
    Ok(())
}

fn activate_prompt<WErr: Write>(
    req: ServerInboundRequest,
    client: &RpcClient,
    stderr: &mut WErr,
    active: &mut ActiveTurnState,
) -> Result<(), CliError> {
    match req {
        ServerInboundRequest::Approval { id, params } => {
            let prompt = PendingApprovalPrompt::new(id, params);
            write!(stderr, "{}", prompt.initial_prompt())?;
            stderr.flush()?;
            active.pending_prompt = Some(PendingServerPrompt::Approval(prompt));
        }
        ServerInboundRequest::Input { id, params } => {
            let prompt = PendingInputPrompt::new(id, params);
            write!(stderr, "{}", prompt.initial_prompt())?;
            stderr.flush()?;
            active.pending_prompt = Some(PendingServerPrompt::Input(prompt));
        }
        ServerInboundRequest::Unknown { id, method, .. } => {
            let _ = client.respond_error(
                id,
                JSON_RPC_METHOD_NOT_FOUND,
                format!("unsupported client method `{method}`"),
                None,
            );
        }
    }
    Ok(())
}

fn advance_pending_prompt<WOut: Write, WErr: Write>(
    line: &str,
    client: &RpcClient,
    io: &mut ReplIo<WOut, WErr>,
    active: &mut ActiveTurnState,
) -> Result<(), CliError> {
    let Some(mut prompt) = active.pending_prompt.take() else {
        return Ok(());
    };
    match prompt {
        PendingServerPrompt::Approval(ref mut approval) => match approval.handle_line(line) {
            PromptInputOutcome::Continue(follow_up) => {
                write!(io.stderr, "{follow_up}")?;
                io.stderr.flush()?;
                active.pending_prompt = Some(prompt);
                return Ok(());
            }
            PromptInputOutcome::Resolved(decision) => {
                let id = approval.id().clone();
                let _ = client.respond_approval(id, &decision);
                writeln!(
                    io.stderr,
                    "[approval] `{}` -> {}",
                    approval.params().tool_name,
                    format_approval_decision(&decision)
                )?;
                io.stderr.flush()?;
            }
        },
        PendingServerPrompt::Input(ref input) => {
            let result = input.handle_line(line);
            let cancelled = matches!(
                result,
                hameo_protocol::wire::v1::InputRequestResult::Cancelled { .. }
            );
            let _ = client.respond_input(input.id().clone(), &result);
            if cancelled {
                writeln!(io.stderr, "[input] cancelled")?;
            } else {
                writeln!(io.stderr, "[input] submitted")?;
            }
            io.stderr.flush()?;
        }
    }

    if let Some(next) = active.queued_requests.pop_front() {
        active
            .renderer
            .ensure_newline_before_prompt(&mut io.stdout)?;
        activate_prompt(next, client, &mut io.stderr, active)?;
    }
    Ok(())
}

fn reply_fail_closed<WErr: Write>(
    req: ServerInboundRequest,
    client: &RpcClient,
    stderr: &mut WErr,
    reason: &str,
) -> Result<(), CliError> {
    match req {
        ServerInboundRequest::Approval { id, params } => {
            let _ = client.respond_approval(id, &fail_closed_deny(reason));
            writeln!(
                stderr,
                "[approval] auto-denied `{}` ({reason})",
                params.tool_name
            )?;
            stderr.flush()?;
        }
        ServerInboundRequest::Input { id, .. } => {
            let _ = client.respond_input(id, &fail_closed_cancel(reason));
            writeln!(stderr, "[input] auto-cancelled ({reason})")?;
            stderr.flush()?;
        }
        ServerInboundRequest::Unknown { id, method, .. } => {
            let _ = client.respond_error(
                id,
                JSON_RPC_METHOD_NOT_FOUND,
                format!("unsupported client method `{method}`"),
                None,
            );
        }
    }
    Ok(())
}

fn fail_close_remaining<WErr: Write>(
    reason: &str,
    client: &RpcClient,
    stderr: &mut WErr,
    active: &mut ActiveTurnState,
) -> Result<(), CliError> {
    if let Some(pending) = active.pending_prompt.take() {
        match pending {
            PendingServerPrompt::Approval(approval) => {
                let _ = client.respond_approval(approval.id().clone(), &fail_closed_deny(reason));
                writeln!(
                    stderr,
                    "[approval] denied `{}` ({reason})",
                    approval.params().tool_name
                )?;
            }
            PendingServerPrompt::Input(input) => {
                let _ = client.respond_input(input.id().clone(), &fail_closed_cancel(reason));
                writeln!(stderr, "[input] cancelled ({reason})")?;
            }
        }
        stderr.flush()?;
    }
    while let Some(queued) = active.queued_requests.pop_front() {
        reply_fail_closed(queued, client, stderr, reason)?;
    }
    Ok(())
}

fn spawn_turn_interrupt(
    client: RpcClient,
    session_id: SessionId,
    turn_id: TurnId,
    taken_prompt: Option<PendingServerPrompt>,
    queued_requests: &mut VecDeque<ServerInboundRequest>,
    reason: &str,
) {
    let pending_input_id = match taken_prompt {
        Some(PendingServerPrompt::Input(inp)) => Some(inp.id().clone()),
        _ => None,
    };
    let queued_input_ids: Vec<_> = queued_requests
        .drain(..)
        .filter_map(|req| match req {
            ServerInboundRequest::Input { id, .. } => Some(id),
            _ => None,
        })
        .collect();
    let reason_owned = reason.to_owned();
    tokio::spawn(async move {
        let _ = client
            .turn_interrupt(&TurnInterruptParams {
                session_id,
                turn_id,
                reason: Some(reason_owned.clone()),
            })
            .await;
        let cancel = fail_closed_cancel(reason_owned);
        if let Some(id) = pending_input_id {
            let _ = client.respond_input(id, &cancel);
        }
        for id in queued_input_ids {
            let _ = client.respond_input(id, &cancel);
        }
    });
}

#[cfg(test)]
mod tests {
    use hameo_protocol::EffectClass;
    use hameo_protocol::EffectDeclaration;
    use hameo_protocol::EventSeq;
    use hameo_protocol::JsonRpcVersion;
    use hameo_protocol::RpcId;
    use hameo_protocol::RpcMessage;
    use hameo_protocol::RpcNotification;
    use hameo_protocol::RpcRequest;
    use hameo_protocol::RpcResponse;
    use hameo_protocol::SessionId;
    use hameo_protocol::StepId;
    use hameo_protocol::ToolCallId;
    use hameo_protocol::TurnId;
    use hameo_protocol::TurnState;
    use hameo_protocol::parse_ndjson_line;
    use hameo_protocol::wire::v1::ApprovalRequestParams;
    use hameo_protocol::wire::v1::InitializeResult;
    use hameo_protocol::wire::v1::KnownSessionEventNotification;
    use hameo_protocol::wire::v1::KnownSessionEventPayload;
    use hameo_protocol::wire::v1::KnownStreamDelta;
    use hameo_protocol::wire::v1::ServerCapabilities;
    use hameo_protocol::wire::v1::ServerInfo;
    use hameo_protocol::wire::v1::SessionCreateResult;
    use hameo_protocol::wire::v1::TurnInterruptResult;
    use hameo_protocol::wire::v1::TurnStartParams;
    use hameo_protocol::wire::v1::TurnStartResult;
    use hameo_protocol::wire::v1::TurnSteerParams;
    use hameo_protocol::wire::v1::TurnSteerResult;
    use hameo_protocol::wire::v1::WireApprovalDecision;
    use hameo_protocol::wire::v1::WireApprovalMode;
    use hameo_protocol::wire::v1::WireApprovalScope;
    use hameo_protocol::wire::v1::WireContentPart;
    use hameo_protocol::wire::v1::WireMessage;
    use hameo_protocol::wire::v1::WireRole;
    use hameo_protocol::wire::v1::WireSessionEvent;
    use hameo_protocol::wire::v1::WireSessionEventNotification;
    use hameo_protocol::wire::v1::WireSessionEventPayload;
    use hameo_protocol::wire::v1::WireTokenUsage;
    use hameo_protocol::wire::v1::WireTurnTerminal;
    use hameo_protocol::wire::v1::WireVisibilityScope;
    use hameo_protocol::wire::v1::methods;
    use serde_json::Value;
    use tokio::io::AsyncBufReadExt as _;
    use tokio::io::AsyncWriteExt as _;
    use tokio::io::BufReader;
    use tokio::sync::mpsc;

    use super::ActiveTurnState;
    use super::PendingServerPrompt;
    use super::ReplInputMode;
    use super::ReplIo;
    use super::run_repl_with_client;
    use crate::approval_prompt::InterruptSignal;
    use crate::approval_prompt::PendingApprovalPrompt;
    use crate::approval_prompt::PendingInputPrompt;
    use crate::approval_prompt::StdinEvent;
    use crate::cli::ReplSpec;
    use crate::cli::ServerLaunchSpec;
    use crate::error::CliExitCode;
    use crate::rpc::RpcClient;

    fn sample_init() -> InitializeResult {
        InitializeResult {
            server: ServerInfo {
                name: "hameo-server".to_owned(),
                version: "0.1.0".to_owned(),
            },
            protocol_version: "1.0".to_owned(),
            capabilities: ServerCapabilities {
                protocol_families: vec!["openai_responses".to_owned()],
                transports: vec!["stdio".to_owned()],
                supports_approval_modes: vec![WireApprovalMode::Ask],
                supports_steer: true,
                supports_reconcile: true,
                supports_resume: true,
                supports_session_replay: true,
                verification_first: true,
                effect_first: true,
            },
        }
    }

    async fn write_frame(writer: &mut tokio::io::DuplexStream, value: &Value) {
        let mut line = serde_json::to_string(value).expect("encode");
        line.push('\n');
        writer.write_all(line.as_bytes()).await.expect("write");
        writer.flush().await.expect("flush");
    }

    fn notif_frame(notif: &WireSessionEventNotification) -> Value {
        serde_json::to_value(RpcNotification {
            jsonrpc: JsonRpcVersion::V2_0,
            method: methods::SESSION_EVENT.to_owned(),
            params: Some(serde_json::to_value(notif).expect("notif val")),
        })
        .expect("rpc notif")
    }

    fn persisted_frame(
        session_id: &SessionId,
        seq: u64,
        payload: WireSessionEventPayload,
    ) -> Value {
        notif_frame(&WireSessionEventNotification::from(
            KnownSessionEventNotification::Persisted {
                session_id: session_id.clone(),
                event: WireSessionEvent {
                    seq: EventSeq::new(seq),
                    timestamp_ms: 1,
                    schema_version: 1,
                    visibility: WireVisibilityScope::ModelEligible,
                    ignorable: false,
                    payload,
                },
            },
        ))
    }

    #[test]
    fn active_turn_reports_expected_input_routing_modes() {
        let mut active = ActiveTurnState::new(TurnId::generate());
        assert_eq!(active.input_mode(), ReplInputMode::RunningTurn);

        active.pending_prompt = Some(PendingServerPrompt::Approval(PendingApprovalPrompt::new(
            RpcId::Number(1),
            ApprovalRequestParams {
                session_id: SessionId::generate(),
                turn_id: TurnId::generate(),
                step_id: StepId::generate(),
                call_id: ToolCallId::generate(),
                tool_name: "write_file".to_owned(),
                summary: "write".to_owned(),
                effect: EffectDeclaration {
                    effect_class: EffectClass::IdempotentWrite,
                    resource_scope: "workspace".to_owned(),
                    requires_idempotency_key: false,
                },
                suggested_scope: None,
                timeout_ms: None,
            },
        )));
        assert_eq!(active.input_mode(), ReplInputMode::AwaitingApproval);

        active.pending_prompt = Some(PendingServerPrompt::Input(PendingInputPrompt::new(
            RpcId::Number(2),
            hameo_protocol::wire::v1::InputRequestParams {
                session_id: SessionId::generate(),
                turn_id: TurnId::generate(),
                step_id: None,
                request_id: "r1".to_owned(),
                prompt: "token?".to_owned(),
                choices: Vec::new(),
                sensitive: true,
                timeout_ms: None,
            },
        )));
        assert_eq!(active.input_mode(), ReplInputMode::AwaitingInput);
    }

    #[derive(Clone, Default)]
    struct SharedBuffer(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl SharedBuffer {
        fn text(&self) -> String {
            let guard = self.0.lock().expect("lock buffer");
            String::from_utf8_lossy(&guard).into_owned()
        }

        async fn wait_for(&self, needle: &str, min_occurrences: usize) {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                if self.text().matches(needle).count() >= min_occurrences {
                    return;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for {min_occurrences} occurrence(s) of {needle:?}; got:\n{}",
                    self.text()
                );
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }
    }

    impl std::io::Write for SharedBuffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("lock buffer").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn multi_turn_streaming_approval_never_steers_and_steer_works_while_running() {
        let (client_read, mut server_write) = tokio::io::duplex(32 * 1024);
        let (server_read, client_write) = tokio::io::duplex(32 * 1024);
        let (client, mut channels) = RpcClient::from_streams(client_read, client_write);

        let sid = SessionId::generate();
        let tid1 = TurnId::generate();
        let tid2 = TurnId::generate();
        let sid_c = sid.clone();
        let tid1_c = tid1.clone();
        let tid2_c = tid2.clone();

        let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel();
        let (_sig_tx, mut sig_rx) = mpsc::unbounded_channel();
        let stderr_buf = SharedBuffer::default();
        let stderr_watch = stderr_buf.clone();

        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(server_read).lines();

            // session/create
            let r_create = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("{other:?}"),
            };
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    r_create.id,
                    serde_json::to_value(SessionCreateResult {
                        session_id: sid_c.clone(),
                        created_at_ms: 1,
                        approval_mode: WireApprovalMode::Ask,
                    })
                    .unwrap(),
                ))
                .unwrap(),
            )
            .await;

            // User starts Turn 1 once initial prompt appears.
            stderr_watch.wait_for("hameo> ", 1).await;
            stdin_tx
                .send(StdinEvent::Line("turn one".to_owned()))
                .unwrap();
            let r_t1 = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("{other:?}"),
            };
            assert_eq!(r_t1.method, methods::TURN_START);
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    r_t1.id,
                    serde_json::to_value(TurnStartResult {
                        session_id: sid_c.clone(),
                        turn_id: tid1_c.clone(),
                    })
                    .unwrap(),
                ))
                .unwrap(),
            )
            .await;

            // Server sends approval/request (two-step scope selection: must NOT steer!).
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcRequest {
                    jsonrpc: JsonRpcVersion::V2_0,
                    id: RpcId::Number(10),
                    method: methods::APPROVAL_REQUEST.to_owned(),
                    params: Some(
                        serde_json::to_value(ApprovalRequestParams {
                            session_id: sid_c.clone(),
                            turn_id: tid1_c.clone(),
                            step_id: StepId::generate(),
                            call_id: ToolCallId::generate(),
                            tool_name: "write_file".to_owned(),
                            summary: "write src/a.rs".to_owned(),
                            effect: EffectDeclaration {
                                effect_class: EffectClass::IdempotentWrite,
                                resource_scope: "workspace".to_owned(),
                                requires_idempotency_key: false,
                            },
                            suggested_scope: Some(WireApprovalScope {
                                tool_name: "write_file".to_owned(),
                                path_prefix: Some("src/".to_owned()),
                                command_prefix: None,
                            }),
                            timeout_ms: None,
                        })
                        .unwrap(),
                    ),
                })
                .unwrap(),
            )
            .await;

            stderr_watch.wait_for("[approval required]", 1).await;
            stdin_tx.send(StdinEvent::Line("c".to_owned())).unwrap();
            stderr_watch.wait_for("Scope for `write_file`", 1).await;
            stdin_tx.send(StdinEvent::Line(String::new())).unwrap();

            let resp = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Response(r)) => r,
                other => panic!("expected approval Response, not steer: {other:?}"),
            };
            let decision: WireApprovalDecision =
                serde_json::from_value(resp.result.unwrap()).unwrap();
            assert_eq!(
                decision,
                WireApprovalDecision::AllowScope {
                    scope: WireApprovalScope {
                        tool_name: "write_file".to_owned(),
                        path_prefix: Some("src/".to_owned()),
                        command_prefix: None,
                    }
                }
            );

            // Now user types during RunningTurn -> must trigger turn/steer.
            stderr_watch.wait_for("allow_scope(", 1).await;
            stdin_tx
                .send(StdinEvent::Line("focus on tests".to_owned()))
                .unwrap();
            let r_steer = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("expected turn/steer: {other:?}"),
            };
            assert_eq!(r_steer.method, methods::TURN_STEER);
            let steer_params: TurnSteerParams =
                serde_json::from_value(r_steer.params.unwrap()).unwrap();
            assert_eq!(
                steer_params.input,
                vec![WireContentPart::Text {
                    text: "focus on tests".to_owned()
                }]
            );
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    r_steer.id,
                    serde_json::to_value(TurnSteerResult {
                        session_id: sid_c.clone(),
                        turn_id: tid1_c.clone(),
                        accepted: true,
                    })
                    .unwrap(),
                ))
                .unwrap(),
            )
            .await;

            // Stream deltas + TurnEnded for Turn 1
            let step_id = StepId::generate();
            write_frame(
                &mut server_write,
                &notif_frame(&WireSessionEventNotification::from(
                    KnownSessionEventNotification::StreamDelta {
                        session_id: sid_c.clone(),
                        turn_id: tid1_c.clone(),
                        step_id,
                        delta: KnownStreamDelta::Text {
                            delta: "hello ".to_owned(),
                        }
                        .into(),
                    },
                )),
            )
            .await;
            write_frame(
                &mut server_write,
                &persisted_frame(
                    &sid_c,
                    1,
                    KnownSessionEventPayload::TurnEnded {
                        turn_id: tid1_c,
                        final_state: TurnState::VerifiedComplete,
                        reason: "done".to_owned(),
                        terminal: Some(WireTurnTerminal::VerifiedComplete { message: None }),
                        steps_executed: Some(1),
                        verification_attempts: Some(1),
                        usage: Some(WireTokenUsage {
                            input_tokens: 5,
                            output_tokens: 2,
                            cached_input_tokens: None,
                        }),
                    }
                    .into(),
                ),
            )
            .await;

            // Turn 2 after prompt returns to Idle.
            stderr_watch.wait_for("hameo> ", 2).await;
            stdin_tx
                .send(StdinEvent::Line("turn two".to_owned()))
                .unwrap();
            let r_t2 = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("{other:?}"),
            };
            assert_eq!(r_t2.method, methods::TURN_START);
            let t2_params: TurnStartParams = serde_json::from_value(r_t2.params.unwrap()).unwrap();
            assert_eq!(
                t2_params.input,
                vec![WireContentPart::Text {
                    text: "turn two".to_owned()
                }]
            );
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    r_t2.id,
                    serde_json::to_value(TurnStartResult {
                        session_id: sid_c.clone(),
                        turn_id: tid2_c.clone(),
                    })
                    .unwrap(),
                ))
                .unwrap(),
            )
            .await;
            write_frame(
                &mut server_write,
                &persisted_frame(
                    &sid_c,
                    2,
                    KnownSessionEventPayload::TurnEnded {
                        turn_id: tid2_c,
                        final_state: TurnState::VerifiedComplete,
                        reason: "done".to_owned(),
                        terminal: Some(WireTurnTerminal::VerifiedComplete {
                            message: Some(WireMessage {
                                role: WireRole::Assistant,
                                parts: vec![WireContentPart::Text {
                                    text: "second reply".to_owned(),
                                }],
                            }),
                        }),
                        steps_executed: Some(1),
                        verification_attempts: Some(1),
                        usage: None,
                    }
                    .into(),
                ),
            )
            .await;

            stderr_watch.wait_for("hameo> ", 3).await;
            stdin_tx.send(StdinEvent::Line("/exit".to_owned())).unwrap();
            let _ = lines.next_line().await;
        });

        let spec = ReplSpec {
            server: ServerLaunchSpec::default(),
            session_id: None,
        };
        let mut io = ReplIo::new(Vec::new(), stderr_buf.clone(), true);
        let code = run_repl_with_client(
            &spec,
            &sample_init(),
            &client,
            &mut channels,
            &mut io,
            &mut stdin_rx,
            &mut sig_rx,
        )
        .await
        .expect("repl exited cleanly");
        client.close().await;
        assert_eq!(code, CliExitCode::Success);
        let stdout_text = String::from_utf8_lossy(&io.stdout);
        assert!(stdout_text.contains("hello \n"));
        assert!(stdout_text.contains("second reply\n"));
        let stderr_text = stderr_buf.text();
        assert!(stderr_text.contains("[steer] queued input"));
        server.await.expect("server");
    }

    #[tokio::test]
    async fn dual_state_ctrl_c_interrupts_active_turn_keeps_server_alive_and_exits_on_second_idle_ctrl_c()
     {
        let (client_read, mut server_write) = tokio::io::duplex(32 * 1024);
        let (server_read, client_write) = tokio::io::duplex(32 * 1024);
        let (client, mut channels) = RpcClient::from_streams(client_read, client_write);

        let sid = SessionId::generate();
        let tid = TurnId::generate();
        let sid_c = sid.clone();
        let tid_c = tid.clone();

        let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel();
        let (sig_tx, mut sig_rx) = mpsc::unbounded_channel();
        let stderr_buf = SharedBuffer::default();
        let stderr_watch = stderr_buf.clone();

        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(server_read).lines();

            let r_create = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("{other:?}"),
            };
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    r_create.id,
                    serde_json::to_value(SessionCreateResult {
                        session_id: sid_c.clone(),
                        created_at_ms: 1,
                        approval_mode: WireApprovalMode::Ask,
                    })
                    .unwrap(),
                ))
                .unwrap(),
            )
            .await;

            // Idle Ctrl-C #1 -> must NOT exit; sends hint; then user submits a turn (resets flag).
            stderr_watch.wait_for("hameo> ", 1).await;
            sig_tx.send(InterruptSignal::SigInt).unwrap();
            stderr_watch.wait_for("Press Ctrl-C again", 1).await;
            stdin_tx
                .send(StdinEvent::Line("long task".to_owned()))
                .unwrap();

            let r_t1 = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("{other:?}"),
            };
            assert_eq!(r_t1.method, methods::TURN_START);
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    r_t1.id,
                    serde_json::to_value(TurnStartResult {
                        session_id: sid_c.clone(),
                        turn_id: tid_c.clone(),
                    })
                    .unwrap(),
                ))
                .unwrap(),
            )
            .await;

            // Active-turn Ctrl-C -> sends turn/interrupt, keeps connection alive.
            sig_tx.send(InterruptSignal::SigInt).unwrap();

            let r_int = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("expected turn/interrupt: {other:?}"),
            };
            assert_eq!(r_int.method, methods::TURN_INTERRUPT);
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    r_int.id,
                    serde_json::to_value(TurnInterruptResult {
                        session_id: sid_c.clone(),
                        turn_id: tid_c.clone(),
                        accepted: true,
                    })
                    .unwrap(),
                ))
                .unwrap(),
            )
            .await;

            write_frame(
                &mut server_write,
                &persisted_frame(
                    &sid_c,
                    1,
                    KnownSessionEventPayload::TurnEnded {
                        turn_id: tid_c,
                        final_state: TurnState::Interrupted,
                        reason: "ctrl-c".to_owned(),
                        terminal: Some(WireTurnTerminal::Interrupted {
                            reason: "ctrl-c".to_owned(),
                        }),
                        steps_executed: Some(0),
                        verification_attempts: None,
                        usage: None,
                    }
                    .into(),
                ),
            )
            .await;

            // After interrupted turn returns to idle (`exit_on_next_idle_ctrl_c == true`),
            // pressing Ctrl-C once more exits cleanly with code 0.
            stderr_watch.wait_for("hameo> ", 3).await;
            sig_tx.send(InterruptSignal::SigInt).unwrap();
            let _ = lines.next_line().await;
        });

        let spec = ReplSpec {
            server: ServerLaunchSpec::default(),
            session_id: None,
        };
        let mut io = ReplIo::new(Vec::new(), stderr_buf.clone(), true);
        let code = run_repl_with_client(
            &spec,
            &sample_init(),
            &client,
            &mut channels,
            &mut io,
            &mut stdin_rx,
            &mut sig_rx,
        )
        .await
        .expect("repl ctrl-c exit");
        client.close().await;
        assert_eq!(code, CliExitCode::Success);
        let err_text = stderr_buf.text();
        assert!(err_text.contains("Press Ctrl-C again or type `/exit` to quit."));
        assert!(err_text.contains("[interrupt] interrupting active turn"));
        assert!(err_text.contains("[exit] shutting down..."));
        server.await.expect("server");
    }

    #[tokio::test]
    async fn non_tty_repl_fail_closes_prompts_and_second_ctrl_c_during_interrupt_exits_130() {
        let (client_read, mut server_write) = tokio::io::duplex(32 * 1024);
        let (server_read, client_write) = tokio::io::duplex(32 * 1024);
        let (client, mut channels) = RpcClient::from_streams(client_read, client_write);

        let sid = SessionId::generate();
        let tid = TurnId::generate();
        let sid_c = sid.clone();
        let tid_c = tid.clone();

        let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel();
        let (sig_tx, mut sig_rx) = mpsc::unbounded_channel();
        let stderr_buf = SharedBuffer::default();
        let stderr_watch = stderr_buf.clone();

        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(server_read).lines();

            let r_create = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("{other:?}"),
            };
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    r_create.id,
                    serde_json::to_value(SessionCreateResult {
                        session_id: sid_c.clone(),
                        created_at_ms: 1,
                        approval_mode: WireApprovalMode::Ask,
                    })
                    .unwrap(),
                ))
                .unwrap(),
            )
            .await;

            stderr_watch.wait_for("hameo> ", 1).await;
            stdin_tx.send(StdinEvent::Line("go".to_owned())).unwrap();
            let r_t1 = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("{other:?}"),
            };
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    r_t1.id,
                    serde_json::to_value(TurnStartResult {
                        session_id: sid_c.clone(),
                        turn_id: tid_c.clone(),
                    })
                    .unwrap(),
                ))
                .unwrap(),
            )
            .await;

            // Server sends approval/request under non-interactive REPL -> must auto-deny.
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcRequest {
                    jsonrpc: JsonRpcVersion::V2_0,
                    id: RpcId::Number(11),
                    method: methods::APPROVAL_REQUEST.to_owned(),
                    params: Some(
                        serde_json::to_value(ApprovalRequestParams {
                            session_id: sid_c.clone(),
                            turn_id: tid_c.clone(),
                            step_id: StepId::generate(),
                            call_id: ToolCallId::generate(),
                            tool_name: "write_file".to_owned(),
                            summary: "write".to_owned(),
                            effect: EffectDeclaration {
                                effect_class: EffectClass::IdempotentWrite,
                                resource_scope: "workspace".to_owned(),
                                requires_idempotency_key: false,
                            },
                            suggested_scope: None,
                            timeout_ms: None,
                        })
                        .unwrap(),
                    ),
                })
                .unwrap(),
            )
            .await;

            let resp = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Response(r)) => r,
                other => panic!("{other:?}"),
            };
            let decision: WireApprovalDecision =
                serde_json::from_value(resp.result.unwrap()).unwrap();
            assert!(matches!(decision, WireApprovalDecision::Deny { .. }));

            // First Ctrl-C sends turn/interrupt, second Ctrl-C while still waiting forces exit 130.
            sig_tx.send(InterruptSignal::SigInt).unwrap();
            let r_int = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("{other:?}"),
            };
            assert_eq!(r_int.method, methods::TURN_INTERRUPT);
            stderr_watch
                .wait_for("[interrupt] interrupting active turn", 1)
                .await;
            sig_tx.send(InterruptSignal::SigInt).unwrap();
            let _ = lines.next_line().await;
        });

        let spec = ReplSpec {
            server: ServerLaunchSpec::default(),
            session_id: None,
        };
        let mut io = ReplIo::new(Vec::new(), stderr_buf.clone(), false);
        let code = run_repl_with_client(
            &spec,
            &sample_init(),
            &client,
            &mut channels,
            &mut io,
            &mut stdin_rx,
            &mut sig_rx,
        )
        .await
        .expect("forced interrupt exit");
        client.close().await;
        assert_eq!(code, CliExitCode::Interrupted);
        let err_text = stderr_buf.text();
        assert!(err_text.contains("[approval] auto-denied"));
        assert!(err_text.contains("forcing shutdown"));
        server.await.expect("server");
    }
}
