#![allow(clippy::expect_used)]

use std::time::Duration;

use hameo_e2e::binary::BinaryLocatorError;
use hameo_e2e::binary::resolve_workspace_binary;
use hameo_e2e::mock_provider::MockSseServer;
use hameo_e2e::mock_provider::ScriptedHttpResponse;
use hameo_e2e::mock_provider::anthropic_messages_text_sse;
use hameo_e2e::mock_provider::openai_chat_text_sse;
use hameo_e2e::mock_provider::openai_responses_text_sse;
use hameo_e2e::rpc_client::JsonRpcTestClient;
use hameo_e2e::rpc_client::RpcClientError;
use hameo_protocol::JSON_RPC_INVALID_REQUEST;
use hameo_protocol::JSON_RPC_PARSE_ERROR;
use hameo_protocol::RpcId;
use hameo_protocol::RpcMessage;
use hameo_protocol::RpcNotification;
use hameo_protocol::RpcResponse;
use hameo_protocol::parse_ndjson_line;
use hameo_protocol::wire::v1::ApprovalRequestParams;
use hameo_protocol::wire::v1::InitializeParams;
use hameo_protocol::wire::v1::InitializeResult;
use hameo_protocol::wire::v1::KnownSessionEventNotification;
use hameo_protocol::wire::v1::KnownStreamDelta;
use hameo_protocol::wire::v1::ServerCapabilities;
use hameo_protocol::wire::v1::ServerInfo;
use hameo_protocol::wire::v1::WireApprovalDecision;
use hameo_protocol::wire::v1::WireApprovalMode;
use hameo_protocol::wire::v1::WireSessionEventNotification;
use hameo_protocol::wire::v1::WireStreamDelta;
use hameo_protocol::wire::v1::methods;
use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::net::TcpStream;

#[tokio::test]
async fn duplex_rpc_client_supports_bidirectional_requests_notifications_and_null_ids() {
    let (client_io, server_io) = tokio::io::duplex(8192);
    let (client_read, client_write) = tokio::io::split(client_io);
    let (server_read, mut server_write) = tokio::io::split(server_io);

    let server_task = tokio::spawn(async move {
        let mut lines = BufReader::new(server_read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match parse_ndjson_line(trimmed) {
                Ok(RpcMessage::Request(req)) => {
                    if req.method == methods::RUNTIME_INITIALIZE {
                        let res = InitializeResult {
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
                        };
                        let resp = RpcResponse::ok(
                            req.id,
                            serde_json::to_value(res).expect("encode init result"),
                        );
                        let encoded =
                            format!("{}\n", serde_json::to_string(&resp).expect("encode resp"));
                        server_write
                            .write_all(encoded.as_bytes())
                            .await
                            .expect("write init resp");
                        server_write.flush().await.expect("flush init");
                        continue;
                    }
                    if req.method == methods::TURN_START {
                        // Send a server -> client notification followed by a server -> client approval/request.
                        let delta_notif = RpcNotification {
                            jsonrpc: hameo_protocol::JsonRpcVersion::V2_0,
                            method: methods::SESSION_EVENT.to_owned(),
                            params: Some(
                                serde_json::to_value(WireSessionEventNotification::from(
                                    KnownSessionEventNotification::StreamDelta {
                                        session_id: hameo_protocol::SessionId::new("s1")
                                            .expect("sid"),
                                        turn_id: hameo_protocol::TurnId::new("t1").expect("tid"),
                                        step_id: hameo_protocol::StepId::new("st1").expect("stid"),
                                        delta: WireStreamDelta::from(KnownStreamDelta::Text {
                                            delta: "working".to_owned(),
                                        }),
                                    },
                                ))
                                .expect("serialize delta"),
                            ),
                        };
                        let n_line = format!(
                            "{}\n",
                            serde_json::to_string(&delta_notif).expect("encode notif")
                        );
                        server_write
                            .write_all(n_line.as_bytes())
                            .await
                            .expect("write notif");

                        let appr_req = hameo_protocol::RpcRequest {
                            jsonrpc: hameo_protocol::JsonRpcVersion::V2_0,
                            id: RpcId::String("srv-appr-1".to_owned()),
                            method: methods::APPROVAL_REQUEST.to_owned(),
                            params: Some(
                                serde_json::to_value(ApprovalRequestParams {
                                    session_id: hameo_protocol::SessionId::new("s1").expect("sid"),
                                    turn_id: hameo_protocol::TurnId::new("t1").expect("tid"),
                                    step_id: hameo_protocol::StepId::new("st1").expect("stid"),
                                    call_id: hameo_protocol::ToolCallId::new("call-1")
                                        .expect("cid"),
                                    tool_name: "write_file".to_owned(),
                                    summary: "write foo.txt".to_owned(),
                                    effect: hameo_protocol::EffectDeclaration {
                                        effect_class: hameo_protocol::EffectClass::IdempotentWrite,
                                        resource_scope: "workspace://foo.txt".to_owned(),
                                        requires_idempotency_key: false,
                                    },
                                    suggested_scope: None,
                                    timeout_ms: Some(5000),
                                })
                                .expect("serialize approval req"),
                            ),
                        };
                        let r_line = format!(
                            "{}\n",
                            serde_json::to_string(&appr_req).expect("encode srv req")
                        );
                        server_write
                            .write_all(r_line.as_bytes())
                            .await
                            .expect("write srv req");

                        // Wait for client's approval response before sending turn/start ack.
                        let resp_line = lines
                            .next_line()
                            .await
                            .expect("read approval resp")
                            .expect("approval line");
                        let parsed = parse_ndjson_line(&resp_line).expect("valid rpc response");
                        assert!(matches!(parsed, RpcMessage::Response(_)));
                    }

                    let resp = RpcResponse::ok(req.id, json!({"ok": true, "method": req.method}));
                    let encoded =
                        format!("{}\n", serde_json::to_string(&resp).expect("encode resp"));
                    server_write
                        .write_all(encoded.as_bytes())
                        .await
                        .expect("write resp");
                    server_write.flush().await.expect("flush");
                }
                Err(frame_err) => {
                    let encoded = format!(
                        "{}\n",
                        serde_json::to_string(&frame_err.into_response()).expect("encode err")
                    );
                    server_write
                        .write_all(encoded.as_bytes())
                        .await
                        .expect("write err");
                    server_write.flush().await.expect("flush");
                }
                Ok(RpcMessage::Notification(_) | RpcMessage::Response(_)) => {}
            }
        }
    });

    let mut client = JsonRpcTestClient::from_streams(client_read, client_write);
    let timeout = Duration::from_secs(2);

    // Typed initialize check using InitializeParams structure.
    let init_params = InitializeParams {
        client: hameo_protocol::wire::v1::ClientInfo {
            name: "e2e".to_owned(),
            version: "0.1.0".to_owned(),
        },
        protocol_version: "1.0".to_owned(),
        capabilities: None,
    };
    let init_res: InitializeResult = client
        .call_typed(methods::RUNTIME_INITIALIZE, &init_params, timeout)
        .await
        .expect("typed init call");
    assert_eq!(init_res.protocol_version, "1.0");
    assert_eq!(init_res.server.name, "hameo-server");

    // Trigger bidirectional turn/start + notification + approval/request without deadlocking.
    let pending_turn = client
        .send_request(methods::TURN_START, Some(json!({})))
        .expect("send turn/start");
    let event = client
        .next_session_event(timeout)
        .await
        .expect("session/event");
    let srv_req = client
        .next_server_request(timeout)
        .await
        .expect("server approval request");
    assert_eq!(srv_req.method, methods::APPROVAL_REQUEST);
    client
        .respond(RpcResponse::ok(
            srv_req.id,
            serde_json::to_value(WireApprovalDecision::AllowOnce).expect("decision"),
        ))
        .expect("respond to server");
    let turn_res = pending_turn.wait(timeout).await.expect("turn/start ack");
    assert_eq!(turn_res["ok"], true);
    assert!(matches!(event, WireSessionEventNotification::Known(_)));

    // Malformed JSON and batch request must yield null-id responses.
    client.send_raw_line("{bad json").expect("send bad json");
    let parse_err = client
        .next_null_id_response(timeout)
        .await
        .expect("parse error response");
    assert_eq!(parse_err.id, None);
    assert_eq!(parse_err.error.expect("err obj").code, JSON_RPC_PARSE_ERROR);

    client
        .send_raw_line(r#"[{"jsonrpc":"2.0","id":1,"method":"runtime/ping"}]"#)
        .expect("send batch");
    let batch_err = client
        .next_null_id_response(timeout)
        .await
        .expect("batch error response");
    assert_eq!(batch_err.id, None);
    assert_eq!(
        batch_err.error.expect("err obj").code,
        JSON_RPC_INVALID_REQUEST
    );

    assert!(client.stdout_violations().is_empty());
    client.close_stdin();
    server_task.await.expect("server EOF exit");
}

#[tokio::test]
async fn rpc_client_flags_non_json_stdout_lines_as_p8_violation() {
    let (client_io, server_io) = tokio::io::duplex(1024);
    let (client_read, client_write) = tokio::io::split(client_io);
    let (_server_read, mut server_write) = tokio::io::split(server_io);

    let client = JsonRpcTestClient::from_streams(client_read, client_write);
    server_write
        .write_all(b"INFO rogue stdout log line\n")
        .await
        .expect("write polluted stdout");
    drop(server_write);

    let err = client
        .call(
            methods::RUNTIME_PING,
            Some(json!({})),
            Duration::from_secs(2),
        )
        .await
        .expect_err("polluted stdout must fail call");
    assert!(matches!(
        err,
        RpcClientError::StdoutProtocolViolation { .. } | RpcClientError::Disconnected
    ));
    let violations = client.stdout_violations();
    assert!(
        violations
            .iter()
            .any(|v| matches!(v, RpcClientError::StdoutProtocolViolation { .. })),
        "expected P8 violation, got {violations:?}"
    );
}

#[tokio::test]
async fn mock_sse_server_serves_all_three_families_and_records_requests() {
    let server = MockSseServer::start(vec![
        ScriptedHttpResponse::http_error(429, r#"{"error":"slow down"}"#, Some(1)),
        ScriptedHttpResponse::sse(openai_responses_text_sse("resp_1", "hello responses")),
        ScriptedHttpResponse::sse(openai_chat_text_sse("chat_1", "hello chat")),
        ScriptedHttpResponse::sse(anthropic_messages_text_sse("msg_1", "hello anthropic")),
    ])
    .await
    .expect("start loopback mock server");

    let addr = server
        .base_url()
        .strip_prefix("http://")
        .expect("http url")
        .to_owned();

    for (idx, body) in [
        r#"{"model":"m1","step":0}"#,
        r#"{"model":"m1","step":1}"#,
        r#"{"model":"m2","step":2}"#,
        r#"{"model":"m3","step":3}"#,
    ]
    .iter()
    .enumerate()
    {
        let mut stream = TcpStream::connect(&addr)
            .await
            .expect("connect mock server");
        let req = format!(
            "POST /v1/test/{idx} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(req.as_bytes()).await.expect("write http");
        stream.flush().await.expect("flush http");
        let mut raw_resp = String::new();
        stream
            .read_to_string(&mut raw_resp)
            .await
            .expect("read http");
        match idx {
            0 => {
                assert!(raw_resp.starts_with("HTTP/1.1 429 Too Many Requests"));
                assert!(raw_resp.contains("Retry-After: 1"));
            }
            1 => {
                assert!(raw_resp.contains("response.output_text.delta"));
                assert!(raw_resp.contains("hello responses"));
            }
            2 => {
                assert!(raw_resp.contains("data: [DONE]"));
                assert!(raw_resp.contains("hello chat"));
            }
            3 => {
                assert!(raw_resp.contains("event: message_stop"));
                assert!(raw_resp.contains("hello anthropic"));
            }
            _ => unreachable!(),
        }
    }

    let recorded = server.recorded_requests();
    assert_eq!(recorded.len(), 4);
    let parsed_first: Value = recorded[0].body_json().expect("json body");
    assert_eq!(parsed_first["step"], 0);
    assert_eq!(recorded[2].path, "/v1/test/2");
}

#[test]
fn binary_locator_fails_loudly_when_override_is_missing() {
    let err = resolve_workspace_binary("PATH_DOES_NOT_EXIST_HAMEO_XYZ", "nonexistent-hameo-bin")
        .expect_err("missing binary must error loudly");
    assert!(matches!(err, BinaryLocatorError::BinaryNotFound { .. }));
}
