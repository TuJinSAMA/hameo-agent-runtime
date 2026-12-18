//! Built-in REPL slash command parser and executor (including `/reconcile`).

use std::collections::HashMap;
use std::io::Write;

use hameo_protocol::EffectId;
use hameo_protocol::ReconcileOutcome;
use hameo_protocol::SessionId;
use hameo_protocol::TurnId;
use hameo_protocol::wire::v1::EffectResolveParams;
use hameo_protocol::wire::v1::SessionCreateParams;
use hameo_protocol::wire::v1::SessionListParams;
use hameo_protocol::wire::v1::SessionLoadParams;
use hameo_protocol::wire::v1::TurnReconcileParams;
use hameo_protocol::wire::v1::TurnResumeParams;
use hameo_protocol::wire::v1::WireApprovalMode;
use hameo_protocol::wire::v1::WireUnsettledEffectSummary;
use tokio::sync::mpsc;

use crate::approval_prompt::InterruptSignal;
use crate::approval_prompt::StdinEvent;
use crate::cli::approval_mode_as_str;
use crate::cli::parse_approval_mode;
use crate::error::CliError;
use crate::render::format_effect_class;
use crate::render::format_effect_state;
use crate::render::format_reconcile_outcome;
use crate::render::format_session_list;
use crate::render::format_session_loaded;
use crate::rpc::ClientInboundEvent;
use crate::rpc::RpcChannels;
use crate::rpc::RpcClient;

/// Default maximum session count requested by `/sessions` when no limit is given.
pub const DEFAULT_SESSIONS_LIMIT: u32 = 20;

/// Parsed built-in REPL command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplCommand {
    Exit,
    Help,
    New,
    Sessions { limit: u32 },
    Resume { session_id: SessionId },
    Reconcile { turn_id: Option<TurnId> },
    Approval { mode: Option<WireApprovalMode> },
}

/// Mutable REPL session tracking state shared between turns and commands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplSessionState {
    pub active_session_id: SessionId,
    pub approval_override: Option<WireApprovalMode>,
    pub last_created_approval: Option<WireApprovalMode>,
}

impl ReplSessionState {
    /// Initializes REPL tracking state for `active_session_id`.
    #[must_use]
    pub const fn new(
        active_session_id: SessionId,
        approval_override: Option<WireApprovalMode>,
        last_created_approval: Option<WireApprovalMode>,
    ) -> Self {
        Self {
            active_session_id,
            approval_override,
            last_created_approval,
        }
    }
}

/// Control-flow transition emitted after executing a built-in REPL command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandOutcome {
    Continue,
    Exit,
    TurnResumed(TurnId),
}

/// Returns human-readable help listing all built-in REPL commands.
#[must_use]
pub const fn repl_help_text() -> &'static str {
    "\
Built-in REPL commands:
  /help                    Show this command summary
  /sessions [limit]        List recent persisted sessions (default: 20)
  /resume <session_id>     Load and switch to an existing session
  /new                     Create and switch to a fresh session
  /reconcile [turn_id]     Reconcile unsettled effects, resolve manually, and resume turn
  /approval [mode]         Show or update approval mode (read_only|ask|auto_edit|full_auto)
  /exit, /quit             Gracefully shut down `hameo-server` and exit
"
}

/// Parses one slash-prefixed REPL input line into a [`ReplCommand`].
///
/// # Errors
/// Returns a concise usage or command-error message when the command or arguments are invalid.
pub fn parse_repl_command(line: &str) -> Result<ReplCommand, String> {
    let trimmed = line.trim();
    if !trimmed.starts_with('/') {
        return Err("REPL commands must start with `/`".to_owned());
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    let Some((&cmd, args)) = parts.split_first() else {
        return Err("empty command; type `/help` for available commands".to_owned());
    };

    match cmd.to_ascii_lowercase().as_str() {
        "/exit" | "/quit" => {
            if !args.is_empty() {
                return Err("usage: `/exit`".to_owned());
            }
            Ok(ReplCommand::Exit)
        }
        "/help" | "/?" => {
            if !args.is_empty() {
                return Err("usage: `/help`".to_owned());
            }
            Ok(ReplCommand::Help)
        }
        "/new" => {
            if !args.is_empty() {
                return Err("usage: `/new`".to_owned());
            }
            Ok(ReplCommand::New)
        }
        "/sessions" => match args {
            [] => Ok(ReplCommand::Sessions {
                limit: DEFAULT_SESSIONS_LIMIT,
            }),
            [raw_limit] => {
                let limit = raw_limit
                    .parse::<u32>()
                    .map_err(|_| "usage: `/sessions [limit]` (positive integer)".to_owned())?;
                if limit == 0 {
                    return Err("`/sessions` limit must be at least 1".to_owned());
                }
                Ok(ReplCommand::Sessions { limit })
            }
            _ => Err("usage: `/sessions [limit]`".to_owned()),
        },
        "/resume" => match args {
            [raw_id] => {
                let session_id = SessionId::new(*raw_id)
                    .map_err(|_| "invalid session ID; usage: `/resume <session_id>`".to_owned())?;
                Ok(ReplCommand::Resume { session_id })
            }
            _ => Err("usage: `/resume <session_id>`".to_owned()),
        },
        "/reconcile" => match args {
            [] => Ok(ReplCommand::Reconcile { turn_id: None }),
            [raw_turn] => {
                let turn_id = TurnId::new(*raw_turn)
                    .map_err(|_| "invalid turn ID; usage: `/reconcile [turn_id]`".to_owned())?;
                Ok(ReplCommand::Reconcile {
                    turn_id: Some(turn_id),
                })
            }
            _ => Err("usage: `/reconcile [turn_id]`".to_owned()),
        },
        "/approval" => match args {
            [] => Ok(ReplCommand::Approval { mode: None }),
            [raw_mode] => {
                let mode = parse_approval_mode(raw_mode).map_err(|err| err.to_string())?;
                Ok(ReplCommand::Approval { mode: Some(mode) })
            }
            _ => Err("usage: `/approval [read_only|ask|auto_edit|full_auto]`".to_owned()),
        },
        other => Err(format!(
            "unknown command `{other}`; type `/help` for available commands"
        )),
    }
}

/// Parses an operator's interactive reconciliation choice (`1`/`2`/`3` or `cancel`).
///
/// Returns `Ok(None)` when the operator cancels or enters an empty line (fail-closed).
///
/// # Errors
/// Returns an explanatory error string when `line` is not a recognized choice.
pub fn parse_reconcile_choice(line: &str) -> Result<Option<ReconcileOutcome>, String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let (head, tail) = match trimmed.split_once(char::is_whitespace) {
        Some((h, t)) => (h, t.trim()),
        None => (trimmed, ""),
    };

    match head.to_ascii_lowercase().as_str() {
        "1" | "s" | "succeeded" | "confirmed_succeeded" => {
            let summary = if tail.is_empty() {
                "confirmed succeeded by operator".to_owned()
            } else {
                tail.to_owned()
            };
            Ok(Some(ReconcileOutcome::ConfirmedSucceeded { summary }))
        }
        "2" | "n" | "not_applied" | "confirmed_not_applied" => {
            let reason = if tail.is_empty() {
                "confirmed not applied by operator".to_owned()
            } else {
                tail.to_owned()
            };
            Ok(Some(ReconcileOutcome::ConfirmedNotApplied { reason }))
        }
        "3" | "r" | "review" | "requires_manual_review" => {
            let evidence = if tail.is_empty() {
                "deferred for manual review by operator".to_owned()
            } else {
                tail.to_owned()
            };
            Ok(Some(ReconcileOutcome::RequiresManualReview { evidence }))
        }
        "c" | "cancel" => Ok(None),
        _ => Err("unrecognized reconciliation choice; expected 1, 2, 3, or `cancel`".to_owned()),
    }
}

/// Executes a parsed [`ReplCommand`] against the live [`RpcClient`].
///
/// # Errors
/// Returns [`CliError`] if an RPC call, transport channel, or `stderr` write fails, or if
/// `SIGTERM` arrives during interactive reconciliation.
#[allow(clippy::too_many_arguments)]
pub async fn execute_repl_command<WErr: Write>(
    cmd: ReplCommand,
    state: &mut ReplSessionState,
    client: &RpcClient,
    channels: &mut RpcChannels,
    stderr: &mut WErr,
    interactive_prompts: bool,
    stdin_rx: &mut mpsc::UnboundedReceiver<StdinEvent>,
    interrupt_rx: &mut mpsc::UnboundedReceiver<InterruptSignal>,
    interrupt_closed: &mut bool,
) -> Result<CommandOutcome, CliError> {
    match cmd {
        ReplCommand::Exit => Ok(CommandOutcome::Exit),
        ReplCommand::Help => {
            write!(stderr, "{}", repl_help_text())?;
            stderr.flush()?;
            Ok(CommandOutcome::Continue)
        }
        ReplCommand::New => {
            let created = client
                .session_create(&SessionCreateParams {
                    session_id: None,
                    title: None,
                    approval_mode: state.approval_override,
                })
                .await?;
            state.active_session_id = created.session_id.clone();
            state.last_created_approval = Some(created.approval_mode);
            writeln!(
                stderr,
                "Created session `{}` (approval_mode={}).",
                created.session_id,
                approval_mode_as_str(created.approval_mode)
            )?;
            stderr.flush()?;
            Ok(CommandOutcome::Continue)
        }
        ReplCommand::Sessions { limit } => {
            let listed = client
                .session_list(&SessionListParams { limit: Some(limit) })
                .await?;
            write!(stderr, "{}", format_session_list(&listed.sessions))?;
            stderr.flush()?;
            Ok(CommandOutcome::Continue)
        }
        ReplCommand::Resume { session_id } => {
            let loaded = client
                .session_load(&SessionLoadParams {
                    session_id: session_id.clone(),
                    from_seq: None,
                })
                .await?;
            state.active_session_id = session_id;
            state.last_created_approval = None;
            write!(stderr, "{}", format_session_loaded(&loaded))?;
            stderr.flush()?;
            Ok(CommandOutcome::Continue)
        }
        ReplCommand::Approval { mode } => {
            match mode {
                Some(new_mode) => {
                    state.approval_override = Some(new_mode);
                    writeln!(
                        stderr,
                        "Approval mode override set to `{}` for subsequent turns.",
                        approval_mode_as_str(new_mode)
                    )?;
                }
                None => match (state.approval_override, state.last_created_approval) {
                    (Some(ovr), _) => writeln!(
                        stderr,
                        "Approval mode override: `{}`",
                        approval_mode_as_str(ovr)
                    )?,
                    (None, Some(session_mode)) => writeln!(
                        stderr,
                        "Session approval mode: `{}` (no client override)",
                        approval_mode_as_str(session_mode)
                    )?,
                    (None, None) => writeln!(
                        stderr,
                        "Approval mode: server/session default (no client override)"
                    )?,
                },
            }
            stderr.flush()?;
            Ok(CommandOutcome::Continue)
        }
        ReplCommand::Reconcile { turn_id } => {
            run_reconcile_command(
                turn_id,
                state,
                client,
                channels,
                stderr,
                interactive_prompts,
                stdin_rx,
                interrupt_rx,
                interrupt_closed,
            )
            .await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_reconcile_command<WErr: Write>(
    explicit_turn_id: Option<TurnId>,
    state: &ReplSessionState,
    client: &RpcClient,
    channels: &mut RpcChannels,
    stderr: &mut WErr,
    interactive_prompts: bool,
    stdin_rx: &mut mpsc::UnboundedReceiver<StdinEvent>,
    interrupt_rx: &mut mpsc::UnboundedReceiver<InterruptSignal>,
    interrupt_closed: &mut bool,
) -> Result<CommandOutcome, CliError> {
    let loaded = client
        .session_load(&SessionLoadParams {
            session_id: state.active_session_id.clone(),
            from_seq: None,
        })
        .await?;

    let Some(target_turn_id) = explicit_turn_id
        .or(loaded.active_turn_id)
        .or_else(|| loaded.unsettled_effects.first().map(|e| e.turn_id.clone()))
    else {
        writeln!(
            stderr,
            "[reconcile] session `{}` has no active or unsettled turn to reconcile.",
            state.active_session_id
        )?;
        stderr.flush()?;
        return Ok(CommandOutcome::Continue);
    };

    let effect_meta: HashMap<EffectId, WireUnsettledEffectSummary> = loaded
        .unsettled_effects
        .into_iter()
        .map(|effect| (effect.effect_id.clone(), effect))
        .collect();

    let reconcile = client
        .turn_reconcile(&TurnReconcileParams {
            session_id: state.active_session_id.clone(),
            turn_id: target_turn_id.clone(),
        })
        .await?;

    writeln!(
        stderr,
        "[reconcile] turn `{}` automated pass: {} item(s), all_settled={}",
        reconcile.turn_id,
        reconcile.items.len(),
        reconcile.all_settled
    )?;
    for item in &reconcile.items {
        writeln!(
            stderr,
            "  - effect={} call={} -> state={} ({})",
            item.effect_id,
            item.call_id,
            format_effect_state(item.resulting_state),
            format_reconcile_outcome(&item.outcome)
        )?;
    }
    stderr.flush()?;

    let mut all_settled = reconcile.all_settled;
    if !all_settled {
        let mut pending_effects: Vec<EffectId> = reconcile
            .items
            .iter()
            .filter(|item| !item.resulting_state.is_settled())
            .map(|item| item.effect_id.clone())
            .collect();
        if pending_effects.is_empty() {
            for summary in effect_meta.values() {
                if summary.turn_id == target_turn_id && !summary.state.is_settled() {
                    pending_effects.push(summary.effect_id.clone());
                }
            }
        }

        if !interactive_prompts {
            writeln!(
                stderr,
                "[reconcile] non-interactive mode cannot manually resolve {} unsettled effect(s).",
                pending_effects.len()
            )?;
            stderr.flush()?;
            return Ok(CommandOutcome::Continue);
        }

        let item_lookup: HashMap<EffectId, &hameo_protocol::wire::v1::WireReconcileItem> =
            reconcile
                .items
                .iter()
                .map(|item| (item.effect_id.clone(), item))
                .collect();

        for effect_id in pending_effects {
            let meta = effect_meta.get(&effect_id);
            let item = item_lookup.get(&effect_id);
            writeln!(stderr, "[reconcile] unsettled effect `{effect_id}`:")?;
            if let Some(m) = meta {
                writeln!(
                    stderr,
                    "  tool: {} | call: {} | state: {} | class: {} | scope: {}",
                    m.tool_name,
                    m.call_id,
                    format_effect_state(m.state),
                    format_effect_class(m.declaration.effect_class),
                    m.declaration.resource_scope
                )?;
            }
            if let Some(it) = item {
                writeln!(
                    stderr,
                    "  reconcile status: {} ({})",
                    format_effect_state(it.resulting_state),
                    format_reconcile_outcome(&it.outcome)
                )?;
            }
            write!(
                stderr,
                "Resolve effect: [1/s] confirmed_succeeded | [2/n] confirmed_not_applied | [3/r] requires_manual_review | [c]ancel: "
            )?;
            stderr.flush()?;

            let line =
                match await_reconcile_line(channels, stdin_rx, interrupt_rx, interrupt_closed)
                    .await?
                {
                    ReconcileInputWait::Line(line) => line,
                    ReconcileInputWait::Aborted(reason) => {
                        writeln!(stderr, "\n[reconcile] {reason}")?;
                        stderr.flush()?;
                        return Ok(CommandOutcome::Continue);
                    }
                    ReconcileInputWait::Eof => {
                        writeln!(stderr, "\n[reconcile] stdin reached EOF; exiting.")?;
                        stderr.flush()?;
                        return Ok(CommandOutcome::Exit);
                    }
                };

            let outcome = match parse_reconcile_choice(&line) {
                Ok(Some(outcome)) => outcome,
                Ok(None) => {
                    writeln!(stderr, "[reconcile] manual resolution cancelled.")?;
                    stderr.flush()?;
                    return Ok(CommandOutcome::Continue);
                }
                Err(msg) => {
                    writeln!(stderr, "[reconcile] {msg}; resolution aborted.")?;
                    stderr.flush()?;
                    return Ok(CommandOutcome::Continue);
                }
            };

            let resolved = client
                .effect_resolve(&EffectResolveParams {
                    session_id: state.active_session_id.clone(),
                    turn_id: target_turn_id.clone(),
                    effect_id: effect_id.clone(),
                    outcome,
                })
                .await?;
            writeln!(
                stderr,
                "[reconcile] effect `{}` -> {} (all_settled={})",
                resolved.effect_id,
                format_effect_state(resolved.resulting_state),
                resolved.all_settled
            )?;
            stderr.flush()?;
            all_settled = resolved.all_settled;
        }
    }

    if all_settled {
        let resumed = client
            .turn_resume(&TurnResumeParams {
                session_id: state.active_session_id.clone(),
                turn_id: target_turn_id,
                approval_mode: state.approval_override,
                model_override: None,
            })
            .await?;
        writeln!(
            stderr,
            "[reconcile] all effects settled; resuming turn `{}`...",
            resumed.turn_id
        )?;
        stderr.flush()?;
        Ok(CommandOutcome::TurnResumed(resumed.turn_id))
    } else {
        writeln!(
            stderr,
            "[reconcile] turn still has unsettled effects; `turn/resume` skipped."
        )?;
        stderr.flush()?;
        Ok(CommandOutcome::Continue)
    }
}

enum ReconcileInputWait {
    Line(String),
    Aborted(&'static str),
    Eof,
}

async fn await_reconcile_line(
    channels: &mut RpcChannels,
    stdin_rx: &mut mpsc::UnboundedReceiver<StdinEvent>,
    interrupt_rx: &mut mpsc::UnboundedReceiver<InterruptSignal>,
    interrupt_closed: &mut bool,
) -> Result<ReconcileInputWait, CliError> {
    loop {
        tokio::select! {
            maybe_ev = channels.events.recv() => {
                match maybe_ev {
                    Some(ClientInboundEvent::ProtocolViolation { detail, .. }) => {
                        return Err(CliError::ProtocolViolation { detail });
                    }
                    Some(ClientInboundEvent::Disconnected) | None => {
                        return Err(CliError::ServerDisconnected {
                            detail: "server disconnected during `/reconcile`".to_owned(),
                        });
                    }
                    Some(
                        ClientInboundEvent::SessionEvent(_)
                        | ClientInboundEvent::UnknownNotification { .. },
                    ) => {}
                }
            }
            maybe_sig = interrupt_rx.recv(), if !*interrupt_closed => {
                match maybe_sig {
                    None => *interrupt_closed = true,
                    Some(InterruptSignal::SigInt) => {
                        return Ok(ReconcileInputWait::Aborted("manual resolution aborted by Ctrl-C."));
                    }
                    Some(InterruptSignal::SigTerm) => return Err(CliError::Interrupted),
                }
            }
            maybe_line = stdin_rx.recv() => {
                return Ok(match maybe_line {
                    Some(StdinEvent::Line(line)) => ReconcileInputWait::Line(line),
                    Some(StdinEvent::Eof) | None => ReconcileInputWait::Eof,
                });
            }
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
    use hameo_protocol::ReconcileOutcome;
    use hameo_protocol::RpcMessage;
    use hameo_protocol::RpcResponse;
    use hameo_protocol::SessionId;
    use hameo_protocol::ToolCallId;
    use hameo_protocol::TurnId;
    use hameo_protocol::TurnState;
    use hameo_protocol::parse_ndjson_line;
    use hameo_protocol::wire::v1::EffectResolveParams;
    use hameo_protocol::wire::v1::EffectResolveResult;
    use hameo_protocol::wire::v1::SessionListResult;
    use hameo_protocol::wire::v1::SessionLoadResult;
    use hameo_protocol::wire::v1::TurnReconcileResult;
    use hameo_protocol::wire::v1::TurnResumeResult;
    use hameo_protocol::wire::v1::WireApprovalMode;
    use hameo_protocol::wire::v1::WireReconcileItem;
    use hameo_protocol::wire::v1::WireSessionSummary;
    use hameo_protocol::wire::v1::WireTokenUsage;
    use hameo_protocol::wire::v1::WireUnsettledEffectSummary;
    use hameo_protocol::wire::v1::methods;
    use serde_json::Value;
    use tokio::io::AsyncBufReadExt as _;
    use tokio::io::AsyncWriteExt as _;
    use tokio::io::BufReader;
    use tokio::sync::mpsc;

    use super::CommandOutcome;
    use super::DEFAULT_SESSIONS_LIMIT;
    use super::ReplCommand;
    use super::ReplSessionState;
    use super::execute_repl_command;
    use super::parse_reconcile_choice;
    use super::parse_repl_command;
    use crate::approval_prompt::StdinEvent;
    use crate::rpc::RpcClient;

    async fn write_frame(writer: &mut tokio::io::DuplexStream, value: &Value) {
        let mut line = serde_json::to_string(value).expect("encode");
        line.push('\n');
        writer.write_all(line.as_bytes()).await.expect("write");
        writer.flush().await.expect("flush");
    }

    #[test]
    fn parses_builtin_commands_and_reconcile_choices() {
        assert_eq!(parse_repl_command("/exit").unwrap(), ReplCommand::Exit);
        assert_eq!(parse_repl_command("/quit").unwrap(), ReplCommand::Exit);
        assert_eq!(parse_repl_command("/help").unwrap(), ReplCommand::Help);
        assert_eq!(parse_repl_command("/new").unwrap(), ReplCommand::New);
        assert_eq!(
            parse_repl_command("/sessions").unwrap(),
            ReplCommand::Sessions {
                limit: DEFAULT_SESSIONS_LIMIT
            }
        );
        assert_eq!(
            parse_repl_command("/sessions 5").unwrap(),
            ReplCommand::Sessions { limit: 5 }
        );
        assert!(parse_repl_command("/sessions 0").is_err());
        assert_eq!(
            parse_repl_command("/resume sess-1").unwrap(),
            ReplCommand::Resume {
                session_id: SessionId::new("sess-1").unwrap()
            }
        );
        assert!(parse_repl_command("/resume").is_err());
        assert_eq!(
            parse_repl_command("/reconcile").unwrap(),
            ReplCommand::Reconcile { turn_id: None }
        );
        assert_eq!(
            parse_repl_command("/reconcile turn-7").unwrap(),
            ReplCommand::Reconcile {
                turn_id: Some(TurnId::new("turn-7").unwrap())
            }
        );
        assert_eq!(
            parse_repl_command("/approval auto_edit").unwrap(),
            ReplCommand::Approval {
                mode: Some(WireApprovalMode::AutoEdit)
            }
        );
        assert!(parse_repl_command("/bogus").is_err());

        assert!(matches!(
            parse_reconcile_choice("1 applied cleanly").unwrap(),
            Some(ReconcileOutcome::ConfirmedSucceeded { summary }) if summary == "applied cleanly"
        ));
        assert!(matches!(
            parse_reconcile_choice("2").unwrap(),
            Some(ReconcileOutcome::ConfirmedNotApplied { .. })
        ));
        assert!(matches!(
            parse_reconcile_choice("3").unwrap(),
            Some(ReconcileOutcome::RequiresManualReview { .. })
        ));
        assert_eq!(parse_reconcile_choice("cancel").unwrap(), None);
        assert!(parse_reconcile_choice("wat").is_err());
    }

    #[tokio::test]
    async fn executes_sessions_resume_and_full_reconcile_flow() {
        let (client_read, mut server_write) = tokio::io::duplex(32 * 1024);
        let (server_read, client_write) = tokio::io::duplex(32 * 1024);
        let (client, mut channels) = RpcClient::from_streams(client_read, client_write);

        let sid1 = SessionId::generate();
        let sid2 = SessionId::generate();
        let tid = TurnId::generate();
        let eff_id = EffectId::generate();
        let call_id = ToolCallId::generate();

        let sid1_c = sid1.clone();
        let sid2_c = sid2.clone();
        let tid_c = tid.clone();
        let eff_c = eff_id.clone();
        let call_c = call_id.clone();

        let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel();
        let (_sig_tx, mut sig_rx) = mpsc::unbounded_channel();
        let mut interrupt_closed = false;

        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(server_read).lines();

            // 1. session/list
            let r1 = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("{other:?}"),
            };
            assert_eq!(r1.method, methods::SESSION_LIST);
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    r1.id,
                    serde_json::to_value(SessionListResult {
                        sessions: vec![WireSessionSummary {
                            session_id: sid2_c.clone(),
                            title: Some("Crash test".to_owned()),
                            created_at_ms: 100,
                            updated_at_ms: 200,
                            event_count: 9,
                            turn_count: 1,
                            last_turn_state: Some(TurnState::AwaitingReconcile),
                            usage: WireTokenUsage {
                                input_tokens: 12,
                                output_tokens: 8,
                                cached_input_tokens: None,
                            },
                        }],
                    })
                    .unwrap(),
                ))
                .unwrap(),
            )
            .await;

            // 2. session/load for /resume
            let r2 = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("{other:?}"),
            };
            assert_eq!(r2.method, methods::SESSION_LOAD);
            let load_res = SessionLoadResult {
                session: WireSessionSummary {
                    session_id: sid2_c.clone(),
                    title: None,
                    created_at_ms: 100,
                    updated_at_ms: 200,
                    event_count: 9,
                    turn_count: 1,
                    last_turn_state: Some(TurnState::AwaitingReconcile),
                    usage: WireTokenUsage::default(),
                },
                head_seq: Some(EventSeq::new(8)),
                replayed_count: 0,
                active_turn_id: Some(tid_c.clone()),
                unsettled_effects: vec![WireUnsettledEffectSummary {
                    turn_id: tid_c.clone(),
                    effect_id: eff_c.clone(),
                    call_id: call_c.clone(),
                    tool_name: "deploy_api".to_owned(),
                    state: EffectState::UnknownOutcome,
                    declaration: EffectDeclaration {
                        effect_class: EffectClass::NonIdempotentExternal,
                        resource_scope: "external".to_owned(),
                        requires_idempotency_key: true,
                    },
                }],
            };
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    r2.id,
                    serde_json::to_value(&load_res).unwrap(),
                ))
                .unwrap(),
            )
            .await;

            // 3. session/load inside /reconcile
            let r3 = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("{other:?}"),
            };
            assert_eq!(r3.method, methods::SESSION_LOAD);
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    r3.id,
                    serde_json::to_value(&load_res).unwrap(),
                ))
                .unwrap(),
            )
            .await;

            // 4. turn/reconcile returns unsettled RequiresManualReview
            let r4 = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("{other:?}"),
            };
            assert_eq!(r4.method, methods::TURN_RECONCILE);
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    r4.id,
                    serde_json::to_value(TurnReconcileResult {
                        session_id: sid2_c.clone(),
                        turn_id: tid_c.clone(),
                        items: vec![WireReconcileItem {
                            effect_id: eff_c.clone(),
                            call_id: call_c,
                            outcome: ReconcileOutcome::RequiresManualReview {
                                evidence: "timeout".to_owned(),
                            },
                            resulting_state: EffectState::UnknownOutcome,
                        }],
                        all_settled: false,
                    })
                    .unwrap(),
                ))
                .unwrap(),
            )
            .await;

            stdin_tx
                .send(StdinEvent::Line("1 confirmed on dashboard".to_owned()))
                .unwrap();

            // 5. effect/resolve
            let r5 = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("{other:?}"),
            };
            assert_eq!(r5.method, methods::EFFECT_RESOLVE);
            let params: EffectResolveParams = serde_json::from_value(r5.params.unwrap()).unwrap();
            assert_eq!(params.effect_id, eff_c);
            assert!(matches!(
                params.outcome,
                ReconcileOutcome::ConfirmedSucceeded { .. }
            ));
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    r5.id,
                    serde_json::to_value(EffectResolveResult {
                        session_id: sid2_c.clone(),
                        turn_id: tid_c.clone(),
                        effect_id: eff_c,
                        resulting_state: EffectState::Succeeded,
                        all_settled: true,
                    })
                    .unwrap(),
                ))
                .unwrap(),
            )
            .await;

            // 6. turn/resume
            let r6 = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("{other:?}"),
            };
            assert_eq!(r6.method, methods::TURN_RESUME);
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    r6.id,
                    serde_json::to_value(TurnResumeResult {
                        session_id: sid2_c,
                        turn_id: tid_c,
                    })
                    .unwrap(),
                ))
                .unwrap(),
            )
            .await;

            let _ = sid1_c;
        });

        let mut state = ReplSessionState::new(sid1, None, None);
        let mut stderr = Vec::new();

        let out_list = execute_repl_command(
            ReplCommand::Sessions { limit: 10 },
            &mut state,
            &client,
            &mut channels,
            &mut stderr,
            true,
            &mut stdin_rx,
            &mut sig_rx,
            &mut interrupt_closed,
        )
        .await
        .expect("/sessions");
        assert_eq!(out_list, CommandOutcome::Continue);
        let s1 = String::from_utf8_lossy(&stderr);
        assert!(s1.contains(&sid2.to_string()));
        assert!(s1.contains("Crash test"));

        stderr.clear();
        let out_resume = execute_repl_command(
            ReplCommand::Resume {
                session_id: sid2.clone(),
            },
            &mut state,
            &client,
            &mut channels,
            &mut stderr,
            true,
            &mut stdin_rx,
            &mut sig_rx,
            &mut interrupt_closed,
        )
        .await
        .expect("/resume");
        assert_eq!(out_resume, CommandOutcome::Continue);
        assert_eq!(state.active_session_id, sid2);
        let s2 = String::from_utf8_lossy(&stderr);
        assert!(s2.contains("/reconcile"));

        stderr.clear();
        let out_rec = execute_repl_command(
            ReplCommand::Reconcile { turn_id: None },
            &mut state,
            &client,
            &mut channels,
            &mut stderr,
            true,
            &mut stdin_rx,
            &mut sig_rx,
            &mut interrupt_closed,
        )
        .await
        .expect("/reconcile");
        assert_eq!(out_rec, CommandOutcome::TurnResumed(tid));

        server.await.expect("server");
    }

    #[tokio::test]
    async fn reconcile_requires_manual_review_skips_turn_resume() {
        let (client_read, mut server_write) = tokio::io::duplex(16 * 1024);
        let (server_read, client_write) = tokio::io::duplex(16 * 1024);
        let (client, mut channels) = RpcClient::from_streams(client_read, client_write);

        let sid = SessionId::generate();
        let tid = TurnId::generate();
        let eff_id = EffectId::generate();
        let call_id = ToolCallId::generate();

        let sid_c = sid.clone();
        let tid_c = tid.clone();
        let eff_c = eff_id.clone();
        let call_c = call_id.clone();

        let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel();
        let (_sig_tx, mut sig_rx) = mpsc::unbounded_channel();
        let mut interrupt_closed = false;

        let server = tokio::spawn(async move {
            let mut lines = BufReader::new(server_read).lines();

            let r1 = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("{other:?}"),
            };
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    r1.id,
                    serde_json::to_value(SessionLoadResult {
                        session: WireSessionSummary {
                            session_id: sid_c.clone(),
                            title: None,
                            created_at_ms: 1,
                            updated_at_ms: 2,
                            event_count: 4,
                            turn_count: 1,
                            last_turn_state: Some(TurnState::AwaitingReconcile),
                            usage: WireTokenUsage::default(),
                        },
                        head_seq: Some(EventSeq::new(3)),
                        replayed_count: 0,
                        active_turn_id: Some(tid_c.clone()),
                        unsettled_effects: vec![WireUnsettledEffectSummary {
                            turn_id: tid_c.clone(),
                            effect_id: eff_c.clone(),
                            call_id: call_c.clone(),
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

            let r2 = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("{other:?}"),
            };
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    r2.id,
                    serde_json::to_value(TurnReconcileResult {
                        session_id: sid_c.clone(),
                        turn_id: tid_c.clone(),
                        items: vec![WireReconcileItem {
                            effect_id: eff_c.clone(),
                            call_id: call_c,
                            outcome: ReconcileOutcome::RequiresManualReview {
                                evidence: "ambiguous".to_owned(),
                            },
                            resulting_state: EffectState::UnknownOutcome,
                        }],
                        all_settled: false,
                    })
                    .unwrap(),
                ))
                .unwrap(),
            )
            .await;

            stdin_tx.send(StdinEvent::Line("3".to_owned())).unwrap();

            let r3 = match parse_ndjson_line(&lines.next_line().await.unwrap().unwrap()) {
                Ok(RpcMessage::Request(r)) => r,
                other => panic!("{other:?}"),
            };
            assert_eq!(r3.method, methods::EFFECT_RESOLVE);
            write_frame(
                &mut server_write,
                &serde_json::to_value(RpcResponse::ok(
                    r3.id,
                    serde_json::to_value(EffectResolveResult {
                        session_id: sid_c,
                        turn_id: tid_c,
                        effect_id: eff_c,
                        resulting_state: EffectState::UnknownOutcome,
                        all_settled: false,
                    })
                    .unwrap(),
                ))
                .unwrap(),
            )
            .await;

            // Ensure turn/resume is NOT called.
            assert!(lines.next_line().await.unwrap().is_none());
        });

        let mut state = ReplSessionState::new(sid, None, None);
        let mut stderr = Vec::new();
        let outcome = execute_repl_command(
            ReplCommand::Reconcile { turn_id: None },
            &mut state,
            &client,
            &mut channels,
            &mut stderr,
            true,
            &mut stdin_rx,
            &mut sig_rx,
            &mut interrupt_closed,
        )
        .await
        .expect("/reconcile partial");
        assert_eq!(outcome, CommandOutcome::Continue);
        assert!(String::from_utf8_lossy(&stderr).contains("`turn/resume` skipped"));
        client.close().await;
        server.await.expect("server");
    }
}
