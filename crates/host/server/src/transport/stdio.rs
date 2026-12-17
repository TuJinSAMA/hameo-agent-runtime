//! Newline-delimited JSON-RPC 2.0 transport over stdio-like byte streams.

use std::time::Duration;

use hameo_protocol::JSON_RPC_PARSE_ERROR;
use hameo_protocol::RpcMessage;
use hameo_protocol::RpcResponse;
use hameo_protocol::parse_ndjson_line;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::task::JoinSet;

use crate::error::ServerError;
use crate::router::RpcRouter;
use crate::transport::OutboundFrames;

/// Default budget for cancelled turns and in-flight requests to settle after inbound EOF.
pub const DEFAULT_SHUTDOWN_GRACE: Duration = Duration::from_secs(3);

/// Full-duplex NDJSON JSON-RPC 2.0 transport.
///
/// A reader loop parses inbound frames and runs every request on its own task, so a running
/// `turn/start` never blocks `turn/interrupt`; `runtime/initialize` alone is handled inline so
/// pipelined requests observe the negotiated handshake. Inbound responses are routed to
/// pending server-initiated requests. A single writer task drains [`OutboundFrames`] and
/// writes each frame as one `\n`-terminated line followed by a flush.
#[derive(Clone, Copy, Debug)]
pub struct StdioTransport {
    shutdown_grace: Duration,
}

impl Default for StdioTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl StdioTransport {
    /// Creates a transport using [`DEFAULT_SHUTDOWN_GRACE`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            shutdown_grace: DEFAULT_SHUTDOWN_GRACE,
        }
    }

    /// Overrides how long cancelled turns and in-flight requests may run after inbound EOF.
    #[must_use]
    pub const fn with_shutdown_grace(mut self, grace: Duration) -> Self {
        self.shutdown_grace = grace;
        self
    }

    /// Serves `router` until `reader` reaches EOF or fails, then shuts down gracefully.
    ///
    /// Shutdown fails every pending server-initiated request closed, cancels active turns,
    /// waits at most the shutdown grace for request tasks (aborting stragglers), and flushes
    /// every frame enqueued before the outbound queue closed.
    ///
    /// # Errors
    /// Returns [`ServerError::Io`] when writing frames to `writer` fails.
    pub async fn serve<R, W>(
        &self,
        router: RpcRouter,
        outbound: OutboundFrames,
        reader: R,
        writer: W,
    ) -> Result<(), ServerError>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let writer_task = tokio::spawn(write_frames(outbound, writer));
        let mut requests = JoinSet::new();
        let mut reader = BufReader::new(reader);
        let mut buffer = Vec::new();
        loop {
            buffer.clear();
            match reader.read_until(b'\n', &mut buffer).await {
                Ok(0) => {
                    tracing::info!("inbound stream reached EOF; shutting down");
                    break;
                }
                Ok(_) => match std::str::from_utf8(&buffer) {
                    Ok(line) => dispatch_line(&router, line, &mut requests).await,
                    Err(_) => {
                        router.peer().send_response(&RpcResponse::err_null(
                            JSON_RPC_PARSE_ERROR,
                            "frame is not valid UTF-8",
                            None,
                        ));
                    }
                },
                Err(err) => {
                    tracing::warn!(error = %err, "inbound stream failed; shutting down");
                    break;
                }
            }
            while requests.try_join_next().is_some() {}
        }

        router.begin_shutdown();
        let deadline = tokio::time::Instant::now() + self.shutdown_grace;
        let drained = tokio::time::timeout_at(deadline, async {
            while requests.join_next().await.is_some() {}
        })
        .await;
        if drained.is_err() {
            tracing::warn!(
                remaining = requests.len(),
                "requests did not settle within the shutdown grace; aborting them"
            );
            requests.shutdown().await;
        }

        router.peer().close();
        match writer_task.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(ServerError::Io(err))) if err.kind() == std::io::ErrorKind::BrokenPipe => {
                tracing::debug!("outbound stream closed by peer (broken pipe)");
                Ok(())
            }
            Ok(Err(err)) => Err(err),
            Err(err) => Err(ServerError::Io(std::io::Error::other(err.to_string()))),
        }
    }
}

async fn dispatch_line(router: &RpcRouter, line: &str, requests: &mut JoinSet<()>) {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return;
    }
    match parse_ndjson_line(trimmed) {
        Ok(RpcMessage::Request(request)) => {
            if RpcRouter::dispatches_inline(&request.method) {
                router.handle_request(request).await;
            } else {
                let router = router.clone();
                requests.spawn(async move { router.handle_request(request).await });
            }
        }
        Ok(RpcMessage::Notification(notification)) => router.handle_notification(&notification),
        Ok(RpcMessage::Response(response)) => router.handle_response(response),
        Err(frame_err) => {
            router.peer().send_response(&frame_err.into_response());
        }
    }
}

async fn write_frames<W>(mut outbound: OutboundFrames, mut writer: W) -> Result<(), ServerError>
where
    W: AsyncWrite + Unpin,
{
    while let Some(line) = outbound.next_line().await {
        let mut frame = line.into_bytes();
        frame.push(b'\n');
        writer.write_all(&frame).await?;
        writer.flush().await?;
    }
    writer.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use hameo_llm::FinishReason;
    use hameo_llm::LlmError;
    use hameo_llm::ModelCallRequest;
    use hameo_llm::ModelCallSpec;
    use hameo_llm::ModelProtocolFamily;
    use hameo_llm::ModelProvider;
    use hameo_llm::ModelRequest;
    use hameo_llm::ModelStream;
    use hameo_llm::StreamChunk;
    use hameo_protocol::BoxFuture;
    use hameo_protocol::CancellationToken;
    use hameo_protocol::JSON_RPC_INVALID_REQUEST;
    use hameo_protocol::JSON_RPC_PARSE_ERROR;
    use hameo_protocol::SessionId;
    use serde_json::Value;
    use serde_json::json;
    use tokio::io::AsyncBufReadExt;
    use tokio::io::AsyncWriteExt;
    use tokio::io::BufReader;
    use tokio::io::Lines;
    use tokio::sync::Notify;

    use super::StdioTransport;
    use crate::assembly::RuntimeAssembler;
    use crate::config::ProviderKind;
    use crate::config::ProviderSectionRequest;
    use crate::config::ServerConfigRequest;
    use crate::router::RpcRouter;
    use crate::transport::client_channel;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "hameo-stdio-test-{label}-{}",
                SessionId::generate()
            ));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct CancelAwareGatedStream {
        gate: Arc<Notify>,
        cancel: CancellationToken,
        chunks: VecDeque<StreamChunk>,
    }

    impl ModelStream for CancelAwareGatedStream {
        fn next_chunk(&mut self) -> BoxFuture<'_, Option<Result<StreamChunk, LlmError>>> {
            Box::pin(async move {
                tokio::select! {
                    biased;
                    () = self.cancel.cancelled() => Some(Err(LlmError::Cancelled)),
                    () = self.gate.notified() => self.chunks.pop_front().map(Ok),
                }
            })
        }
    }

    struct CancelAwareGatedProvider {
        gate: Arc<Notify>,
    }

    impl ModelProvider for CancelAwareGatedProvider {
        fn provider_id(&self) -> &str {
            "mock"
        }

        fn protocol_family(&self) -> ModelProtocolFamily {
            ModelProtocolFamily::OpenAiResponses
        }

        fn resolve_call(&self, request: ModelCallRequest) -> Result<ModelCallSpec, LlmError> {
            Ok(ModelCallSpec {
                provider_id: "mock".to_owned(),
                protocol_family: Some(ModelProtocolFamily::OpenAiResponses),
                model: if request.model.trim().is_empty() {
                    "mock-model".to_owned()
                } else {
                    request.model
                },
                max_output_tokens: request.max_output_tokens.unwrap_or(1024),
                options: request.options,
            })
        }

        fn stream_call<'a>(
            &'a self,
            _request: &'a ModelRequest,
            cancel: &'a CancellationToken,
        ) -> BoxFuture<'a, Result<Box<dyn ModelStream>, LlmError>> {
            let stream: Box<dyn ModelStream> = Box::new(CancelAwareGatedStream {
                gate: Arc::clone(&self.gate),
                cancel: cancel.clone(),
                chunks: VecDeque::from(vec![
                    StreamChunk::TextDelta {
                        delta: "late".to_owned(),
                    },
                    StreamChunk::Done {
                        finish_reason: FinishReason::Stop,
                    },
                ]),
            });
            Box::pin(std::future::ready(Ok(stream)))
        }
    }

    async fn build_router(
        provider: Arc<dyn ModelProvider>,
    ) -> (TempDirGuard, RpcRouter, crate::transport::OutboundFrames) {
        let dir = TempDirGuard::new("transport");
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws).expect("create ws");
        let key_file = dir.path().join("api.key");
        fs::write(&key_file, "sk-stdio-test\n").expect("write key");

        let spec = ServerConfigRequest::for_workspace(
            ProviderSectionRequest::new(
                ProviderKind::OpenAiResponses,
                "http://127.0.0.1:9999/v1",
                "mock-model",
            )
            .with_api_key_file(&key_file),
            &ws,
        )
        .with_session_dir(ws.join(".hameo/sessions"))
        .resolve_with_env(&|_| None)
        .expect("resolve spec");

        let assembled = RuntimeAssembler::from_spec(spec)
            .with_provider(provider)
            .assemble(&CancellationToken::new())
            .await
            .expect("assemble runtime");
        let (peer, outbound) = client_channel();
        let router = RpcRouter::new(Arc::new(assembled), peer);
        (dir, router, outbound)
    }

    async fn read_json_line<R: tokio::io::AsyncBufRead + Unpin>(lines: &mut Lines<R>) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .expect("outbound line before timeout")
            .expect("read outbound line")
            .expect("unexpected outbound EOF");
        serde_json::from_str(&line).expect("valid JSON outbound frame")
    }

    #[tokio::test]
    async fn handles_invalid_utf8_parse_errors_batches_null_ids_and_pipelined_handshake() {
        let gate = Arc::new(Notify::new());
        let (_dir, router, outbound) =
            build_router(Arc::new(CancelAwareGatedProvider { gate })).await;
        let (client_in, server_in) = tokio::io::duplex(8192);
        let (server_out, client_out) = tokio::io::duplex(8192);
        let (mut client_write_half, mut client_read_half) = (client_in, client_out);
        let _ = &mut client_read_half;

        let server_task = tokio::spawn(async move {
            StdioTransport::new()
                .serve(router, outbound, server_in, server_out)
                .await
        });

        let mut lines = BufReader::new(client_read_half).lines();

        // Invalid UTF-8 yields -32700 with id: null.
        client_write_half
            .write_all(&[0xff, 0xfe, b'\n'])
            .await
            .expect("write invalid utf8");
        client_write_half.flush().await.expect("flush");
        let utf8_err = read_json_line(&mut lines).await;
        assert_eq!(utf8_err["id"], Value::Null);
        assert_eq!(utf8_err["error"]["code"], JSON_RPC_PARSE_ERROR);

        // Malformed JSON yields -32700 with id: null.
        client_write_half
            .write_all(b"{bad json\n")
            .await
            .expect("write bad json");
        client_write_half.flush().await.expect("flush");
        let parse_err = read_json_line(&mut lines).await;
        assert_eq!(parse_err["id"], Value::Null);
        assert_eq!(parse_err["error"]["code"], JSON_RPC_PARSE_ERROR);

        // Batch array yields -32600 with id: null.
        client_write_half
            .write_all(br#"[{"jsonrpc":"2.0","id":1,"method":"runtime/ping"}]"#)
            .await
            .expect("write batch");
        client_write_half
            .write_all(b"\n")
            .await
            .expect("write newline");
        client_write_half.flush().await.expect("flush");
        let batch_err = read_json_line(&mut lines).await;
        assert_eq!(batch_err["id"], Value::Null);
        assert_eq!(batch_err["error"]["code"], JSON_RPC_INVALID_REQUEST);

        // Request carrying id: null yields -32600 with id: null.
        client_write_half
            .write_all(br#"{"jsonrpc":"2.0","id":null,"method":"runtime/ping"}"#)
            .await
            .expect("write null-id req");
        client_write_half
            .write_all(b"\n")
            .await
            .expect("write newline");
        client_write_half.flush().await.expect("flush");
        let null_id_err = read_json_line(&mut lines).await;
        assert_eq!(null_id_err["id"], Value::Null);
        assert_eq!(null_id_err["error"]["code"], JSON_RPC_INVALID_REQUEST);

        // Pipelined runtime/initialize + runtime/ping in the same write sees initialized state.
        let pipelined = concat!(
            r#"{"jsonrpc":"2.0","id":10,"method":"runtime/initialize","params":{"client":{"name":"stdio-test","version":"0.1.0"},"protocol_version":"1.0"}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":11,"method":"runtime/ping","params":{}}"#,
            "\n"
        );
        client_write_half
            .write_all(pipelined.as_bytes())
            .await
            .expect("write pipelined handshake + ping");
        client_write_half.flush().await.expect("flush");

        let init_resp = read_json_line(&mut lines).await;
        assert_eq!(init_resp["id"], 10);
        assert_eq!(init_resp["result"]["protocol_version"], "1.0");

        let ping_resp = read_json_line(&mut lines).await;
        assert_eq!(ping_resp["id"], 11);
        assert_eq!(ping_resp["result"]["status"], "ok");

        drop(client_write_half);
        let serve_res = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("server stops on EOF")
            .expect("join serve task");
        assert!(serve_res.is_ok(), "unexpected serve error: {serve_res:?}");
    }

    #[tokio::test]
    async fn concurrent_turn_does_not_block_interrupt_and_eof_cancels_active_turn() {
        let gate = Arc::new(Notify::new());
        let (_dir, router, outbound) =
            build_router(Arc::new(CancelAwareGatedProvider { gate })).await;
        let (mut client_write, server_in) = tokio::io::duplex(8192);
        let (server_out, client_read) = tokio::io::duplex(8192);

        let server_task = tokio::spawn(async move {
            StdioTransport::new()
                .serve(router, outbound, server_in, server_out)
                .await
        });

        let mut lines = BufReader::new(client_read).lines();

        let init_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "runtime/initialize",
            "params": {
                "client": {"name": "stdio-test", "version": "0.1.0"},
                "protocol_version": "1.0"
            }
        });
        client_write
            .write_all(format!("{init_req}\n").as_bytes())
            .await
            .expect("write init");
        client_write.flush().await.expect("flush");
        let init_resp = read_json_line(&mut lines).await;
        assert_eq!(init_resp["id"], 1);

        let create_req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/create",
            "params": {}
        });
        client_write
            .write_all(format!("{create_req}\n").as_bytes())
            .await
            .expect("write session/create");
        client_write.flush().await.expect("flush");

        let mut session_id = None;
        for _ in 0..2 {
            let frame = read_json_line(&mut lines).await;
            if frame.get("id") == Some(&json!(2)) {
                session_id = frame["result"]["session_id"].as_str().map(str::to_owned);
            }
        }
        let session_id = session_id.expect("session_id from session/create");

        // Turn 1: blocked on GatedStream; verify turn/interrupt is not blocked.
        let turn1_req = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "turn/start",
            "params": {
                "session_id": session_id,
                "input": [{"kind": "text", "text": "hold on gate"}]
            }
        });
        client_write
            .write_all(format!("{turn1_req}\n").as_bytes())
            .await
            .expect("write turn 1");
        client_write.flush().await.expect("flush");

        let mut turn1_id = None;
        loop {
            let frame = read_json_line(&mut lines).await;
            if frame.get("id") == Some(&json!(3)) {
                turn1_id = frame["result"]["turn_id"].as_str().map(str::to_owned);
            }
            if frame["method"] == "session/event"
                && frame["params"]["event"]["payload"]["type"] == "model_request_dispatched"
            {
                break;
            }
        }
        let turn1_id = turn1_id.expect("turn 1 id");

        let interrupt_req = json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "turn/interrupt",
            "params": {
                "session_id": session_id,
                "turn_id": turn1_id,
                "reason": "concurrent check"
            }
        });
        client_write
            .write_all(format!("{interrupt_req}\n").as_bytes())
            .await
            .expect("write interrupt");
        client_write.flush().await.expect("flush");

        let mut saw_interrupt_reply = false;
        let mut saw_turn1_interrupted = false;
        while !(saw_interrupt_reply && saw_turn1_interrupted) {
            let frame = read_json_line(&mut lines).await;
            if frame.get("id") == Some(&json!(4)) {
                assert_eq!(frame["result"]["accepted"], true);
                saw_interrupt_reply = true;
            } else if frame["method"] == "session/event"
                && frame["params"]["event"]["payload"]["type"] == "turn_ended"
            {
                assert_eq!(
                    frame["params"]["event"]["payload"]["final_state"],
                    "interrupted"
                );
                saw_turn1_interrupted = true;
            }
        }

        // Turn 2: close client stdin while the turn is active; verify EOF cancels and returns Ok(()).
        let turn2_req = json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "turn/start",
            "params": {
                "session_id": session_id,
                "input": [{"kind": "text", "text": "cancel on EOF"}]
            }
        });
        client_write
            .write_all(format!("{turn2_req}\n").as_bytes())
            .await
            .expect("write turn 2");
        client_write.flush().await.expect("flush");

        loop {
            let frame = read_json_line(&mut lines).await;
            if frame["method"] == "session/event"
                && frame["params"]["event"]["payload"]["type"] == "model_request_dispatched"
            {
                break;
            }
        }

        drop(client_write);

        let mut saw_turn2_interrupted = false;
        while let Ok(Some(line)) = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
            .await
            .expect("read before timeout")
        {
            let frame: Value = serde_json::from_str(&line).expect("valid JSON frame");
            if frame["method"] == "session/event"
                && frame["params"]["event"]["payload"]["type"] == "turn_ended"
            {
                assert_eq!(
                    frame["params"]["event"]["payload"]["final_state"],
                    "interrupted"
                );
                saw_turn2_interrupted = true;
            }
        }
        assert!(
            saw_turn2_interrupted,
            "EOF shutdown must emit turn_ended(interrupted)"
        );

        let serve_res = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("server stops on EOF")
            .expect("join serve task");
        assert!(serve_res.is_ok(), "unexpected serve error: {serve_res:?}");
    }
}
