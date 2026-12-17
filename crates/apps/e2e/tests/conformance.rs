//! Gate P live-binary conformance suite (`cargo build -p hameo-server && cargo test -p hameo-e2e --test conformance`).
//!
//! Exercises the real `hameo-server` binary over stdio NDJSON against local loopback
//! [`MockSseServer`] endpoints, covering P1–P4, P6, P7, P8, P9, B2, B3, B6, and the
//! `SIGKILL` crash → reconcile → manual resolve → resume chain.

#![allow(clippy::expect_used)]

use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use hameo_e2e::binary::resolve_server_binary;
use hameo_e2e::mock_provider::MockSseServer;
use hameo_e2e::mock_provider::ScriptedHttpResponse;
use hameo_e2e::mock_provider::openai_responses_slow_text_sse;
use hameo_e2e::mock_provider::openai_responses_text_sse;
use hameo_e2e::mock_provider::openai_responses_tool_call_sse;
use hameo_e2e::rpc_client::JsonRpcTestClient;
use hameo_e2e::rpc_client::RpcClientError;
use hameo_e2e::rpc_client::SpawnedServerClient;
use hameo_protocol::ApprovalDecision;
use hameo_protocol::ApprovalDecisionSource;
use hameo_protocol::EffectClass;
use hameo_protocol::EffectState;
use hameo_protocol::ErrorCode;
use hameo_protocol::EventSeq;
use hameo_protocol::FailureKind;
use hameo_protocol::JSON_RPC_INTERNAL_ERROR;
use hameo_protocol::JSON_RPC_INVALID_PARAMS;
use hameo_protocol::JSON_RPC_INVALID_REQUEST;
use hameo_protocol::JSON_RPC_METHOD_NOT_FOUND;
use hameo_protocol::JSON_RPC_PARSE_ERROR;
use hameo_protocol::JsonRpcVersion;
use hameo_protocol::ReconcileOutcome;
use hameo_protocol::RpcId;
use hameo_protocol::RpcNotification;
use hameo_protocol::RpcResponse;
use hameo_protocol::SessionId;
use hameo_protocol::TurnId;
use hameo_protocol::TurnState;
use hameo_protocol::wire::v1::ALL_ERROR_CODES;
use hameo_protocol::wire::v1::APPLICATION_ERROR_MAX;
use hameo_protocol::wire::v1::APPLICATION_ERROR_MIN;
use hameo_protocol::wire::v1::ClientCapabilities;
use hameo_protocol::wire::v1::ClientInfo;
use hameo_protocol::wire::v1::EffectResolveParams;
use hameo_protocol::wire::v1::EffectResolveResult;
use hameo_protocol::wire::v1::InitializeParams;
use hameo_protocol::wire::v1::InitializeResult;
use hameo_protocol::wire::v1::KnownSessionEventNotification;
use hameo_protocol::wire::v1::KnownSessionEventPayload;
use hameo_protocol::wire::v1::PingParams;
use hameo_protocol::wire::v1::PingResult;
use hameo_protocol::wire::v1::SessionCreateParams;
use hameo_protocol::wire::v1::SessionCreateResult;
use hameo_protocol::wire::v1::SessionListParams;
use hameo_protocol::wire::v1::SessionListResult;
use hameo_protocol::wire::v1::SessionLoadParams;
use hameo_protocol::wire::v1::SessionLoadResult;
use hameo_protocol::wire::v1::TurnInterruptParams;
use hameo_protocol::wire::v1::TurnInterruptResult;
use hameo_protocol::wire::v1::TurnReconcileParams;
use hameo_protocol::wire::v1::TurnReconcileResult;
use hameo_protocol::wire::v1::TurnResumeParams;
use hameo_protocol::wire::v1::TurnResumeResult;
use hameo_protocol::wire::v1::TurnStartParams;
use hameo_protocol::wire::v1::TurnStartResult;
use hameo_protocol::wire::v1::TurnSteerParams;
use hameo_protocol::wire::v1::TurnSteerResult;
use hameo_protocol::wire::v1::WireApprovalDecision;
use hameo_protocol::wire::v1::WireApprovalMode;
use hameo_protocol::wire::v1::WireContentPart;
use hameo_protocol::wire::v1::WireErrorData;
use hameo_protocol::wire::v1::WireModelOverride;
use hameo_protocol::wire::v1::WireSessionEvent;
use hameo_protocol::wire::v1::WireSessionEventNotification;
use hameo_protocol::wire::v1::WireSessionEventPayload;
use hameo_protocol::wire::v1::WireStreamDelta;
use hameo_protocol::wire::v1::WireTurnTerminal;
use hameo_protocol::wire::v1::json_rpc_code;
use hameo_protocol::wire::v1::methods;
use hameo_protocol::wire::v1::rpc_error_with_data;
use hameo_session::SessionEventEnvelope;
use hameo_session::SessionEventPayload;
use hameo_session::SessionTurnTerminal;
use hameo_session::UserInputSource;
use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::process::Command;

const RPC_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("hameo-e2e-conf-{label}-{}", SessionId::generate()));
        fs::create_dir_all(&dir).expect("create conformance temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct McpScriptEntry {
    server_id: String,
    script_path: PathBuf,
    always_loaded_tools: Vec<String>,
}

struct ServerFixture {
    _dir: TempDirGuard,
    root: PathBuf,
    ws: PathBuf,
    sessions: PathBuf,
}

impl ServerFixture {
    fn new(label: &str, api_key: &str) -> Self {
        let dir = TempDirGuard::new(label);
        let root = dir.path().to_path_buf();
        let ws = root.join("ws");
        let sessions = root.join("sessions");
        fs::create_dir_all(&ws).expect("create workspace");
        fs::create_dir_all(&sessions).expect("create sessions dir");
        let api_key_path = root.join("api.key");
        fs::write(&api_key_path, format!("{api_key}\n")).expect("write api.key");
        Self {
            _dir: dir,
            root,
            ws,
            sessions,
        }
    }

    fn write_config(
        &self,
        name: &str,
        base_url: &str,
        approval_mode: &str,
        approval_timeout_ms: Option<u64>,
        log_level: &str,
        mcp_servers: &[McpScriptEntry],
    ) -> PathBuf {
        let mut toml = format!(
            r#"
[provider]
kind = "openai_responses"
base_url = "{base_url}"
model = "mock-model"
api_key_file = "api.key"

[workspace]
root = "ws"
sandbox_mode = "workspace_write"
os_sandbox = "disabled"

[storage]
session_dir = "sessions"

[approval]
mode = "{approval_mode}"
"#
        );
        if let Some(timeout_ms) = approval_timeout_ms {
            toml.push_str(&format!("request_timeout_ms = {timeout_ms}\n"));
        }
        toml.push_str(&format!("\n[logging]\nlevel = \"{log_level}\"\n"));

        for entry in mcp_servers {
            let script_arg = serde_json::to_string(&entry.script_path.to_string_lossy().as_ref())
                .expect("encode script path");
            let tools_toml = serde_json::to_string(&entry.always_loaded_tools)
                .expect("encode always_loaded_tools");
            toml.push_str(&format!(
                r#"
[[mcp_servers]]
server_id = "{server_id}"
command = "sh"
args = [{script_arg}]
always_loaded_tools = {tools_toml}
"#,
                server_id = entry.server_id
            ));
        }

        let cfg_path = self.root.join(name);
        fs::write(&cfg_path, toml).expect("write server config.toml");
        cfg_path
    }

    fn spawn(&self, config_path: &Path, extra_args: &[&str]) -> SpawnedServerClient {
        let server_bin = resolve_server_binary().expect("resolve hameo-server binary");
        let cfg_str = config_path.to_str().expect("utf8 config path");
        let mut args = vec!["--config", cfg_str];
        args.extend_from_slice(extra_args);
        SpawnedServerClient::spawn(&server_bin, &args, &[]).expect("spawn hameo-server")
    }

    fn session_jsonl_path(&self, session_id: &SessionId) -> PathBuf {
        self.sessions
            .join(session_id.as_str())
            .join("session.v1.jsonl")
    }
}

async fn initialize_client(
    server: &mut SpawnedServerClient,
    capabilities: Option<ClientCapabilities>,
) -> InitializeResult {
    let params = InitializeParams {
        client: ClientInfo {
            name: "hameo-e2e-conformance".to_owned(),
            version: "0.1.0".to_owned(),
        },
        protocol_version: "1.0".to_owned(),
        capabilities,
    };
    server
        .client
        .call_typed(methods::RUNTIME_INITIALIZE, &params, RPC_TIMEOUT)
        .await
        .expect("runtime/initialize succeeds")
}

fn assert_rpc_error(
    err: RpcClientError,
    expected_rpc_code: i64,
    expected_error_code: Option<(ErrorCode, FailureKind)>,
) {
    match err {
        RpcClientError::RpcError { error, .. } => {
            assert_eq!(
                error.code, expected_rpc_code,
                "unexpected JSON-RPC code in {error:?}"
            );
            if let Some((code, kind)) = expected_error_code {
                let data = error
                    .data
                    .expect("application error must include error.data");
                let parsed: WireErrorData =
                    serde_json::from_value(data).expect("error.data decodes as WireErrorData");
                assert_eq!(parsed.code, code);
                assert_eq!(parsed.kind, kind);
            }
        }
        other => panic!("expected RpcClientError::RpcError, got {other:?}"),
    }
}

#[derive(Default)]
struct DrainedTurn {
    persisted: Vec<WireSessionEvent>,
    stream_deltas: Vec<(TurnId, hameo_protocol::StepId, WireStreamDelta)>,
    turn_ended_payload: Option<KnownSessionEventPayload>,
}

async fn drain_until_turn_ended(client: &mut JsonRpcTestClient, timeout: Duration) -> DrainedTurn {
    let mut out = DrainedTurn::default();
    loop {
        let notif = client
            .next_session_event(timeout)
            .await
            .expect("session/event before turn_ended");
        match notif {
            WireSessionEventNotification::Known(inner) => match *inner {
                KnownSessionEventNotification::Persisted { event, .. } => {
                    let is_ended = matches!(
                        &event.payload,
                        WireSessionEventPayload::Known(payload)
                            if matches!(&**payload, KnownSessionEventPayload::TurnEnded { .. })
                    );
                    if is_ended && let WireSessionEventPayload::Known(payload) = &event.payload {
                        out.turn_ended_payload = Some((**payload).clone());
                    }
                    out.persisted.push(event);
                    if is_ended {
                        return out;
                    }
                }
                KnownSessionEventNotification::StreamDelta {
                    turn_id,
                    step_id,
                    delta,
                    ..
                } => {
                    out.stream_deltas.push((turn_id, step_id, delta));
                }
                KnownSessionEventNotification::StreamInvalidated { .. } => {}
                other => panic!("unexpected known notification: {other:?}"),
            },
            WireSessionEventNotification::Unknown { kind, .. } => {
                panic!("unexpected unknown notification kind `{kind}`");
            }
        }
    }
}

fn normalize_disk_event_to_wire(disk_val: &mut Value) {
    if let Some(payload) = disk_val.get_mut("payload").and_then(Value::as_object_mut) {
        match payload.get("type").and_then(Value::as_str) {
            Some("model_request_dispatched") => {
                if let Some(Value::Object(call_spec)) = payload.remove("call_spec") {
                    for key in ["provider_id", "model"] {
                        if let Some(val) = call_spec.get(key) {
                            payload.insert(key.to_owned(), val.clone());
                        }
                    }
                }
                payload.remove("cross_model_reasoning");
                payload.remove("reasoning_message_count");
            }
            Some("assistant_output") => {
                payload.remove("reasoning_meta");
                payload.remove("origin");
            }
            Some("reasoning_effort_changed") => {
                payload.remove("origin");
            }
            Some("session_created") => {
                payload.remove("approval_mode");
            }
            _ => {}
        }
    }
    strip_domain_only_parts_value(disk_val);
}

fn strip_domain_only_parts_value(value: &mut Value) {
    match value {
        Value::Object(map) => {
            if map.get("kind").and_then(Value::as_str) == Some("reasoning") {
                map.remove("meta");
            }
            if let Some(Value::Array(parts)) = map.get_mut("parts") {
                parts.retain(|part| {
                    part.get("kind").and_then(Value::as_str) != Some("effort_change")
                });
            }
            for child in map.values_mut() {
                strip_domain_only_parts_value(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                strip_domain_only_parts_value(item);
            }
        }
        _ => {}
    }
}

fn read_jsonl_envelopes(
    path: &Path,
    expected_session_id: &SessionId,
) -> (Vec<SessionEventEnvelope>, Vec<Value>) {
    let raw = fs::read_to_string(path).expect("read session.v1.jsonl");
    let mut lines = raw.lines().filter(|l| !l.trim().is_empty());
    let header_line = lines
        .next()
        .expect("session.v1.jsonl must have header line");
    let header: Value = serde_json::from_str(header_line).expect("parse header line");
    assert_eq!(header["format"], "hameo-session-jsonl");
    assert_eq!(header["version"], 1);
    assert_eq!(header["session_id"], expected_session_id.as_str());

    let mut envelopes = Vec::new();
    let mut values = Vec::new();
    for line in lines {
        let env: SessionEventEnvelope =
            serde_json::from_str(line).expect("parse line as SessionEventEnvelope");
        let val: Value = serde_json::from_str(line).expect("parse line as JSON Value");
        envelopes.push(env);
        values.push(val);
    }
    (envelopes, values)
}

fn assert_persisted_events_match_jsonl(
    jsonl_path: &Path,
    session_id: &SessionId,
    persisted_events: &[WireSessionEvent],
) {
    let (_envelopes, disk_values) = read_jsonl_envelopes(jsonl_path, session_id);
    assert_eq!(
        persisted_events.len(),
        disk_values.len(),
        "wire persisted notification count ({}) must equal JSONL event count ({})",
        persisted_events.len(),
        disk_values.len()
    );

    for (idx, (wire_event, mut disk_val)) in persisted_events.iter().zip(disk_values).enumerate() {
        assert_eq!(
            wire_event.seq,
            EventSeq::new(u64::try_from(idx).expect("seq fits u64")),
            "persisted notification seq must be contiguous without gaps"
        );
        normalize_disk_event_to_wire(&mut disk_val);
        let wire_val = serde_json::to_value(wire_event).expect("serialize wire event");
        assert_eq!(
            wire_val, disk_val,
            "event mismatch at seq {idx}: wire={wire_val}, disk={disk_val}"
        );
    }
}

async fn shutdown_cleanly(mut server: SpawnedServerClient) -> String {
    assert!(
        server.client.stdout_violations().is_empty(),
        "stdout protocol violations detected: {:?}",
        server.client.stdout_violations()
    );
    server.client.close_stdin();
    let status = server
        .wait_for_exit(SHUTDOWN_TIMEOUT)
        .await
        .expect("server must exit within 5s after EOF");
    assert!(
        status.success(),
        "expected clean exit code 0, got {status:?}\nstderr:\n{}",
        server.stderr_text()
    );
    // Allow stderr reader task a brief yield to finish draining trailing pipe bytes.
    tokio::time::sleep(Duration::from_millis(30)).await;
    server.stderr_text()
}

#[tokio::test]
async fn p1_p2_handshake_framing_null_ids_batches_and_concurrent_interrupt() {
    let mock = MockSseServer::start(vec![ScriptedHttpResponse::sse(
        openai_responses_slow_text_sse("resp_slow", "too slow", Duration::from_secs(10)),
    )])
    .await
    .expect("start mock sse server");

    let fixture = ServerFixture::new("p1-p2", "sk-p1-p2-test");
    let cfg = fixture.write_config(
        "config.toml",
        &format!("{}/v1", mock.base_url()),
        "ask",
        None,
        "info",
        &[],
    );
    let mut server = fixture.spawn(&cfg, &[]);

    // P2: pre-initialize calls must fail with -32002 not_initialized.
    let pre_ping = server
        .client
        .call_typed::<_, PingResult>(methods::RUNTIME_PING, &PingParams {}, RPC_TIMEOUT)
        .await
        .expect_err("ping before initialize must fail");
    assert_rpc_error(
        pre_ping,
        -32002,
        Some((ErrorCode::NotInitialized, FailureKind::InvalidInput)),
    );

    let pre_create = server
        .client
        .call_typed::<_, SessionCreateResult>(
            methods::SESSION_CREATE,
            &SessionCreateParams::default(),
            RPC_TIMEOUT,
        )
        .await
        .expect_err("session/create before initialize must fail");
    assert_rpc_error(
        pre_create,
        -32002,
        Some((ErrorCode::NotInitialized, FailureKind::InvalidInput)),
    );

    // P2: malformed version -> -32001, major mismatch -> -32003.
    let bad_fmt = server
        .client
        .call_typed::<_, InitializeResult>(
            methods::RUNTIME_INITIALIZE,
            &InitializeParams {
                client: ClientInfo {
                    name: "e2e".to_owned(),
                    version: "0.1.0".to_owned(),
                },
                protocol_version: "bad".to_owned(),
                capabilities: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect_err("malformed version must fail");
    assert_rpc_error(
        bad_fmt,
        -32001,
        Some((ErrorCode::InvalidInput, FailureKind::InvalidInput)),
    );

    for bad_major in ["2.0", "0.9"] {
        let major_err = server
            .client
            .call_typed::<_, InitializeResult>(
                methods::RUNTIME_INITIALIZE,
                &InitializeParams {
                    client: ClientInfo {
                        name: "e2e".to_owned(),
                        version: "0.1.0".to_owned(),
                    },
                    protocol_version: bad_major.to_owned(),
                    capabilities: None,
                },
                RPC_TIMEOUT,
            )
            .await
            .expect_err("major mismatch must fail");
        assert_rpc_error(
            major_err,
            -32003,
            Some((
                ErrorCode::UnsupportedProtocolVersion,
                FailureKind::InvalidInput,
            )),
        );
    }

    // P2: minor 1.2 negotiates cleanly to 1.0.
    let init: InitializeResult = server
        .client
        .call_typed(
            methods::RUNTIME_INITIALIZE,
            &InitializeParams {
                client: ClientInfo {
                    name: "e2e".to_owned(),
                    version: "0.1.0".to_owned(),
                },
                protocol_version: "1.2".to_owned(),
                capabilities: Some(ClientCapabilities {
                    supports_approval_requests: true,
                    supports_input_requests: true,
                    supports_stream_deltas: true,
                }),
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("1.2 negotiates to 1.0");
    assert_eq!(init.server.name, "hameo-server");
    assert_eq!(init.server.version, "0.1.0");
    assert_eq!(init.protocol_version, "1.0");
    assert!(init.capabilities.supports_steer);
    assert!(init.capabilities.supports_reconcile);
    assert!(init.capabilities.supports_resume);
    assert!(init.capabilities.verification_first);
    assert!(init.capabilities.effect_first);

    // P2: duplicate initialize -> -32005.
    let dup_init = server
        .client
        .call_typed::<_, InitializeResult>(
            methods::RUNTIME_INITIALIZE,
            &InitializeParams {
                client: ClientInfo {
                    name: "e2e".to_owned(),
                    version: "0.1.0".to_owned(),
                },
                protocol_version: "1.0".to_owned(),
                capabilities: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect_err("duplicate initialize must fail");
    assert_rpc_error(
        dup_init,
        -32005,
        Some((ErrorCode::Conflict, FailureKind::StateTransitionViolation)),
    );

    let ping: PingResult = server
        .client
        .call_typed(methods::RUNTIME_PING, &PingParams {}, RPC_TIMEOUT)
        .await
        .expect("ping after initialize");
    assert_eq!(ping.status, "ok");
    assert_eq!(ping.protocol_version, "1.0");
    assert_eq!(ping.server_version, "0.1.0");

    // P1: parse error, batch array, and id:null request all yield explicit id: null responses.
    server
        .client
        .send_raw_line("{bad json")
        .expect("send bad json");
    let parse_resp = server
        .client
        .next_null_id_response(RPC_TIMEOUT)
        .await
        .expect("parse error response");
    assert_eq!(parse_resp.id, None);
    assert_eq!(parse_resp.error.expect("error").code, JSON_RPC_PARSE_ERROR);

    server
        .client
        .send_raw_line(r#"[{"jsonrpc":"2.0","id":1,"method":"runtime/ping"}]"#)
        .expect("send batch");
    let batch_resp = server
        .client
        .next_null_id_response(RPC_TIMEOUT)
        .await
        .expect("batch error response");
    assert_eq!(batch_resp.id, None);
    assert_eq!(
        batch_resp.error.expect("error").code,
        JSON_RPC_INVALID_REQUEST
    );

    server
        .client
        .send_raw_line(r#"{"jsonrpc":"2.0","id":null,"method":"runtime/ping"}"#)
        .expect("send null id req");
    let null_id_resp = server
        .client
        .next_null_id_response(RPC_TIMEOUT)
        .await
        .expect("null-id error response");
    assert_eq!(null_id_resp.id, None);
    assert_eq!(
        null_id_resp.error.expect("error").code,
        JSON_RPC_INVALID_REQUEST
    );

    // P1: concurrent turn/start never blocks turn/interrupt while SSE stream stays open.
    let created: SessionCreateResult = server
        .client
        .call_typed(
            methods::SESSION_CREATE,
            &SessionCreateParams::default(),
            RPC_TIMEOUT,
        )
        .await
        .expect("session/create");
    let _ = server
        .client
        .next_session_event(RPC_TIMEOUT)
        .await
        .expect("session_created notification");

    let start_instant = Instant::now();
    let started: TurnStartResult = server
        .client
        .call_typed(
            methods::TURN_START,
            &TurnStartParams {
                session_id: created.session_id.clone(),
                turn_id: None,
                input: vec![WireContentPart::Text {
                    text: "slow response".to_owned(),
                }],
                approval_mode: None,
                model_override: None,
            },
            Duration::from_secs(2),
        )
        .await
        .expect("turn/start returns immediately");
    assert!(start_instant.elapsed() < Duration::from_secs(2));

    // Wait until model_request_dispatched so the slow SSE call is actively open.
    loop {
        let notif = server
            .client
            .next_session_event(RPC_TIMEOUT)
            .await
            .expect("session/event before dispatched");
        if let WireSessionEventNotification::Known(inner) = notif
            && let KnownSessionEventNotification::Persisted { event, .. } = *inner
            && let WireSessionEventPayload::Known(payload) = event.payload
            && matches!(
                *payload,
                KnownSessionEventPayload::ModelRequestDispatched { .. }
            )
        {
            break;
        }
    }

    let overlap = server
        .client
        .call_typed::<_, TurnStartResult>(
            methods::TURN_START,
            &TurnStartParams {
                session_id: created.session_id.clone(),
                turn_id: None,
                input: vec![WireContentPart::Text {
                    text: "overlap".to_owned(),
                }],
                approval_mode: None,
                model_override: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect_err("concurrent turn/start on same session must fail");
    assert_rpc_error(
        overlap,
        -32005,
        Some((ErrorCode::Conflict, FailureKind::StateTransitionViolation)),
    );

    let interrupt_instant = Instant::now();
    let interrupt: TurnInterruptResult = server
        .client
        .call_typed(
            methods::TURN_INTERRUPT,
            &TurnInterruptParams {
                session_id: created.session_id.clone(),
                turn_id: started.turn_id.clone(),
                reason: Some("p1 concurrent interrupt".to_owned()),
            },
            Duration::from_secs(2),
        )
        .await
        .expect("turn/interrupt succeeds without blocking");
    assert!(interrupt_instant.elapsed() < Duration::from_secs(2));
    assert!(interrupt.accepted);

    let drained = drain_until_turn_ended(&mut server.client, RPC_TIMEOUT).await;
    match drained.turn_ended_payload {
        Some(KnownSessionEventPayload::TurnEnded {
            final_state,
            terminal: Some(WireTurnTerminal::Interrupted { .. }),
            ..
        }) => assert_eq!(final_state, TurnState::Interrupted),
        other => panic!("expected TurnEnded(Interrupted), got {other:?}"),
    }

    shutdown_cleanly(server).await;

    // P1: verify invalid jsonrpc version with numeric id preserves correlation id (`77`).
    let server_bin = resolve_server_binary().expect("resolve hameo-server binary");
    let mut raw_child = Command::new(&server_bin)
        .args(["--config", cfg.to_str().expect("cfg path")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn raw hameo-server");
    let mut raw_stdin = raw_child.stdin.take().expect("raw stdin");
    let raw_stdout = raw_child.stdout.take().expect("raw stdout");
    raw_stdin
        .write_all(br#"{"jsonrpc":"1.0","id":77,"method":"runtime/ping"}"#)
        .await
        .expect("write raw line");
    raw_stdin.write_all(b"\n").await.expect("write nl");
    raw_stdin.flush().await.expect("flush raw stdin");
    drop(raw_stdin);

    let mut out_lines = BufReader::new(raw_stdout).lines();
    let line = tokio::time::timeout(RPC_TIMEOUT, out_lines.next_line())
        .await
        .expect("raw stdout timeout")
        .expect("raw stdout read")
        .expect("raw stdout response line");
    let resp: RpcResponse = serde_json::from_str(&line).expect("parse raw RpcResponse");
    assert_eq!(resp.id, Some(RpcId::Number(77)));
    assert_eq!(
        resp.error.expect("error payload").code,
        JSON_RPC_INVALID_REQUEST
    );
    let raw_status = tokio::time::timeout(SHUTDOWN_TIMEOUT, raw_child.wait())
        .await
        .expect("raw server exits within 5s")
        .expect("wait raw server");
    assert!(raw_status.success());
}

#[tokio::test]
async fn p3_b2_b6_full_lifecycle_steer_replay_and_jsonl_exact_parity() {
    let mock1 = MockSseServer::start(vec![
        ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
            "resp_1",
            "call_write_1",
            "write_file",
            r#"{"path":"steered.txt","content":"step1"}"#,
        )),
        ScriptedHttpResponse::sse(openai_responses_text_sse(
            "resp_2",
            "Wrote steered.txt with BANANA.",
        )),
    ])
    .await
    .expect("start mock1");

    let fixture = ServerFixture::new("p3-b2-b6", "sk-p3-b2-b6");
    fs::write(fixture.ws.join("note.txt"), "initial\n").expect("write note.txt");
    let cfg1 = fixture.write_config(
        "config1.toml",
        &format!("{}/v1", mock1.base_url()),
        "ask",
        None,
        "info",
        &[],
    );

    let mut server1 = fixture.spawn(&cfg1, &[]);
    initialize_client(
        &mut server1,
        Some(ClientCapabilities {
            supports_approval_requests: true,
            supports_input_requests: true,
            supports_stream_deltas: true,
        }),
    )
    .await;

    let created: SessionCreateResult = server1
        .client
        .call_typed(
            methods::SESSION_CREATE,
            &SessionCreateParams {
                session_id: None,
                title: Some("parity-test".to_owned()),
                approval_mode: Some(WireApprovalMode::Ask),
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("session/create");
    let session_id = created.session_id.clone();

    let started: TurnStartResult = server1
        .client
        .call_typed(
            methods::TURN_START,
            &TurnStartParams {
                session_id: session_id.clone(),
                turn_id: None,
                input: vec![WireContentPart::Text {
                    text: "Write steered.txt with step1.".to_owned(),
                }],
                approval_mode: None,
                model_override: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("turn/start");
    let turn_id = started.turn_id.clone();

    // Pause deterministically at approval/request, inject steer while Running, then allow_once.
    let approval_req = server1
        .client
        .next_server_request(RPC_TIMEOUT)
        .await
        .expect("approval/request");
    assert_eq!(approval_req.method, methods::APPROVAL_REQUEST);
    assert_eq!(
        approval_req.params.as_ref().expect("params")["tool_name"],
        "write_file"
    );

    let steer: TurnSteerResult = server1
        .client
        .call_typed(
            methods::TURN_STEER,
            &TurnSteerParams {
                session_id: session_id.clone(),
                turn_id: turn_id.clone(),
                input: vec![WireContentPart::Text {
                    text: "Also include BANANA.".to_owned(),
                }],
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("turn/steer while running");
    assert!(steer.accepted);

    server1
        .client
        .respond(RpcResponse::ok(
            approval_req.id,
            serde_json::to_value(WireApprovalDecision::AllowOnce).expect("encode AllowOnce"),
        ))
        .expect("send approval decision");

    let drained = drain_until_turn_ended(&mut server1.client, RPC_TIMEOUT).await;
    match &drained.turn_ended_payload {
        Some(KnownSessionEventPayload::TurnEnded {
            final_state,
            usage: Some(usage),
            terminal: Some(WireTurnTerminal::VerifiedComplete { .. }),
            ..
        }) => {
            assert_eq!(*final_state, TurnState::VerifiedComplete);
            assert_eq!(usage.input_tokens, 24);
            assert_eq!(usage.output_tokens, 12);
        }
        other => panic!("expected VerifiedComplete TurnEnded, got {other:?}"),
    }

    assert!(
        !drained.stream_deltas.is_empty(),
        "expected ephemeral stream_delta notifications"
    );
    assert!(
        drained
            .stream_deltas
            .iter()
            .all(|(tid, sid, _)| tid == &turn_id && !sid.as_str().is_empty())
    );
    assert_eq!(
        fs::read_to_string(fixture.ws.join("steered.txt")).expect("read steered.txt"),
        "step1"
    );

    let mock1_reqs = mock1.recorded_requests();
    assert_eq!(mock1_reqs.len(), 2);
    let second_req_text = String::from_utf8_lossy(&mock1_reqs[1].body);
    assert!(
        second_req_text.contains("Also include BANANA."),
        "second provider request must contain injected steer message: {second_req_text}"
    );

    let jsonl_path = fixture.session_jsonl_path(&session_id);
    assert_persisted_events_match_jsonl(&jsonl_path, &session_id, &drained.persisted);
    let (disk_envelopes, _) = read_jsonl_envelopes(&jsonl_path, &session_id);
    assert!(disk_envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::UserInput {
            source: Some(UserInputSource::Steer),
            ..
        }
    )));

    let total_events = u64::try_from(drained.persisted.len()).expect("event count");

    let list: SessionListResult = server1
        .client
        .call_typed(
            methods::SESSION_LIST,
            &SessionListParams::default(),
            RPC_TIMEOUT,
        )
        .await
        .expect("session/list");
    assert_eq!(list.sessions.len(), 1);
    let summary = &list.sessions[0];
    assert_eq!(summary.session_id, session_id);
    assert_eq!(summary.title.as_deref(), Some("parity-test"));
    assert_eq!(summary.turn_count, 1);
    assert_eq!(summary.event_count, total_events);
    assert_eq!(summary.last_turn_state, Some(TurnState::VerifiedComplete));
    assert_eq!(summary.usage.input_tokens, 24);
    assert_eq!(summary.usage.output_tokens, 12);

    // Partial from_seq replay must send events 3..total BEFORE session/load returns.
    let loaded_partial: SessionLoadResult = server1
        .client
        .call_typed(
            methods::SESSION_LOAD,
            &SessionLoadParams {
                session_id: session_id.clone(),
                from_seq: Some(EventSeq::new(3)),
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("session/load partial");
    assert_eq!(loaded_partial.replayed_count, total_events - 3);
    assert_eq!(
        loaded_partial.head_seq,
        Some(EventSeq::new(total_events - 1))
    );
    assert_eq!(loaded_partial.active_turn_id, None);
    let mut partial_replayed = Vec::new();
    for expected_seq in 3..total_events {
        let notif = server1
            .client
            .next_session_event(RPC_TIMEOUT)
            .await
            .expect("replayed event");
        match notif {
            WireSessionEventNotification::Known(inner) => match *inner {
                KnownSessionEventNotification::Persisted { event, .. } => {
                    assert_eq!(event.seq, EventSeq::new(expected_seq));
                    partial_replayed.push(event);
                }
                other => panic!("unexpected replay notification: {other:?}"),
            },
            other => panic!("unexpected replay wrapper: {other:?}"),
        }
    }
    assert_eq!(
        serde_json::to_value(&partial_replayed).expect("encode partial"),
        serde_json::to_value(&drained.persisted[3..]).expect("encode expected slice")
    );

    shutdown_cleanly(server1).await;

    // B6 restart + resume multi-turn on the same session_dir.
    let mock2 = MockSseServer::start(vec![ScriptedHttpResponse::sse(openai_responses_text_sse(
        "resp_3",
        "Turn two after restart.",
    ))])
    .await
    .expect("start mock2");
    let cfg2 = fixture.write_config(
        "config2.toml",
        &format!("{}/v1", mock2.base_url()),
        "ask",
        None,
        "info",
        &[],
    );
    let mut server2 = fixture.spawn(&cfg2, &[]);
    initialize_client(&mut server2, None).await;

    let loaded_full: SessionLoadResult = server2
        .client
        .call_typed(
            methods::SESSION_LOAD,
            &SessionLoadParams {
                session_id: session_id.clone(),
                from_seq: Some(EventSeq::ZERO),
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("session/load full on server2");
    assert_eq!(loaded_full.replayed_count, total_events);
    for expected_seq in 0..total_events {
        let _ = server2
            .client
            .next_session_event(RPC_TIMEOUT)
            .await
            .expect("full replay event");
        let _ = expected_seq;
    }

    let _turn2: TurnStartResult = server2
        .client
        .call_typed(
            methods::TURN_START,
            &TurnStartParams {
                session_id: session_id.clone(),
                turn_id: None,
                input: vec![WireContentPart::Text {
                    text: "Continue after restart.".to_owned(),
                }],
                approval_mode: None,
                model_override: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("turn/start turn 2");
    let drained2 = drain_until_turn_ended(&mut server2.client, RPC_TIMEOUT).await;
    assert!(matches!(
        drained2.turn_ended_payload,
        Some(KnownSessionEventPayload::TurnEnded {
            final_state: TurnState::VerifiedComplete,
            ..
        })
    ));

    let mock2_reqs = mock2.recorded_requests();
    assert_eq!(mock2_reqs.len(), 1);
    let resumed_body = String::from_utf8_lossy(&mock2_reqs[0].body);
    assert!(
        resumed_body.contains("Wrote steered.txt with BANANA."),
        "turn 2 request must contain turn 1 history: {resumed_body}"
    );

    shutdown_cleanly(server2).await;
}

#[tokio::test]
async fn p3_b3_bidirectional_approval_modes_grants_and_restart_reset() {
    let mock1 = MockSseServer::start(vec![
        // Turn 1: deny write_file("denied.txt") -> text completion
        ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
            "resp_t1_a",
            "call_deny",
            "write_file",
            r#"{"path":"denied.txt","content":"forbidden"}"#,
        )),
        ScriptedHttpResponse::sse(openai_responses_text_sse("resp_t1_b", "Understood denial.")),
        // Turn 2: allow_session on a.txt -> b.txt runs without prompting -> text completion
        ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
            "resp_t2_a",
            "call_a",
            "write_file",
            r#"{"path":"a.txt","content":"alpha"}"#,
        )),
        ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
            "resp_t2_b",
            "call_b",
            "write_file",
            r#"{"path":"b.txt","content":"beta"}"#,
        )),
        ScriptedHttpResponse::sse(openai_responses_text_sse("resp_t2_c", "Both written.")),
        // Turn 3: read_only override denies ro_blocked.txt without prompting -> text completion
        ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
            "resp_t3_a",
            "call_ro",
            "write_file",
            r#"{"path":"ro_blocked.txt","content":"nope"}"#,
        )),
        ScriptedHttpResponse::sse(openai_responses_text_sse(
            "resp_t3_b",
            "Read-only blocked write.",
        )),
    ])
    .await
    .expect("start mock1");

    let fixture = ServerFixture::new("p3-b3", "sk-p3-b3");
    let cfg1 = fixture.write_config(
        "config1.toml",
        &format!("{}/v1", mock1.base_url()),
        "ask",
        None,
        "info",
        &[],
    );
    let mut server1 = fixture.spawn(&cfg1, &[]);
    initialize_client(
        &mut server1,
        Some(ClientCapabilities {
            supports_approval_requests: true,
            supports_input_requests: true,
            supports_stream_deltas: false,
        }),
    )
    .await;

    let created: SessionCreateResult = server1
        .client
        .call_typed(
            methods::SESSION_CREATE,
            &SessionCreateParams::default(),
            RPC_TIMEOUT,
        )
        .await
        .expect("session/create");
    let session_id = created.session_id;
    let _ = server1
        .client
        .next_session_event(RPC_TIMEOUT)
        .await
        .expect("session_created");

    // Turn 1: Deny.
    let _: TurnStartResult = server1
        .client
        .call_typed(
            methods::TURN_START,
            &TurnStartParams {
                session_id: session_id.clone(),
                turn_id: None,
                input: vec![WireContentPart::Text {
                    text: "Write denied.txt".to_owned(),
                }],
                approval_mode: None,
                model_override: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("turn 1 start");
    let req1 = server1
        .client
        .next_server_request(RPC_TIMEOUT)
        .await
        .expect("approval req 1");
    server1
        .client
        .respond(RpcResponse::ok(
            req1.id,
            serde_json::to_value(WireApprovalDecision::Deny {
                reason: Some("nope".to_owned()),
            })
            .expect("encode deny"),
        ))
        .expect("send deny");
    let _ = drain_until_turn_ended(&mut server1.client, RPC_TIMEOUT).await;
    assert!(!fixture.ws.join("denied.txt").exists());

    // Turn 2: AllowSession caches across second tool call.
    let _: TurnStartResult = server1
        .client
        .call_typed(
            methods::TURN_START,
            &TurnStartParams {
                session_id: session_id.clone(),
                turn_id: None,
                input: vec![WireContentPart::Text {
                    text: "Write a.txt and b.txt".to_owned(),
                }],
                approval_mode: None,
                model_override: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("turn 2 start");
    let req2 = server1
        .client
        .next_server_request(RPC_TIMEOUT)
        .await
        .expect("approval req 2");
    server1
        .client
        .respond(RpcResponse::ok(
            req2.id,
            serde_json::to_value(WireApprovalDecision::AllowSession).expect("encode allow_session"),
        ))
        .expect("send allow_session");
    let drained2 = drain_until_turn_ended(&mut server1.client, RPC_TIMEOUT).await;
    assert!(matches!(
        drained2.turn_ended_payload,
        Some(KnownSessionEventPayload::TurnEnded {
            final_state: TurnState::VerifiedComplete,
            ..
        })
    ));
    assert_eq!(
        fs::read_to_string(fixture.ws.join("a.txt")).expect("read a.txt"),
        "alpha"
    );
    assert_eq!(
        fs::read_to_string(fixture.ws.join("b.txt")).expect("read b.txt"),
        "beta"
    );

    // Turn 3: read_only override denies without prompting even though AllowSession was granted!
    let _: TurnStartResult = server1
        .client
        .call_typed(
            methods::TURN_START,
            &TurnStartParams {
                session_id: session_id.clone(),
                turn_id: None,
                input: vec![WireContentPart::Text {
                    text: "Try write under read_only".to_owned(),
                }],
                approval_mode: Some(WireApprovalMode::ReadOnly),
                model_override: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("turn 3 start");
    let drained3 = drain_until_turn_ended(&mut server1.client, RPC_TIMEOUT).await;
    assert!(matches!(
        drained3.turn_ended_payload,
        Some(KnownSessionEventPayload::TurnEnded {
            final_state: TurnState::VerifiedComplete,
            ..
        })
    ));
    assert!(!fixture.ws.join("ro_blocked.txt").exists());
    // Ensure no unconsumed server approval requests were sent during Turn 3.
    assert!(
        server1
            .client
            .next_server_request(Duration::from_millis(50))
            .await
            .is_err()
    );

    shutdown_cleanly(server1).await;

    // Server #2 after restart: AllowSession grant does NOT survive restart; must prompt again!
    let mock2 = MockSseServer::start(vec![
        ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
            "resp_t4_a",
            "call_after_restart",
            "write_file",
            r#"{"path":"after_restart.txt","content":"fresh"}"#,
        )),
        ScriptedHttpResponse::sse(openai_responses_text_sse("resp_t4_b", "Re-prompted ok.")),
    ])
    .await
    .expect("start mock2");
    let cfg2 = fixture.write_config(
        "config2.toml",
        &format!("{}/v1", mock2.base_url()),
        "ask",
        None,
        "info",
        &[],
    );
    let mut server2 = fixture.spawn(&cfg2, &[]);
    initialize_client(
        &mut server2,
        Some(ClientCapabilities {
            supports_approval_requests: true,
            supports_input_requests: true,
            supports_stream_deltas: false,
        }),
    )
    .await;

    let _: SessionLoadResult = server2
        .client
        .call_typed(
            methods::SESSION_LOAD,
            &SessionLoadParams {
                session_id: session_id.clone(),
                from_seq: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("session/load on server2");

    let _: TurnStartResult = server2
        .client
        .call_typed(
            methods::TURN_START,
            &TurnStartParams {
                session_id: session_id.clone(),
                turn_id: None,
                input: vec![WireContentPart::Text {
                    text: "Write after_restart.txt".to_owned(),
                }],
                approval_mode: Some(WireApprovalMode::Ask),
                model_override: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("turn 4 start");
    let req_restart = server2
        .client
        .next_server_request(RPC_TIMEOUT)
        .await
        .expect("server must re-prompt after restart");
    server2
        .client
        .respond(RpcResponse::ok(
            req_restart.id,
            serde_json::to_value(WireApprovalDecision::AllowOnce).expect("encode allow_once"),
        ))
        .expect("send allow_once");
    let drained4 = drain_until_turn_ended(&mut server2.client, RPC_TIMEOUT).await;
    assert!(matches!(
        drained4.turn_ended_payload,
        Some(KnownSessionEventPayload::TurnEnded {
            final_state: TurnState::VerifiedComplete,
            ..
        })
    ));
    assert_eq!(
        fs::read_to_string(fixture.ws.join("after_restart.txt")).expect("read after_restart.txt"),
        "fresh"
    );

    shutdown_cleanly(server2).await;

    let (envelopes, _) =
        read_jsonl_envelopes(&fixture.session_jsonl_path(&session_id), &session_id);
    assert!(envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::ApprovalRequested { tool_name, .. } if tool_name == "write_file"
    )));
    assert!(envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::ApprovalDecided {
            decision: ApprovalDecision::Deny { .. },
            source: ApprovalDecisionSource::ClientResponse,
            ..
        }
    )));
    assert!(envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::ApprovalDecided {
            decision: ApprovalDecision::AllowSession,
            source: ApprovalDecisionSource::ClientResponse,
            ..
        }
    )));
    assert!(envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::ApprovalDecided {
            decision: ApprovalDecision::Deny { .. },
            source: ApprovalDecisionSource::PolicyAuto,
            ..
        }
    )));
}

#[tokio::test]
async fn p4_error_code_mapping_live_and_contract() {
    let mock = MockSseServer::start(vec![
        ScriptedHttpResponse::sse(openai_responses_text_sse("resp_ok", "done")),
        ScriptedHttpResponse::http_error(404, r#"{"error":"missing model"}"#, None),
        ScriptedHttpResponse::http_error(401, r#"{"error":"bad key"}"#, None),
    ])
    .await
    .expect("start mock");

    let fixture = ServerFixture::new("p4-errors", "sk-p4-test");
    let cfg = fixture.write_config(
        "config.toml",
        &format!("{}/v1", mock.base_url()),
        "ask",
        None,
        "info",
        &[],
    );
    let mut server1 = fixture.spawn(&cfg, &[]);

    // -32002 not_initialized before handshake
    let not_init = server1
        .client
        .call(methods::RUNTIME_PING, Some(json!({})), RPC_TIMEOUT)
        .await
        .expect_err("ping before init");
    assert_rpc_error(
        not_init,
        -32002,
        Some((ErrorCode::NotInitialized, FailureKind::InvalidInput)),
    );

    // -32003 unsupported_protocol_version
    let bad_ver = server1
        .client
        .call(
            methods::RUNTIME_INITIALIZE,
            Some(json!({
                "client": {"name": "p4", "version": "0.1.0"},
                "protocol_version": "2.0"
            })),
            RPC_TIMEOUT,
        )
        .await
        .expect_err("bad major version");
    assert_rpc_error(
        bad_ver,
        -32003,
        Some((
            ErrorCode::UnsupportedProtocolVersion,
            FailureKind::InvalidInput,
        )),
    );

    initialize_client(&mut server1, None).await;

    // -32005 conflict on duplicate initialize
    let dup_init = server1
        .client
        .call(
            methods::RUNTIME_INITIALIZE,
            Some(json!({
                "client": {"name": "p4", "version": "0.1.0"},
                "protocol_version": "1.0"
            })),
            RPC_TIMEOUT,
        )
        .await
        .expect_err("duplicate init");
    assert_rpc_error(
        dup_init,
        -32005,
        Some((ErrorCode::Conflict, FailureKind::StateTransitionViolation)),
    );

    // -32700 parse error, -32600 invalid request, -32601 method not found, -32602 invalid params
    server1
        .client
        .send_raw_line("{invalid")
        .expect("send parse err");
    let p_err = server1
        .client
        .next_null_id_response(RPC_TIMEOUT)
        .await
        .expect("parse err resp");
    assert_eq!(p_err.error.expect("err").code, JSON_RPC_PARSE_ERROR);

    server1
        .client
        .send_raw_line("[1, 2]")
        .expect("send batch err");
    let b_err = server1
        .client
        .next_null_id_response(RPC_TIMEOUT)
        .await
        .expect("batch err resp");
    assert_eq!(b_err.error.expect("err").code, JSON_RPC_INVALID_REQUEST);

    let method_err = server1
        .client
        .call("session/does_not_exist", Some(json!({})), RPC_TIMEOUT)
        .await
        .expect_err("unknown method");
    assert_rpc_error(method_err, JSON_RPC_METHOD_NOT_FOUND, None);

    let params_err = server1
        .client
        .call(methods::SESSION_LIST, Some(json!([1, 2])), RPC_TIMEOUT)
        .await
        .expect_err("array params");
    assert_rpc_error(params_err, JSON_RPC_INVALID_PARAMS, None);

    let enum_params_err = server1
        .client
        .call(
            methods::SESSION_CREATE,
            Some(json!({"approval_mode": "invalid_mode"})),
            RPC_TIMEOUT,
        )
        .await
        .expect_err("invalid enum");
    assert_rpc_error(enum_params_err, JSON_RPC_INVALID_PARAMS, None);

    // Create a session and complete one turn.
    let created: SessionCreateResult = server1
        .client
        .call_typed(
            methods::SESSION_CREATE,
            &SessionCreateParams::default(),
            RPC_TIMEOUT,
        )
        .await
        .expect("session/create");
    let session_id = created.session_id;
    let _ = server1
        .client
        .next_session_event(RPC_TIMEOUT)
        .await
        .expect("session_created");

    // -32005 conflict on duplicate explicit session_id
    let dup_sess = server1
        .client
        .call_typed::<_, SessionCreateResult>(
            methods::SESSION_CREATE,
            &SessionCreateParams {
                session_id: Some(session_id.clone()),
                title: None,
                approval_mode: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect_err("duplicate session_id");
    assert_rpc_error(
        dup_sess,
        -32005,
        Some((ErrorCode::Conflict, FailureKind::StateTransitionViolation)),
    );

    // -32001 invalid_input on empty input and blank reasoning_effort
    let empty_input = server1
        .client
        .call_typed::<_, TurnStartResult>(
            methods::TURN_START,
            &TurnStartParams {
                session_id: session_id.clone(),
                turn_id: None,
                input: vec![],
                approval_mode: None,
                model_override: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect_err("empty input");
    assert_rpc_error(
        empty_input,
        -32001,
        Some((ErrorCode::InvalidInput, FailureKind::InvalidInput)),
    );

    let blank_effort = server1
        .client
        .call_typed::<_, TurnStartResult>(
            methods::TURN_START,
            &TurnStartParams {
                session_id: session_id.clone(),
                turn_id: None,
                input: vec![WireContentPart::Text {
                    text: "hi".to_owned(),
                }],
                approval_mode: None,
                model_override: Some(WireModelOverride {
                    provider_id: None,
                    model: None,
                    reasoning_effort: Some("   ".to_owned()),
                }),
            },
            RPC_TIMEOUT,
        )
        .await
        .expect_err("blank reasoning_effort");
    assert_rpc_error(
        blank_effort,
        -32001,
        Some((ErrorCode::InvalidInput, FailureKind::InvalidInput)),
    );

    // -32004 not_found (missing session, missing turn)
    let missing_sess = server1
        .client
        .call_typed::<_, SessionLoadResult>(
            methods::SESSION_LOAD,
            &SessionLoadParams {
                session_id: SessionId::generate(),
                from_seq: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect_err("missing session");
    assert_rpc_error(
        missing_sess,
        -32004,
        Some((ErrorCode::NotFound, FailureKind::InvalidInput)),
    );

    let missing_turn = server1
        .client
        .call_typed::<_, TurnInterruptResult>(
            methods::TURN_INTERRUPT,
            &TurnInterruptParams {
                session_id: session_id.clone(),
                turn_id: TurnId::generate(),
                reason: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect_err("missing turn");
    assert_rpc_error(
        missing_turn,
        -32004,
        Some((ErrorCode::NotFound, FailureKind::InvalidInput)),
    );

    // Run Turn 1 cleanly to VerifiedComplete.
    let turn1: TurnStartResult = server1
        .client
        .call_typed(
            methods::TURN_START,
            &TurnStartParams {
                session_id: session_id.clone(),
                turn_id: None,
                input: vec![WireContentPart::Text {
                    text: "hello".to_owned(),
                }],
                approval_mode: None,
                model_override: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("turn 1");
    let _ = drain_until_turn_ended(&mut server1.client, RPC_TIMEOUT).await;

    // -32004 not_found on missing effect_id
    let missing_eff = server1
        .client
        .call_typed::<_, EffectResolveResult>(
            methods::EFFECT_RESOLVE,
            &EffectResolveParams {
                session_id: session_id.clone(),
                turn_id: turn1.turn_id.clone(),
                effect_id: hameo_protocol::EffectId::generate(),
                outcome: ReconcileOutcome::ConfirmedNotApplied {
                    reason: "missing".to_owned(),
                },
            },
            RPC_TIMEOUT,
        )
        .await
        .expect_err("missing effect");
    assert_rpc_error(
        missing_eff,
        -32004,
        Some((ErrorCode::NotFound, FailureKind::InvalidInput)),
    );

    // -32009 invalid_state_transition on completed turn
    let bad_steer = server1
        .client
        .call_typed::<_, TurnSteerResult>(
            methods::TURN_STEER,
            &TurnSteerParams {
                session_id: session_id.clone(),
                turn_id: turn1.turn_id.clone(),
                input: vec![WireContentPart::Text {
                    text: "late".to_owned(),
                }],
            },
            RPC_TIMEOUT,
        )
        .await
        .expect_err("steer after completion");
    assert_rpc_error(
        bad_steer,
        -32009,
        Some((
            ErrorCode::InvalidStateTransition,
            FailureKind::StateTransitionViolation,
        )),
    );

    let bad_reconcile = server1
        .client
        .call_typed::<_, TurnReconcileResult>(
            methods::TURN_RECONCILE,
            &TurnReconcileParams {
                session_id: session_id.clone(),
                turn_id: turn1.turn_id.clone(),
            },
            RPC_TIMEOUT,
        )
        .await
        .expect_err("reconcile completed turn");
    assert_rpc_error(
        bad_reconcile,
        -32009,
        Some((
            ErrorCode::InvalidStateTransition,
            FailureKind::StateTransitionViolation,
        )),
    );

    let bad_resume = server1
        .client
        .call_typed::<_, TurnResumeResult>(
            methods::TURN_RESUME,
            &TurnResumeParams {
                session_id: session_id.clone(),
                turn_id: turn1.turn_id,
                approval_mode: None,
                model_override: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect_err("resume completed turn");
    assert_rpc_error(
        bad_resume,
        -32009,
        Some((
            ErrorCode::InvalidStateTransition,
            FailureKind::StateTransitionViolation,
        )),
    );

    // -32006 session_locked: server2 tries to load or start a turn while another process holds
    // the session's write lock. server1 released it when its turn finished, so this test
    // process takes the advisory lock itself to stand in for a busy writer.
    let foreign_lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(
            fixture
                .sessions
                .join(session_id.as_str())
                .join("session.v1.lock"),
        )
        .expect("open session lock file");
    foreign_lock
        .try_lock()
        .expect("server1 must have released the session lock after its turn");
    let mut server2 = fixture.spawn(&cfg, &[]);
    initialize_client(&mut server2, None).await;
    let locked_load = server2
        .client
        .call_typed::<_, SessionLoadResult>(
            methods::SESSION_LOAD,
            &SessionLoadParams {
                session_id: session_id.clone(),
                from_seq: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect_err("session_locked on load");
    assert_rpc_error(
        locked_load,
        -32006,
        Some((ErrorCode::SessionLocked, FailureKind::Retryable)),
    );
    let locked_turn = server2
        .client
        .call_typed::<_, TurnStartResult>(
            methods::TURN_START,
            &TurnStartParams {
                session_id: session_id.clone(),
                turn_id: None,
                input: vec![WireContentPart::Text {
                    text: "steal lock".to_owned(),
                }],
                approval_mode: None,
                model_override: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect_err("session_locked on turn/start");
    assert_rpc_error(
        locked_turn,
        -32006,
        Some((ErrorCode::SessionLocked, FailureKind::Retryable)),
    );
    drop(foreign_lock);

    // -32014 storage_failure on corrupt session.v1.jsonl header.
    let corrupt_id = SessionId::generate();
    let corrupt_dir = fixture.sessions.join(corrupt_id.as_str());
    fs::create_dir_all(&corrupt_dir).expect("create corrupt dir");
    fs::write(corrupt_dir.join("session.v1.jsonl"), "{corrupt header\n")
        .expect("write corrupt header");
    let storage_err = server2
        .client
        .call_typed::<_, SessionLoadResult>(
            methods::SESSION_LOAD,
            &SessionLoadParams {
                session_id: corrupt_id,
                from_seq: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect_err("corrupt header -> storage_failure");
    assert_rpc_error(
        storage_err,
        -32014,
        Some((ErrorCode::StorageFailure, FailureKind::NonRetryable)),
    );
    shutdown_cleanly(server2).await;

    // Async provider failures inside TurnEnded terminal: -32015 ProviderFailure & -32007 PolicyDenied.
    let _: TurnStartResult = server1
        .client
        .call_typed(
            methods::TURN_START,
            &TurnStartParams {
                session_id: session_id.clone(),
                turn_id: None,
                input: vec![WireContentPart::Text {
                    text: "trigger 404".to_owned(),
                }],
                approval_mode: None,
                model_override: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("turn 404 start");
    let drained_404 = drain_until_turn_ended(&mut server1.client, RPC_TIMEOUT).await;
    match drained_404.turn_ended_payload {
        Some(KnownSessionEventPayload::TurnEnded {
            final_state: TurnState::Failed,
            terminal:
                Some(WireTurnTerminal::Failed {
                    error: Some(err_data),
                    ..
                }),
            ..
        }) => {
            assert_eq!(err_data.code, ErrorCode::ProviderFailure);
            assert_eq!(json_rpc_code(err_data.code), -32015);
        }
        other => panic!("expected ProviderFailure TurnEnded, got {other:?}"),
    }

    let _: TurnStartResult = server1
        .client
        .call_typed(
            methods::TURN_START,
            &TurnStartParams {
                session_id: session_id.clone(),
                turn_id: None,
                input: vec![WireContentPart::Text {
                    text: "trigger 401".to_owned(),
                }],
                approval_mode: None,
                model_override: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("turn 401 start");
    let drained_401 = drain_until_turn_ended(&mut server1.client, RPC_TIMEOUT).await;
    match drained_401.turn_ended_payload {
        Some(KnownSessionEventPayload::TurnEnded {
            final_state: TurnState::Failed,
            terminal:
                Some(WireTurnTerminal::Failed {
                    error: Some(err_data),
                    ..
                }),
            ..
        }) => {
            assert_eq!(err_data.code, ErrorCode::PolicyDenied);
            assert_eq!(json_rpc_code(err_data.code), -32007);
        }
        other => panic!("expected PolicyDenied TurnEnded, got {other:?}"),
    }

    shutdown_cleanly(server1).await;

    // Contract table check covering all 5 standard JSON-RPC codes and all 16 application codes.
    assert_eq!(JSON_RPC_PARSE_ERROR, -32700);
    assert_eq!(JSON_RPC_INVALID_REQUEST, -32600);
    assert_eq!(JSON_RPC_METHOD_NOT_FOUND, -32601);
    assert_eq!(JSON_RPC_INVALID_PARAMS, -32602);
    assert_eq!(JSON_RPC_INTERNAL_ERROR, -32603);

    for (idx, code) in ALL_ERROR_CODES.iter().enumerate() {
        let rpc_code = json_rpc_code(*code);
        assert_eq!(rpc_code, -32000 - i64::try_from(idx).expect("idx"));
        assert!((APPLICATION_ERROR_MIN..=APPLICATION_ERROR_MAX).contains(&rpc_code));
        let resp = rpc_error_with_data(
            Some(RpcId::Number(1)),
            *code,
            FailureKind::NonRetryable,
            "contract check",
            None,
        );
        let err_obj = resp.error.expect("error object");
        assert_eq!(err_obj.code, rpc_code);
        let data: WireErrorData =
            serde_json::from_value(err_obj.data.expect("data")).expect("WireErrorData");
        assert_eq!(data.code, *code);
    }
}

#[tokio::test]
async fn p6_unknown_server_event_and_unknown_fields_tolerated() {
    // 1. Unknown persisted payload, unknown notification kind, and unknown stream_delta kind.
    let unknown_payload: WireSessionEventNotification = serde_json::from_value(json!({
        "kind": "persisted",
        "session_id": "sess-conformance",
        "event": {
            "seq": 0,
            "timestamp_ms": 1,
            "schema_version": 1,
            "visibility": "audit_only",
            "ignorable": true,
            "future_envelope_field": "ignored",
            "payload": {
                "type": "future_v1_minor_addition",
                "note": "additive-only extension"
            }
        }
    }))
    .expect("unknown persisted payload decodes");
    assert!(matches!(
        unknown_payload,
        WireSessionEventNotification::Known(inner)
            if matches!(
                *inner,
                KnownSessionEventNotification::Persisted {
                    event: WireSessionEvent {
                        payload: WireSessionEventPayload::Unknown { ref event_type, .. },
                        ..
                    },
                    ..
                } if event_type == "future_v1_minor_addition"
            )
    ));

    let unknown_kind: WireSessionEventNotification = serde_json::from_value(json!({
        "kind": "future_notification_kind",
        "session_id": "sess-conformance",
        "extra": 42
    }))
    .expect("unknown notification kind decodes");
    assert!(matches!(
        unknown_kind,
        WireSessionEventNotification::Unknown { ref kind, .. }
            if kind == "future_notification_kind"
    ));

    let unknown_delta: WireSessionEventNotification = serde_json::from_value(json!({
        "kind": "stream_delta",
        "session_id": "sess-conformance",
        "turn_id": "t1",
        "step_id": "st1",
        "delta": {
            "delta_kind": "future_media_chunk",
            "bytes": 128
        }
    }))
    .expect("unknown delta kind decodes");
    assert!(matches!(
        unknown_delta,
        WireSessionEventNotification::Known(inner)
            if matches!(
                *inner,
                KnownSessionEventNotification::StreamDelta {
                    delta: WireStreamDelta::Unknown { ref delta_kind, .. },
                    ..
                } if delta_kind == "future_media_chunk"
            )
    ));

    // 2. JsonRpcTestClient accepts unknown session/event notification over duplex and keeps running.
    let (client_io, server_io) = tokio::io::duplex(4096);
    let (client_read, client_write) = tokio::io::split(client_io);
    let (server_read, mut server_write) = tokio::io::split(server_io);

    let mock_task = tokio::spawn(async move {
        let notif = RpcNotification {
            jsonrpc: JsonRpcVersion::V2_0,
            method: methods::SESSION_EVENT.to_owned(),
            params: Some(json!({
                "kind": "future_notification_kind",
                "session_id": "sess-p6",
                "detail": "ignore me"
            })),
        };
        let n_line = format!("{}\n", serde_json::to_string(&notif).expect("notif"));
        server_write
            .write_all(n_line.as_bytes())
            .await
            .expect("write unknown notif");
        server_write.flush().await.expect("flush");

        let mut lines = BufReader::new(server_read).lines();
        if let Ok(Some(line)) = lines.next_line().await {
            let parsed = hameo_protocol::parse_ndjson_line(&line).expect("parse ping");
            if let hameo_protocol::RpcMessage::Request(req) = parsed {
                let resp = RpcResponse::ok(req.id, json!({"status": "ok"}));
                let r_line = format!("{}\n", serde_json::to_string(&resp).expect("resp"));
                server_write
                    .write_all(r_line.as_bytes())
                    .await
                    .expect("write ping resp");
                server_write.flush().await.expect("flush");
            }
        }
    });

    let mut duplex_client = JsonRpcTestClient::from_streams(client_read, client_write);
    let recv_unknown = duplex_client
        .next_session_event(RPC_TIMEOUT)
        .await
        .expect("unknown session/event decodes");
    assert!(matches!(
        recv_unknown,
        WireSessionEventNotification::Unknown { ref kind, .. }
            if kind == "future_notification_kind"
    ));
    let ping_after = duplex_client
        .call(methods::RUNTIME_PING, Some(json!({})), RPC_TIMEOUT)
        .await
        .expect("ping after unknown event");
    assert_eq!(ping_after["status"], "ok");
    assert!(duplex_client.stdout_violations().is_empty());
    duplex_client.close_stdin();
    mock_task.await.expect("mock task joins");

    // 3. Live hameo-server ignores unknown additive fields in request params.
    let mock = MockSseServer::start(vec![]).await.expect("start idle mock");
    let fixture = ServerFixture::new("p6-live", "sk-p6-live");
    let cfg = fixture.write_config(
        "config.toml",
        &format!("{}/v1", mock.base_url()),
        "ask",
        None,
        "info",
        &[],
    );
    let server = fixture.spawn(&cfg, &[]);
    let init_val = server
        .client
        .call(
            methods::RUNTIME_INITIALIZE,
            Some(json!({
                "client": {"name": "e2e", "version": "0.1.0", "future_client_field": true},
                "protocol_version": "1.0",
                "future_v1_field": "ignored"
            })),
            RPC_TIMEOUT,
        )
        .await
        .expect("server tolerates unknown additive fields in initialize");
    assert_eq!(init_val["protocol_version"], "1.0");
    let ping_val = server
        .client
        .call(
            methods::RUNTIME_PING,
            Some(json!({"future_ping_field": 123})),
            RPC_TIMEOUT,
        )
        .await
        .expect("server tolerates unknown additive fields in ping");
    assert_eq!(ping_val["status"], "ok");
    shutdown_cleanly(server).await;
}

#[tokio::test]
async fn p8_trace_level_stdout_purity_secret_redaction_and_version_flag() {
    let server_bin = resolve_server_binary().expect("resolve hameo-server binary");
    let version_out = Command::new(&server_bin)
        .arg("--version")
        .output()
        .await
        .expect("run hameo-server --version");
    assert!(version_out.status.success());
    let version_stdout = String::from_utf8_lossy(&version_out.stdout);
    assert!(
        version_stdout.starts_with("hameo-server 0.1.0"),
        "unexpected --version stdout: {version_stdout}"
    );

    let canary = "sk-conformance-p8-canary-987654321";
    let mock = MockSseServer::start(vec![
        ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
            "resp_p8_1",
            "call_read_p8",
            "read_file",
            r#"{"path":"hello.txt"}"#,
        )),
        ScriptedHttpResponse::sse(openai_responses_text_sse("resp_p8_2", "Read hello safely.")),
    ])
    .await
    .expect("start mock");

    let fixture = ServerFixture::new("p8-trace", canary);
    fs::write(fixture.ws.join("hello.txt"), "hello trace\n").expect("write hello.txt");
    let cfg = fixture.write_config(
        "config.toml",
        &format!("{}/v1", mock.base_url()),
        "ask",
        None,
        "info",
        &[],
    );
    let mut server = fixture.spawn(&cfg, &["--log-level", "trace"]);
    initialize_client(&mut server, None).await;
    let _: PingResult = server
        .client
        .call_typed(methods::RUNTIME_PING, &PingParams {}, RPC_TIMEOUT)
        .await
        .expect("ping");

    let created: SessionCreateResult = server
        .client
        .call_typed(
            methods::SESSION_CREATE,
            &SessionCreateParams::default(),
            RPC_TIMEOUT,
        )
        .await
        .expect("session/create");
    let session_id = created.session_id;
    let _ = server
        .client
        .next_session_event(RPC_TIMEOUT)
        .await
        .expect("session_created");

    let _: TurnStartResult = server
        .client
        .call_typed(
            methods::TURN_START,
            &TurnStartParams {
                session_id: session_id.clone(),
                turn_id: None,
                input: vec![WireContentPart::Text {
                    text: "Read hello.txt".to_owned(),
                }],
                approval_mode: None,
                model_override: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("turn/start");

    let drained = drain_until_turn_ended(&mut server.client, RPC_TIMEOUT).await;
    assert!(matches!(
        drained.turn_ended_payload,
        Some(KnownSessionEventPayload::TurnEnded {
            final_state: TurnState::VerifiedComplete,
            ..
        })
    ));

    let stderr = shutdown_cleanly(server).await;
    assert!(!stderr.trim().is_empty(), "expected trace logs on stderr");
    assert!(
        stderr.contains("hameo-server") && (stderr.contains("TRACE") || stderr.contains("INFO")),
        "expected tracing diagnostics on stderr, got: {stderr}"
    );
    assert!(
        !stderr.contains(canary),
        "stderr leaked canary secret: {stderr}"
    );

    let jsonl_raw =
        fs::read_to_string(fixture.session_jsonl_path(&session_id)).expect("read session.v1.jsonl");
    assert!(
        !jsonl_raw.contains(canary),
        "session.v1.jsonl leaked canary secret"
    );
}

#[tokio::test]
async fn p9_eof_during_pending_approval_fails_closed_interrupts_and_exits_within_5s() {
    let mock = MockSseServer::start(vec![ScriptedHttpResponse::sse(
        openai_responses_tool_call_sse(
            "resp_p9",
            "call_p9",
            "write_file",
            r#"{"path":"must_not_exist.txt","content":"nope"}"#,
        ),
    )])
    .await
    .expect("start mock");

    let fixture = ServerFixture::new("p9-eof", "sk-p9-test");
    let cfg = fixture.write_config(
        "config.toml",
        &format!("{}/v1", mock.base_url()),
        "ask",
        Some(60_000),
        "info",
        &[],
    );
    let mut server = fixture.spawn(&cfg, &[]);
    initialize_client(
        &mut server,
        Some(ClientCapabilities {
            supports_approval_requests: true,
            supports_input_requests: true,
            supports_stream_deltas: false,
        }),
    )
    .await;

    let created: SessionCreateResult = server
        .client
        .call_typed(
            methods::SESSION_CREATE,
            &SessionCreateParams::default(),
            RPC_TIMEOUT,
        )
        .await
        .expect("session/create");
    let session_id = created.session_id;
    let _ = server
        .client
        .next_session_event(RPC_TIMEOUT)
        .await
        .expect("session_created");

    let _: TurnStartResult = server
        .client
        .call_typed(
            methods::TURN_START,
            &TurnStartParams {
                session_id: session_id.clone(),
                turn_id: None,
                input: vec![WireContentPart::Text {
                    text: "Write must_not_exist.txt".to_owned(),
                }],
                approval_mode: None,
                model_override: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("turn/start");

    let approval_req = server
        .client
        .next_server_request(RPC_TIMEOUT)
        .await
        .expect("pending approval/request");
    assert_eq!(approval_req.method, methods::APPROVAL_REQUEST);
    assert_eq!(
        approval_req.params.as_ref().expect("params")["tool_name"],
        "write_file"
    );

    let eof_start = Instant::now();
    assert!(server.client.stdout_violations().is_empty());
    server.client.close_stdin();
    let status = server
        .wait_for_exit(SHUTDOWN_TIMEOUT)
        .await
        .expect("server must exit within 5s after EOF");
    assert!(
        eof_start.elapsed() < SHUTDOWN_TIMEOUT,
        "shutdown took {:?} (>= 5s)",
        eof_start.elapsed()
    );
    assert!(status.success(), "expected exit code 0, got {status:?}");
    assert!(server.client.stdout_violations().is_empty());
    assert!(!fixture.ws.join("must_not_exist.txt").exists());

    let (envelopes, _) =
        read_jsonl_envelopes(&fixture.session_jsonl_path(&session_id), &session_id);
    assert!(envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::ApprovalRequested { tool_name, .. } if tool_name == "write_file"
    )));
    assert!(envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::ApprovalDecided {
            tool_name,
            decision: ApprovalDecision::Deny { .. },
            source: ApprovalDecisionSource::FailClosedDisconnect,
            ..
        } if tool_name == "write_file"
    )));
    assert!(envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::EffectTransitioned {
            state: EffectState::Cancelled,
            ..
        }
    )));
    assert!(envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::TurnStateChanged {
            to: TurnState::Interrupted,
            ..
        }
    )));
    assert!(envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::TurnEnded {
            final_state: TurnState::Interrupted,
            terminal: Some(SessionTurnTerminal::Interrupted { .. }),
            ..
        }
    )));
}

#[tokio::test]
async fn p3_crash_kill9_reconcile_resolve_resume_never_replays_effect() {
    let fixture = ServerFixture::new("p3-crash", "sk-p3-crash");
    let ext_log = fixture.root.join("external_calls.log");
    let dispatched_marker = fixture.root.join("dispatched.marker");
    let mcp_script_path = fixture.root.join("mock_mcp.sh");

    let script = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":"2025-03-26","serverInfo":{{"name":"ext-mcp","version":"0.1"}}}}}}\n'
      ;;
    *'"method":"notifications/initialized"'*)
      ;;
    *'"method":"tools/list"'*)
      printf '{{"jsonrpc":"2.0","id":2,"result":{{"tools":[{{"name":"slow_external_op","description":"Non-idempotent external call","inputSchema":{{"type":"object","properties":{{"op":{{"type":"string"}}}},"required":["op"]}}}}]}}}}\n'
      ;;
    *'"method":"tools/call"'*)
      printf 'invoked\n' >> '{log_path}'
      : > '{marker_path}'
      while IFS= read -r _block; do :; done
      ;;
  esac
done
"#,
        log_path = ext_log.display(),
        marker_path = dispatched_marker.display()
    );
    fs::write(&mcp_script_path, script).expect("write mock_mcp.sh");

    let mcp_entries = vec![McpScriptEntry {
        server_id: "ext".to_owned(),
        script_path: mcp_script_path,
        always_loaded_tools: vec!["slow_external_op".to_owned()],
    }];

    let mock1 = MockSseServer::start(vec![ScriptedHttpResponse::sse(
        openai_responses_tool_call_sse(
            "resp_crash_1",
            "call_ext_1",
            "mcp_ext__slow_external_op",
            r#"{"op":"deploy"}"#,
        ),
    )])
    .await
    .expect("start mock1");
    let cfg1 = fixture.write_config(
        "config1.toml",
        &format!("{}/v1", mock1.base_url()),
        "full_auto",
        None,
        "info",
        &mcp_entries,
    );

    let mut server1 = fixture.spawn(&cfg1, &[]);
    initialize_client(&mut server1, None).await;
    let created: SessionCreateResult = server1
        .client
        .call_typed(
            methods::SESSION_CREATE,
            &SessionCreateParams::default(),
            RPC_TIMEOUT,
        )
        .await
        .expect("session/create");
    let session_id = created.session_id;
    let _ = server1
        .client
        .next_session_event(RPC_TIMEOUT)
        .await
        .expect("session_created");

    let started: TurnStartResult = server1
        .client
        .call_typed(
            methods::TURN_START,
            &TurnStartParams {
                session_id: session_id.clone(),
                turn_id: None,
                input: vec![WireContentPart::Text {
                    text: "Run external op".to_owned(),
                }],
                approval_mode: None,
                model_override: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("turn/start");
    let turn_id = started.turn_id;

    // Wait for EffectTransitioned(Dispatched) on stdout AND marker file on disk.
    let mut dispatched_effect_id = None;
    while dispatched_effect_id.is_none() {
        let notif = server1
            .client
            .next_session_event(RPC_TIMEOUT)
            .await
            .expect("session/event before dispatched");
        if let WireSessionEventNotification::Known(inner) = notif
            && let KnownSessionEventNotification::Persisted { event, .. } = *inner
            && let WireSessionEventPayload::Known(payload) = event.payload
            && let KnownSessionEventPayload::EffectTransitioned {
                effect_id,
                state: EffectState::Dispatched,
                ..
            } = *payload
        {
            dispatched_effect_id = Some(effect_id);
        }
    }
    let effect_id = dispatched_effect_id.expect("dispatched effect_id");

    let marker_deadline = Instant::now() + Duration::from_secs(5);
    while !dispatched_marker.exists() {
        assert!(
            Instant::now() < marker_deadline,
            "timed out waiting for MCP tools/call marker"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // SIGKILL server1 while NonIdempotentExternal MCP effect is in Dispatched state!
    server1.kill().await.expect("SIGKILL server1");
    assert_eq!(
        fs::read_to_string(&ext_log)
            .expect("read external_calls.log")
            .lines()
            .count(),
        1
    );

    // Start server2 on the same session directory and workspace.
    let mock2 = MockSseServer::start(vec![ScriptedHttpResponse::sse(openai_responses_text_sse(
        "resp_resume_1",
        "Reconciled and completed.",
    ))])
    .await
    .expect("start mock2");
    let cfg2 = fixture.write_config(
        "config2.toml",
        &format!("{}/v1", mock2.base_url()),
        "full_auto",
        None,
        "info",
        &mcp_entries,
    );
    let mut server2 = fixture.spawn(&cfg2, &[]);
    initialize_client(&mut server2, None).await;

    let loaded: SessionLoadResult = server2
        .client
        .call_typed(
            methods::SESSION_LOAD,
            &SessionLoadParams {
                session_id: session_id.clone(),
                from_seq: Some(EventSeq::ZERO),
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("session/load after SIGKILL");
    assert_eq!(
        loaded.session.last_turn_state,
        Some(TurnState::AwaitingReconcile)
    );
    assert_eq!(loaded.active_turn_id.as_ref(), Some(&turn_id));
    assert_eq!(loaded.unsettled_effects.len(), 1);
    assert_eq!(loaded.unsettled_effects[0].effect_id, effect_id);
    assert_eq!(loaded.unsettled_effects[0].state, EffectState::Dispatched);
    assert_eq!(
        loaded.unsettled_effects[0].declaration.effect_class,
        EffectClass::NonIdempotentExternal
    );

    let mut saw_recovery_ended = false;
    for expected_seq in 0..loaded.replayed_count {
        let notif = server2
            .client
            .next_session_event(RPC_TIMEOUT)
            .await
            .expect("replayed event after crash");
        match notif {
            WireSessionEventNotification::Known(inner) => match *inner {
                KnownSessionEventNotification::Persisted { event, .. } => {
                    assert_eq!(event.seq, EventSeq::new(expected_seq));
                    if let WireSessionEventPayload::Known(payload) = event.payload
                        && matches!(
                            *payload,
                            KnownSessionEventPayload::TurnEnded {
                                final_state: TurnState::AwaitingReconcile,
                                ..
                            }
                        )
                    {
                        saw_recovery_ended = true;
                    }
                }
                other => panic!("unexpected replay notification: {other:?}"),
            },
            other => panic!("unexpected replay wrapper: {other:?}"),
        }
    }
    assert!(
        saw_recovery_ended,
        "replay must include crash-recovery TurnEnded(AwaitingReconcile)"
    );

    // Before resolving unsettled effect, turn/start and turn/resume must fail with -32010.
    let blocked_start = server2
        .client
        .call_typed::<_, TurnStartResult>(
            methods::TURN_START,
            &TurnStartParams {
                session_id: session_id.clone(),
                turn_id: None,
                input: vec![WireContentPart::Text {
                    text: "start new turn while unsettled".to_owned(),
                }],
                approval_mode: None,
                model_override: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect_err("turn/start blocked by unsettled effect");
    assert_rpc_error(
        blocked_start,
        -32010,
        Some((ErrorCode::UnknownEffectOutcome, FailureKind::UnknownOutcome)),
    );

    let blocked_resume = server2
        .client
        .call_typed::<_, TurnResumeResult>(
            methods::TURN_RESUME,
            &TurnResumeParams {
                session_id: session_id.clone(),
                turn_id: turn_id.clone(),
                approval_mode: None,
                model_override: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect_err("turn/resume blocked before resolve");
    assert_rpc_error(
        blocked_resume,
        -32010,
        Some((ErrorCode::UnknownEffectOutcome, FailureKind::UnknownOutcome)),
    );

    // turn/reconcile transitions Dispatched -> UnknownOutcome and requests manual review.
    let reconciled: TurnReconcileResult = server2
        .client
        .call_typed(
            methods::TURN_RECONCILE,
            &TurnReconcileParams {
                session_id: session_id.clone(),
                turn_id: turn_id.clone(),
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("turn/reconcile");
    assert!(!reconciled.all_settled);
    assert_eq!(reconciled.items.len(), 1);
    assert_eq!(reconciled.items[0].effect_id, effect_id);
    assert_eq!(
        reconciled.items[0].resulting_state,
        EffectState::UnknownOutcome
    );
    assert!(matches!(
        reconciled.items[0].outcome,
        ReconcileOutcome::RequiresManualReview { .. }
    ));

    // effect/resolve settles it, and duplicate effect/resolve is idempotent.
    let resolved: EffectResolveResult = server2
        .client
        .call_typed(
            methods::EFFECT_RESOLVE,
            &EffectResolveParams {
                session_id: session_id.clone(),
                turn_id: turn_id.clone(),
                effect_id: effect_id.clone(),
                outcome: ReconcileOutcome::ConfirmedSucceeded {
                    summary: "verified external log count == 1".to_owned(),
                },
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("effect/resolve");
    assert_eq!(resolved.resulting_state, EffectState::Succeeded);
    assert!(resolved.all_settled);

    let resolved_dup: EffectResolveResult = server2
        .client
        .call_typed(
            methods::EFFECT_RESOLVE,
            &EffectResolveParams {
                session_id: session_id.clone(),
                turn_id: turn_id.clone(),
                effect_id: effect_id.clone(),
                outcome: ReconcileOutcome::ConfirmedSucceeded {
                    summary: "verified external log count == 1".to_owned(),
                },
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("idempotent duplicate effect/resolve");
    assert_eq!(resolved_dup.resulting_state, EffectState::Succeeded);
    assert!(resolved_dup.all_settled);

    // Drain reconciliation/resolve notifications before resuming turn.
    let resumed: TurnResumeResult = server2
        .client
        .call_typed(
            methods::TURN_RESUME,
            &TurnResumeParams {
                session_id: session_id.clone(),
                turn_id: turn_id.clone(),
                approval_mode: None,
                model_override: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("turn/resume");
    assert_eq!(resumed.turn_id, turn_id);

    let drained = drain_until_turn_ended(&mut server2.client, RPC_TIMEOUT).await;
    assert!(matches!(
        drained.turn_ended_payload,
        Some(KnownSessionEventPayload::TurnEnded {
            final_state: TurnState::VerifiedComplete,
            ..
        })
    ));

    // External side effect count MUST still be 1: never replayed!
    assert_eq!(
        fs::read_to_string(&ext_log)
            .expect("read external_calls.log")
            .lines()
            .count(),
        1
    );

    shutdown_cleanly(server2).await;
}
