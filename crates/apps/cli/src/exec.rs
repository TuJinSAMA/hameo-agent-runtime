//! Headless single-turn execution driver (`hameo exec`) implementing Gate C3.

use std::collections::VecDeque;
use std::io::IsTerminal as _;
use std::io::Read;
use std::io::Write;

use hameo_protocol::JSON_RPC_METHOD_NOT_FOUND;
use hameo_protocol::wire::v1::SessionCreateParams;
use hameo_protocol::wire::v1::SessionLoadParams;
use hameo_protocol::wire::v1::TurnInterruptParams;
use hameo_protocol::wire::v1::TurnStartParams;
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
use crate::cli::ExecPromptSource;
use crate::cli::ExecSpec;
use crate::error::CliError;
use crate::error::CliExitCode;
use crate::render::ExecRenderer;
use crate::rpc::ClientInboundEvent;
use crate::rpc::ConnectedServer;
use crate::rpc::RpcChannels;
use crate::rpc::RpcClient;
use crate::rpc::ServerInboundRequest;

/// I/O sinks and prompt policy injected into [`run_exec_with_client`].
pub struct ExecIo<WOut, WErr> {
    pub stdout: WOut,
    pub stderr: WErr,
    pub approval_policy: ApprovalPromptPolicy,
    pub stdin_lines: Option<mpsc::UnboundedReceiver<StdinEvent>>,
    pub lazy_stdin: bool,
}

impl<WOut, WErr> ExecIo<WOut, WErr> {
    /// Constructs an [`ExecIo`] with the supplied writers and fail-closed prompt policy.
    #[must_use]
    pub const fn new(
        stdout: WOut,
        stderr: WErr,
        approval_policy: ApprovalPromptPolicy,
        stdin_lines: Option<mpsc::UnboundedReceiver<StdinEvent>>,
        lazy_stdin: bool,
    ) -> Self {
        Self {
            stdout,
            stderr,
            approval_policy,
            stdin_lines,
            lazy_stdin,
        }
    }
}

enum ActivePrompt {
    Approval(PendingApprovalPrompt),
    Input(PendingInputPrompt),
}

/// Resolves the prompt text from an inline argument or `stdin_reader`, returning
/// `(prompt_text, prompt_came_from_stdin)`.
///
/// # Errors
/// Returns [`CliError::Io`] if reading `stdin_reader` fails, or [`CliError::InvalidCliArgs`]
/// (exit code `2`) if `stdin_reader` yields empty or whitespace-only text.
pub fn resolve_prompt_text<R: Read>(
    source: &ExecPromptSource,
    stdin_reader: &mut R,
) -> Result<(String, bool), CliError> {
    match source {
        ExecPromptSource::Inline(text) => Ok((text.clone(), false)),
        ExecPromptSource::Stdin => {
            let mut buf = String::new();
            stdin_reader.read_to_string(&mut buf)?;
            if buf.trim().is_empty() {
                return Err(CliError::InvalidCliArgs(
                    "exec prompt from stdin must not be empty".to_owned(),
                ));
            }
            Ok((buf, true))
        }
    }
}

/// Executes one headless `hameo exec` invocation end-to-end against an initialized server.
///
/// Guarantees zero-orphan server shutdown before returning the Gate C3 [`CliExitCode`].
#[must_use]
pub async fn run_exec(spec: ExecSpec) -> CliExitCode {
    let (prompt_text, prompt_from_stdin) = {
        let stdin = std::io::stdin();
        let mut guard = stdin.lock();
        match resolve_prompt_text(&spec.prompt, &mut guard) {
            Ok(res) => res,
            Err(err) => {
                eprintln!("hameo: {err}");
                return err.exit_code();
            }
        }
    };

    let mut interrupt_rx = spawn_signal_listener();
    let policy = ApprovalPromptPolicy::for_exec(
        std::io::stdin().is_terminal(),
        std::io::stderr().is_terminal(),
        spec.json,
        prompt_from_stdin,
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
        ..
    } = server;

    let mut io = ExecIo::new(std::io::stdout(), std::io::stderr(), policy, None, true);
    let outcome = run_exec_with_client(
        &spec,
        prompt_text,
        &client,
        &mut channels,
        &mut io,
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

/// Core testable headless execution loop running over an already-initialized [`RpcClient`].
///
/// # Errors
/// Returns [`CliError`] for connection/protocol violations, RPC errors, `AwaitingReconcile`
/// pre-checks on `--session`, `SIGINT`/`SIGTERM` cancellation, or I/O failures.
pub async fn run_exec_with_client<WOut: Write, WErr: Write>(
    spec: &ExecSpec,
    prompt_text: String,
    client: &RpcClient,
    channels: &mut RpcChannels,
    io: &mut ExecIo<WOut, WErr>,
    interrupt_rx: &mut mpsc::UnboundedReceiver<InterruptSignal>,
) -> Result<CliExitCode, CliError> {
    let session_id = match &spec.session_id {
        Some(existing) => {
            let loaded = client
                .session_load(&SessionLoadParams {
                    session_id: existing.clone(),
                    from_seq: None,
                })
                .await?;
            if !loaded.unsettled_effects.is_empty() {
                return Err(CliError::AwaitingReconcile {
                    session_id: existing.clone(),
                    unsettled_count: loaded.unsettled_effects.len(),
                });
            }
            existing.clone()
        }
        None => {
            client
                .session_create(&SessionCreateParams {
                    session_id: None,
                    title: None,
                    approval_mode: spec.server.approval_mode,
                })
                .await?
                .session_id
        }
    };

    let started = client
        .turn_start(&TurnStartParams {
            session_id: session_id.clone(),
            turn_id: None,
            input: vec![WireContentPart::Text { text: prompt_text }],
            approval_mode: spec.server.approval_mode,
            model_override: None,
        })
        .await?;
    let turn_id = started.turn_id;

    let mut renderer = ExecRenderer::new(turn_id.clone(), spec.json);
    let mut interrupt_sent = false;
    let mut interrupt_closed = false;
    let mut pending_prompt: Option<ActivePrompt> = None;
    let mut queued_requests: VecDeque<ServerInboundRequest> = VecDeque::new();

    loop {
        tokio::select! {
            maybe_event = channels.events.recv() => {
                match maybe_event {
                    Some(ClientInboundEvent::SessionEvent(notif)) => {
                        if let Some(outcome) = renderer.handle_notification(&notif, &mut io.stdout, &mut io.stderr)? {
                            return Ok(outcome.exit_code);
                        }
                    }
                    Some(ClientInboundEvent::UnknownNotification { .. }) => {}
                    Some(ClientInboundEvent::ProtocolViolation { detail, .. }) => {
                        return Err(CliError::ProtocolViolation { detail });
                    }
                    Some(ClientInboundEvent::Disconnected) | None => {
                        return Err(CliError::ServerDisconnected {
                            detail: "server disconnected before turn ended".to_owned(),
                        });
                    }
                }
            }
            maybe_req = channels.requests.recv() => {
                if let Some(req) = maybe_req {
                    handle_inbound_request(
                        req,
                        client,
                        io,
                        &mut pending_prompt,
                        &mut queued_requests,
                    )?;
                }
            }
            maybe_line = recv_stdin_opt(&mut io.stdin_lines), if pending_prompt.is_some() && io.stdin_lines.is_some() => {
                match maybe_line {
                    Some(StdinEvent::Line(line)) => {
                        advance_active_prompt(
                            &line,
                            client,
                            io,
                            &mut pending_prompt,
                            &mut queued_requests,
                        )?;
                    }
                    Some(StdinEvent::Eof) | None => {
                        fail_close_pending_and_queued(
                            "stdin reached EOF",
                            client,
                            &mut io.stderr,
                            &mut pending_prompt,
                            &mut queued_requests,
                        )?;
                        io.stdin_lines = None;
                        io.approval_policy = ApprovalPromptPolicy::non_interactive("stdin reached EOF");
                    }
                }
            }
            maybe_sig = interrupt_rx.recv(), if !interrupt_closed => {
                match maybe_sig {
                    None => {
                        interrupt_closed = true;
                    }
                    Some(InterruptSignal::SigInt) => {
                        if !interrupt_sent {
                            interrupt_sent = true;
                            writeln!(io.stderr, "[interrupt] cancelling turn...")?;
                            io.stderr.flush()?;
                            let taken = pending_prompt.take();
                            spawn_turn_interrupt(
                                client.clone(),
                                session_id.clone(),
                                turn_id.clone(),
                                taken,
                                &mut queued_requests,
                                "interrupted by SIGINT",
                            );
                        } else {
                            return Err(CliError::Interrupted);
                        }
                    }
                    Some(InterruptSignal::SigTerm) => {
                        let taken = pending_prompt.take();
                        spawn_turn_interrupt(
                            client.clone(),
                            session_id.clone(),
                            turn_id.clone(),
                            taken,
                            &mut queued_requests,
                            "interrupted by SIGTERM",
                        );
                        return Err(CliError::Interrupted);
                    }
                }
            }
        }
    }
}

async fn recv_stdin_opt(
    opt: &mut Option<mpsc::UnboundedReceiver<StdinEvent>>,
) -> Option<StdinEvent> {
    match opt.as_mut() {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

fn handle_inbound_request<WOut: Write, WErr: Write>(
    req: ServerInboundRequest,
    client: &RpcClient,
    io: &mut ExecIo<WOut, WErr>,
    pending_prompt: &mut Option<ActivePrompt>,
    queued_requests: &mut VecDeque<ServerInboundRequest>,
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

    if !io.approval_policy.interactive {
        reply_non_interactive(
            req,
            client,
            &mut io.stderr,
            &io.approval_policy.non_interactive_reason,
        )?;
        return Ok(());
    }

    if pending_prompt.is_none() {
        activate_request(req, client, io, pending_prompt)?;
    } else {
        queued_requests.push_back(req);
    }
    Ok(())
}

fn activate_request<WOut: Write, WErr: Write>(
    req: ServerInboundRequest,
    client: &RpcClient,
    io: &mut ExecIo<WOut, WErr>,
    pending_prompt: &mut Option<ActivePrompt>,
) -> Result<(), CliError> {
    if io.stdin_lines.is_none() && io.lazy_stdin {
        io.stdin_lines = Some(spawn_stdin_reader());
    }
    if io.stdin_lines.is_none() {
        reply_non_interactive(req, client, &mut io.stderr, "stdin reader unavailable")?;
        return Ok(());
    }

    match req {
        ServerInboundRequest::Approval { id, params } => {
            let prompt = PendingApprovalPrompt::new(id, params);
            write!(io.stderr, "{}", prompt.initial_prompt())?;
            io.stderr.flush()?;
            *pending_prompt = Some(ActivePrompt::Approval(prompt));
        }
        ServerInboundRequest::Input { id, params } => {
            let prompt = PendingInputPrompt::new(id, params);
            write!(io.stderr, "{}", prompt.initial_prompt())?;
            io.stderr.flush()?;
            *pending_prompt = Some(ActivePrompt::Input(prompt));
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

fn advance_active_prompt<WOut: Write, WErr: Write>(
    line: &str,
    client: &RpcClient,
    io: &mut ExecIo<WOut, WErr>,
    pending_prompt: &mut Option<ActivePrompt>,
    queued_requests: &mut VecDeque<ServerInboundRequest>,
) -> Result<(), CliError> {
    let Some(mut active) = pending_prompt.take() else {
        return Ok(());
    };
    match active {
        ActivePrompt::Approval(ref mut approval) => match approval.handle_line(line) {
            PromptInputOutcome::Continue(follow_up) => {
                write!(io.stderr, "{follow_up}")?;
                io.stderr.flush()?;
                *pending_prompt = Some(active);
                return Ok(());
            }
            PromptInputOutcome::Resolved(decision) => {
                let id = approval.id().clone();
                let _ = client.respond_approval(id, &decision);
            }
        },
        ActivePrompt::Input(ref input) => {
            let result = input.handle_line(line);
            let _ = client.respond_input(input.id().clone(), &result);
        }
    }

    while let Some(next) = queued_requests.pop_front() {
        if !io.approval_policy.interactive {
            reply_non_interactive(
                next,
                client,
                &mut io.stderr,
                &io.approval_policy.non_interactive_reason,
            )?;
        } else {
            activate_request(next, client, io, pending_prompt)?;
            if pending_prompt.is_some() {
                break;
            }
        }
    }
    Ok(())
}

fn reply_non_interactive<WErr: Write>(
    req: ServerInboundRequest,
    client: &RpcClient,
    stderr: &mut WErr,
    reason: &str,
) -> Result<(), CliError> {
    match req {
        ServerInboundRequest::Approval { id, params } => {
            let decision = fail_closed_deny(reason);
            let _ = client.respond_approval(id, &decision);
            writeln!(
                stderr,
                "[approval] auto-denied `{}` ({reason})",
                params.tool_name
            )?;
            stderr.flush()?;
        }
        ServerInboundRequest::Input { id, .. } => {
            let cancel = fail_closed_cancel(reason);
            let _ = client.respond_input(id, &cancel);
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

fn fail_close_pending_and_queued<WErr: Write>(
    reason: &str,
    client: &RpcClient,
    stderr: &mut WErr,
    pending_prompt: &mut Option<ActivePrompt>,
    queued_requests: &mut VecDeque<ServerInboundRequest>,
) -> Result<(), CliError> {
    if let Some(active) = pending_prompt.take() {
        match active {
            ActivePrompt::Approval(approval) => {
                let _ = client.respond_approval(approval.id().clone(), &fail_closed_deny(reason));
                writeln!(
                    stderr,
                    "\n[approval] denied `{}` ({reason})",
                    approval.params().tool_name
                )?;
            }
            ActivePrompt::Input(input) => {
                let _ = client.respond_input(input.id().clone(), &fail_closed_cancel(reason));
                writeln!(stderr, "\n[input] cancelled ({reason})")?;
            }
        }
        stderr.flush()?;
    }
    while let Some(queued) = queued_requests.pop_front() {
        reply_non_interactive(queued, client, stderr, reason)?;
    }
    Ok(())
}

fn spawn_turn_interrupt(
    client: RpcClient,
    session_id: hameo_protocol::SessionId,
    turn_id: hameo_protocol::TurnId,
    taken_prompt: Option<ActivePrompt>,
    queued_requests: &mut VecDeque<ServerInboundRequest>,
    reason: &str,
) {
    let pending_input_id = match taken_prompt {
        Some(ActivePrompt::Input(inp)) => Some(inp.id().clone()),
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
    use std::io::Cursor;

    use hameo_protocol::EffectClass;
    use hameo_protocol::EffectDeclaration;
    use hameo_protocol::EffectId;
    use hameo_protocol::EffectState;
    use hameo_protocol::ErrorCode;
    use hameo_protocol::EventSeq;
    use hameo_protocol::FailureKind;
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
    use hameo_protocol::wire::v1::InputRequestParams;
    use hameo_protocol::wire::v1::InputRequestResult;
    use hameo_protocol::wire::v1::KnownSessionEventNotification;
    use hameo_protocol::wire::v1::KnownSessionEventPayload;
    use hameo_protocol::wire::v1::KnownStreamDelta;
    use hameo_protocol::wire::v1::SessionCreateResult;
    use hameo_protocol::wire::v1::SessionLoadResult;
    use hameo_protocol::wire::v1::TurnInterruptResult;
    use hameo_protocol::wire::v1::TurnStartResult;
    use hameo_protocol::wire::v1::WireApprovalDecision;
    use hameo_protocol::wire::v1::WireApprovalMode;
    use hameo_protocol::wire::v1::WireContentPart;
    use hameo_protocol::wire::v1::WireFinishReason;
    use hameo_protocol::wire::v1::WireMessage;
    use hameo_protocol::wire::v1::WireRole;
    use hameo_protocol::wire::v1::WireSessionEvent;
    use hameo_protocol::wire::v1::WireSessionEventNotification;
    use hameo_protocol::wire::v1::WireSessionEventPayload;
    use hameo_protocol::wire::v1::WireSessionSummary;
    use hameo_protocol::wire::v1::WireTokenUsage;
    use hameo_protocol::wire::v1::WireTurnTerminal;
    use hameo_protocol::wire::v1::WireUnsettledEffectSummary;
    use hameo_protocol::wire::v1::WireVerificationFinding;
    use hameo_protocol::wire::v1::WireVisibilityScope;
    use hameo_protocol::wire::v1::methods;
    use hameo_protocol::wire::v1::rpc_error_with_data;
    use serde_json::Map;
    use serde_json::Value;
    use serde_json::json;
    use tokio::io::AsyncBufReadExt as _;
    use tokio::io::AsyncWriteExt as _;
    use tokio::io::BufReader;
    use tokio::sync::mpsc;

    use super::ExecIo;
    use super::resolve_prompt_text;
    use super::run_exec_with_client;
    use crate::approval_prompt::ApprovalPromptPolicy;
    use crate::approval_prompt::InterruptSignal;
    use crate::approval_prompt::StdinEvent;
    use crate::cli::ExecPromptSource;
    use crate::cli::ExecSpec;
    use crate::cli::ServerLaunchSpec;
    use crate::error::CliExitCode;
    use crate::rpc::RpcClient;

    fn exec_spec(json: bool, session_id: Option<SessionId>) -> ExecSpec {
        ExecSpec {
            server: ServerLaunchSpec::default(),
            prompt: ExecPromptSource::Inline("hi".to_owned()),
            session_id,
            json,
        }
    }

    async fn write_frame(writer: &mut tokio::io::DuplexStream, value: &Value) {
        let mut line = serde_json::to_string(value).expect("encode json");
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

    fn persisted_event_frame(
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
    fn resolves_prompt_from_stdin_and_rejects_empty_stdin_with_exit_2() {
        let mut empty = Cursor::new("   \n\t");
        let err = resolve_prompt_text(&ExecPromptSource::Stdin, &mut empty)
            .expect_err("empty stdin must fail");
        assert_eq!(err.exit_code(), CliExitCode::UsageOrConfig);

        let mut piped = Cursor::new("analyze Cargo.toml");
        let (text, from_stdin) =
            resolve_prompt_text(&ExecPromptSource::Stdin, &mut piped).expect("valid stdin");
        assert_eq!(text, "analyze Cargo.toml");
        assert!(from_stdin);

        let mut unused = Cursor::new("");
        let (inline, inline_from_stdin) =
            resolve_prompt_text(&ExecPromptSource::Inline("hi".to_owned()), &mut unused)
                .expect("inline");
        assert_eq!(inline, "hi");
        assert!(!inline_from_stdin);
    }

    async fn run_terminal_case(
        terminal: WireTurnTerminal,
        final_state: TurnState,
        json_mode: bool,
    ) -> (CliExitCode, String, String) {
        let (client_read, mut server_write) = tokio::io::duplex(32 * 1024);
        let (server_read, client_write) = tokio::io::duplex(32 * 1024);
        let (client, mut channels) = RpcClient::from_streams(client_read, client_write);

        let session_id = SessionId::generate();
        let turn_id = TurnId::generate();
        let sid = session_id.clone();
        let tid = turn_id.clone();

        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(server_read).lines();
            let create_req = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(req)) => req,
                other => panic!("unexpected create: {other:?}"),
            };
            assert_eq!(create_req.method, methods::SESSION_CREATE);
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    create_req.id,
                    serde_json::to_value(SessionCreateResult {
                        session_id: sid.clone(),
                        created_at_ms: 10,
                        approval_mode: WireApprovalMode::Ask,
                    })
                    .unwrap(),
                ))
                .unwrap(),
            )
            .await;

            let start_req = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(req)) => req,
                other => panic!("unexpected start: {other:?}"),
            };
            assert_eq!(start_req.method, methods::TURN_START);
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    start_req.id,
                    serde_json::to_value(TurnStartResult {
                        session_id: sid.clone(),
                        turn_id: tid.clone(),
                    })
                    .unwrap(),
                ))
                .unwrap(),
            )
            .await;

            let step_id = StepId::generate();
            let delta =
                WireSessionEventNotification::from(KnownSessionEventNotification::StreamDelta {
                    session_id: sid.clone(),
                    turn_id: tid.clone(),
                    step_id: step_id.clone(),
                    delta: KnownStreamDelta::Text {
                        delta: "ephemeral stream text".to_owned(),
                    }
                    .into(),
                });
            write_frame(&mut server_write, &notif_frame(&delta)).await;

            // Unknown notification (P6).
            let mut unknown_map = Map::new();
            unknown_map.insert("x".to_owned(), json!(1));
            write_frame(
                &mut server_write,
                &notif_frame(&WireSessionEventNotification::Unknown {
                    kind: "custom_v1_ext".to_owned(),
                    payload: unknown_map,
                }),
            )
            .await;

            let ended = persisted_event_frame(
                &sid,
                1,
                KnownSessionEventPayload::TurnEnded {
                    turn_id: tid,
                    final_state,
                    reason: "terminal".to_owned(),
                    terminal: Some(terminal),
                    steps_executed: Some(1),
                    verification_attempts: Some(1),
                    usage: Some(WireTokenUsage {
                        input_tokens: 7,
                        output_tokens: 3,
                        cached_input_tokens: None,
                    }),
                }
                .into(),
            );
            write_frame(&mut server_write, &ended).await;
        });

        let mut io = ExecIo::new(
            Vec::new(),
            Vec::new(),
            ApprovalPromptPolicy::non_interactive("test"),
            None,
            false,
        );
        let (_sig_tx, mut sig_rx) = mpsc::unbounded_channel();
        let code = run_exec_with_client(
            &exec_spec(json_mode, None),
            "hello".to_owned(),
            &client,
            &mut channels,
            &mut io,
            &mut sig_rx,
        )
        .await
        .expect("run_exec_with_client");

        server.await.expect("server join");
        (
            code,
            String::from_utf8_lossy(&io.stdout).into_owned(),
            String::from_utf8_lossy(&io.stderr).into_owned(),
        )
    }

    #[tokio::test]
    async fn covers_exit_codes_0_1_3_4_5_and_stream_separation_including_json_p6() {
        // 0: VerifiedComplete (text mode)
        let (code0, out0, err0) = run_terminal_case(
            WireTurnTerminal::VerifiedComplete {
                message: Some(WireMessage {
                    role: WireRole::Assistant,
                    parts: vec![WireContentPart::Text {
                        text: "final answer".to_owned(),
                    }],
                }),
            },
            TurnState::VerifiedComplete,
            false,
        )
        .await;
        assert_eq!(code0, CliExitCode::Success);
        assert_eq!(out0, "final answer\n");
        assert!(err0.contains("[usage]"));

        // 0: VerifiedComplete (--json mode) -> stdout strictly NDJSON including P6 unknown
        let (code_json, out_json, _) = run_terminal_case(
            WireTurnTerminal::VerifiedComplete { message: None },
            TurnState::VerifiedComplete,
            true,
        )
        .await;
        assert_eq!(code_json, CliExitCode::Success);
        let lines: Vec<&str> = out_json.lines().collect();
        assert_eq!(lines.len(), 3);
        for line in &lines {
            let parsed: WireSessionEventNotification =
                serde_json::from_str(line).expect("each stdout line in --json must be NDJSON");
            let _ = parsed;
        }
        assert!(out_json.contains("custom_v1_ext"));

        // 1: Failed
        let (code1, out1, err1) = run_terminal_case(
            WireTurnTerminal::Failed {
                reason: "provider error".to_owned(),
                error: None,
            },
            TurnState::Failed,
            false,
        )
        .await;
        assert_eq!(code1, CliExitCode::Failed);
        assert!(out1.is_empty());
        assert!(err1.contains("provider error"));

        // 3: VerificationFailed
        let (code3, out3, err3) = run_terminal_case(
            WireTurnTerminal::VerificationFailed {
                summary: "truncated stream".to_owned(),
                findings: vec![WireVerificationFinding {
                    verifier_id: "response_not_truncated".to_owned(),
                    verdict: hameo_protocol::VerificationVerdict::Failed,
                    message: "missing completed".to_owned(),
                    evidence: None,
                }],
            },
            TurnState::VerificationFailed,
            false,
        )
        .await;
        assert_eq!(code3, CliExitCode::VerificationFailed);
        assert!(out3.is_empty());
        assert!(err3.contains("[verify failed] truncated stream"));

        // 4: AwaitingReconcile
        let (code4, out4, _) = run_terminal_case(
            WireTurnTerminal::AwaitingReconcile {
                unsettled_effect_ids: vec![EffectId::generate()],
            },
            TurnState::AwaitingReconcile,
            false,
        )
        .await;
        assert_eq!(code4, CliExitCode::AwaitingReconcile);
        assert!(out4.is_empty());

        // 5: MaxStepsReached
        let (code5, out5, _) = run_terminal_case(
            WireTurnTerminal::MaxStepsReached { steps_executed: 12 },
            TurnState::Failed,
            false,
        )
        .await;
        assert_eq!(code5, CliExitCode::MaxStepsReached);
        assert!(out5.is_empty());
    }

    #[tokio::test]
    async fn resumes_session_blocks_on_unsettled_effects_4_and_handles_sigint_130() {
        // Case A: --session with unsettled_effects immediately returns exit code 4 before turn/start.
        let (client_read, mut server_write) = tokio::io::duplex(16 * 1024);
        let (server_read, client_write) = tokio::io::duplex(16 * 1024);
        let (client, mut channels) = RpcClient::from_streams(client_read, client_write);
        let session_id = SessionId::generate();
        let sid = session_id.clone();

        let server_a = tokio::spawn(async move {
            let mut lines = BufReader::new(server_read).lines();
            let req = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("expected session/load: {other:?}"),
            };
            assert_eq!(req.method, methods::SESSION_LOAD);
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    req.id,
                    serde_json::to_value(SessionLoadResult {
                        session: WireSessionSummary {
                            session_id: sid,
                            title: None,
                            created_at_ms: 1,
                            updated_at_ms: 2,
                            event_count: 5,
                            turn_count: 1,
                            last_turn_state: Some(TurnState::AwaitingReconcile),
                            usage: WireTokenUsage::default(),
                        },
                        head_seq: Some(EventSeq::new(4)),
                        replayed_count: 0,
                        active_turn_id: Some(TurnId::generate()),
                        unsettled_effects: vec![WireUnsettledEffectSummary {
                            turn_id: TurnId::generate(),
                            effect_id: EffectId::generate(),
                            call_id: ToolCallId::generate(),
                            tool_name: "deploy".to_owned(),
                            state: EffectState::UnknownOutcome,
                            declaration: EffectDeclaration {
                                effect_class: EffectClass::NonIdempotentExternal,
                                resource_scope: "prod".to_owned(),
                                requires_idempotency_key: true,
                            },
                        }],
                    })
                    .unwrap(),
                ))
                .unwrap(),
            )
            .await;
            assert!(lines.next_line().await.unwrap().is_none());
        });

        let mut io = ExecIo::new(
            Vec::new(),
            Vec::new(),
            ApprovalPromptPolicy::non_interactive("test"),
            None,
            false,
        );
        let (_tx, mut rx) = mpsc::unbounded_channel();
        let err = run_exec_with_client(
            &exec_spec(false, Some(session_id)),
            "continue".to_owned(),
            &client,
            &mut channels,
            &mut io,
            &mut rx,
        )
        .await
        .expect_err("unsettled effects must return AwaitingReconcile");
        assert_eq!(err.exit_code(), CliExitCode::AwaitingReconcile);
        client.close().await;
        server_a.await.expect("server_a");

        // Case B: SIGINT triggers turn/interrupt and returns 130 upon TurnEnded(Interrupted).
        let (client_read, mut server_write) = tokio::io::duplex(16 * 1024);
        let (server_read, client_write) = tokio::io::duplex(16 * 1024);
        let (client, mut channels) = RpcClient::from_streams(client_read, client_write);
        let sid2 = SessionId::generate();
        let tid2 = TurnId::generate();
        let sid2_c = sid2.clone();
        let tid2_c = tid2.clone();
        let (sig_tx, mut sig_rx) = mpsc::unbounded_channel();

        let server_b = tokio::spawn(async move {
            let mut lines = BufReader::new(server_read).lines();
            let c_req = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("{other:?}"),
            };
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    c_req.id,
                    serde_json::to_value(SessionCreateResult {
                        session_id: sid2_c.clone(),
                        created_at_ms: 1,
                        approval_mode: WireApprovalMode::Ask,
                    })
                    .unwrap(),
                ))
                .unwrap(),
            )
            .await;

            let s_req = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("{other:?}"),
            };
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    s_req.id,
                    serde_json::to_value(TurnStartResult {
                        session_id: sid2_c.clone(),
                        turn_id: tid2_c.clone(),
                    })
                    .unwrap(),
                ))
                .unwrap(),
            )
            .await;

            sig_tx.send(InterruptSignal::SigInt).expect("send sigint");

            let int_req = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("expected turn/interrupt: {other:?}"),
            };
            assert_eq!(int_req.method, methods::TURN_INTERRUPT);
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    int_req.id,
                    serde_json::to_value(TurnInterruptResult {
                        session_id: sid2_c.clone(),
                        turn_id: tid2_c.clone(),
                        accepted: true,
                    })
                    .unwrap(),
                ))
                .unwrap(),
            )
            .await;

            write_frame(
                &mut server_write,
                &persisted_event_frame(
                    &sid2_c,
                    1,
                    KnownSessionEventPayload::TurnEnded {
                        turn_id: tid2_c,
                        final_state: TurnState::Interrupted,
                        reason: "cancelled".to_owned(),
                        terminal: Some(WireTurnTerminal::Interrupted {
                            reason: "cancelled".to_owned(),
                        }),
                        steps_executed: Some(0),
                        verification_attempts: None,
                        usage: None,
                    }
                    .into(),
                ),
            )
            .await;
        });

        let mut io2 = ExecIo::new(
            Vec::new(),
            Vec::new(),
            ApprovalPromptPolicy::non_interactive("test"),
            None,
            false,
        );
        let code = run_exec_with_client(
            &exec_spec(false, None),
            "slow".to_owned(),
            &client,
            &mut channels,
            &mut io2,
            &mut sig_rx,
        )
        .await
        .expect("sigint settles");
        assert_eq!(code, CliExitCode::Interrupted);
        server_b.await.expect("server_b");
    }

    #[tokio::test]
    async fn non_tty_fail_closes_approval_and_input_and_protocol_violation_returns_exit_6() {
        let (client_read, mut server_write) = tokio::io::duplex(16 * 1024);
        let (server_read, client_write) = tokio::io::duplex(16 * 1024);
        let (client, mut channels) = RpcClient::from_streams(client_read, client_write);
        let sid = SessionId::generate();
        let tid = TurnId::generate();
        let sid_c = sid.clone();
        let tid_c = tid.clone();

        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(server_read).lines();
            let c_req = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("{other:?}"),
            };
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    c_req.id,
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

            let s_req = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("{other:?}"),
            };
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    s_req.id,
                    serde_json::to_value(TurnStartResult {
                        session_id: sid_c.clone(),
                        turn_id: tid_c.clone(),
                    })
                    .unwrap(),
                ))
                .unwrap(),
            )
            .await;

            // Server sends approval/request -> must be auto-denied.
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcRequest {
                    jsonrpc: JsonRpcVersion::V2_0,
                    id: RpcId::String("srv-app-1".to_owned()),
                    method: methods::APPROVAL_REQUEST.to_owned(),
                    params: Some(
                        serde_json::to_value(ApprovalRequestParams {
                            session_id: sid_c.clone(),
                            turn_id: tid_c.clone(),
                            step_id: StepId::generate(),
                            call_id: ToolCallId::generate(),
                            tool_name: "write_file".to_owned(),
                            summary: "write a.txt".to_owned(),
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

            let app_resp = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Response(r)) => r,
                other => panic!("{other:?}"),
            };
            let decision: WireApprovalDecision =
                serde_json::from_value(app_resp.result.expect("result")).expect("decision");
            assert!(matches!(decision, WireApprovalDecision::Deny { .. }));

            // Server sends input/request -> must be auto-cancelled.
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcRequest {
                    jsonrpc: JsonRpcVersion::V2_0,
                    id: RpcId::String("srv-inp-1".to_owned()),
                    method: methods::INPUT_REQUEST.to_owned(),
                    params: Some(
                        serde_json::to_value(InputRequestParams {
                            session_id: sid_c.clone(),
                            turn_id: tid_c,
                            step_id: None,
                            request_id: "r1".to_owned(),
                            prompt: "token?".to_owned(),
                            choices: Vec::new(),
                            sensitive: true,
                            timeout_ms: None,
                        })
                        .unwrap(),
                    ),
                })
                .unwrap(),
            )
            .await;

            let inp_resp = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Response(r)) => r,
                other => panic!("{other:?}"),
            };
            let inp_res: InputRequestResult =
                serde_json::from_value(inp_resp.result.expect("result")).expect("input res");
            assert!(matches!(inp_res, InputRequestResult::Cancelled { .. }));

            // Polluted stdout frame violating P8 -> client must return exit code 6.
            server_write
                .write_all(b"INFO rogue stdout log\n")
                .await
                .unwrap();
            server_write.flush().await.unwrap();
        });

        let mut io = ExecIo::new(
            Vec::new(),
            Vec::new(),
            ApprovalPromptPolicy::for_exec(false, false, false, false),
            None,
            false,
        );
        let (_tx, mut rx) = mpsc::unbounded_channel();
        let err = run_exec_with_client(
            &exec_spec(false, None),
            "hello".to_owned(),
            &client,
            &mut channels,
            &mut io,
            &mut rx,
        )
        .await
        .expect_err("stdout pollution must fail with code 6");
        assert_eq!(err.exit_code(), CliExitCode::ServerConnection);
        server.await.expect("server");
    }

    #[tokio::test]
    async fn interactive_tty_exec_answers_approval_and_maps_rpc_error_codes() {
        let (client_read, mut server_write) = tokio::io::duplex(16 * 1024);
        let (server_read, client_write) = tokio::io::duplex(16 * 1024);
        let (client, mut channels) = RpcClient::from_streams(client_read, client_write);
        let sid = SessionId::generate();
        let tid = TurnId::generate();
        let sid_c = sid.clone();
        let tid_c = tid.clone();
        let (stdin_tx, stdin_rx) = mpsc::unbounded_channel();

        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(server_read).lines();
            let c_req = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("{other:?}"),
            };
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    c_req.id,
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

            let s_req = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("{other:?}"),
            };
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    s_req.id,
                    serde_json::to_value(TurnStartResult {
                        session_id: sid_c.clone(),
                        turn_id: tid_c.clone(),
                    })
                    .unwrap(),
                ))
                .unwrap(),
            )
            .await;

            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcRequest {
                    jsonrpc: JsonRpcVersion::V2_0,
                    id: RpcId::Number(99),
                    method: methods::APPROVAL_REQUEST.to_owned(),
                    params: Some(
                        serde_json::to_value(ApprovalRequestParams {
                            session_id: sid_c.clone(),
                            turn_id: tid_c.clone(),
                            step_id: StepId::generate(),
                            call_id: ToolCallId::generate(),
                            tool_name: "write_file".to_owned(),
                            summary: "write out.txt".to_owned(),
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

            stdin_tx.send(StdinEvent::Line("o".to_owned())).unwrap();

            let app_resp = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Response(r)) => r,
                other => panic!("{other:?}"),
            };
            let decision: WireApprovalDecision =
                serde_json::from_value(app_resp.result.unwrap()).unwrap();
            assert_eq!(decision, WireApprovalDecision::AllowOnce);

            // Emit AssistantOutput without message inside VerifiedComplete to verify fallback extraction.
            write_frame(
                &mut server_write,
                &persisted_event_frame(
                    &sid_c,
                    1,
                    KnownSessionEventPayload::AssistantOutput {
                        turn_id: tid_c.clone(),
                        step_id: StepId::generate(),
                        message: WireMessage {
                            role: WireRole::Assistant,
                            parts: vec![WireContentPart::Text {
                                text: "written ok".to_owned(),
                            }],
                        },
                        reasoning: None,
                        refusal: None,
                        provider_response_id: None,
                        usage: None,
                        finish_reason: WireFinishReason::Stop,
                    }
                    .into(),
                ),
            )
            .await;

            write_frame(
                &mut server_write,
                &persisted_event_frame(
                    &sid_c,
                    2,
                    KnownSessionEventPayload::TurnEnded {
                        turn_id: tid_c,
                        final_state: TurnState::VerifiedComplete,
                        reason: "ok".to_owned(),
                        terminal: Some(WireTurnTerminal::VerifiedComplete { message: None }),
                        steps_executed: Some(1),
                        verification_attempts: Some(1),
                        usage: None,
                    }
                    .into(),
                ),
            )
            .await;
        });

        let mut io = ExecIo::new(
            Vec::new(),
            Vec::new(),
            ApprovalPromptPolicy::interactive(),
            Some(stdin_rx),
            false,
        );
        let (_tx, mut rx) = mpsc::unbounded_channel();
        let code = run_exec_with_client(
            &exec_spec(false, None),
            "write".to_owned(),
            &client,
            &mut channels,
            &mut io,
            &mut rx,
        )
        .await
        .expect("interactive exec");
        assert_eq!(code, CliExitCode::Success);
        assert_eq!(String::from_utf8_lossy(&io.stdout), "written ok\n");
        server.await.expect("server");

        // Also check -32011 VerificationFailed RPC error mapping.
        let (client_read, mut server_write) = tokio::io::duplex(4 * 1024);
        let (server_read, client_write) = tokio::io::duplex(4 * 1024);
        let (client, mut channels) = RpcClient::from_streams(client_read, client_write);
        let server_err = tokio::spawn(async move {
            let mut lines = BufReader::new(server_read).lines();
            let req = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("{other:?}"),
            };
            let resp = rpc_error_with_data(
                Some(req.id),
                ErrorCode::VerificationFailed,
                FailureKind::VerificationFailed,
                "gate rejected",
                None,
            );
            write_frame(&mut server_write, &serde_json::to_value(resp).unwrap()).await;
        });
        let mut io_err = ExecIo::new(
            Vec::new(),
            Vec::new(),
            ApprovalPromptPolicy::non_interactive("test"),
            None,
            false,
        );
        let (_tx2, mut rx2) = mpsc::unbounded_channel();
        let rpc_err = run_exec_with_client(
            &exec_spec(false, None),
            "fail".to_owned(),
            &client,
            &mut channels,
            &mut io_err,
            &mut rx2,
        )
        .await
        .expect_err("rpc error");
        assert_eq!(rpc_err.exit_code(), CliExitCode::VerificationFailed);
        server_err.await.expect("server_err");
    }
}
