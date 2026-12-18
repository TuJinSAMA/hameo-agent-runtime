//! Asynchronous full-duplex JSON-RPC 2.0 protocol v1 client for `hameo-cli`.

use std::collections::HashMap;
use std::process::ExitStatus;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering;

use hameo_protocol::JSON_RPC_INVALID_PARAMS;
use hameo_protocol::JsonRpcVersion;
use hameo_protocol::RpcId;
use hameo_protocol::RpcMessage;
use hameo_protocol::RpcRequest;
use hameo_protocol::RpcResponse;
use hameo_protocol::parse_ndjson_line;
use hameo_protocol::wire::v1::ApprovalRequestParams;
use hameo_protocol::wire::v1::ApprovalRequestResult;
use hameo_protocol::wire::v1::ClientCapabilities;
use hameo_protocol::wire::v1::ClientInfo;
use hameo_protocol::wire::v1::EffectResolveParams;
use hameo_protocol::wire::v1::EffectResolveResult;
use hameo_protocol::wire::v1::InitializeParams;
use hameo_protocol::wire::v1::InitializeResult;
use hameo_protocol::wire::v1::InputRequestParams;
use hameo_protocol::wire::v1::InputRequestResult;
use hameo_protocol::wire::v1::PROTOCOL_MAJOR_V1;
use hameo_protocol::wire::v1::PROTOCOL_VERSION_V1;
use hameo_protocol::wire::v1::ParsedProtocolVersion;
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
use hameo_protocol::wire::v1::WireErrorData;
use hameo_protocol::wire::v1::WireSessionEventNotification;
use hameo_protocol::wire::v1::methods;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::AsyncBufReadExt as _;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt as _;
use tokio::io::BufReader;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

use crate::CLI_NAME;
use crate::CLI_VERSION;
use crate::cli::ServerLaunchSpec;
use crate::discovery::resolve_server_binary;
use crate::error::CliError;
use crate::process::ServerProcess;
use crate::process::SpawnedServer;

/// Server-to-client JSON-RPC request arriving over the bidirectional NDJSON stream.
#[derive(Clone, Debug, PartialEq)]
pub enum ServerInboundRequest {
    Approval {
        id: RpcId,
        params: ApprovalRequestParams,
    },
    Input {
        id: RpcId,
        params: InputRequestParams,
    },
    Unknown {
        id: RpcId,
        method: String,
        params: Option<Value>,
    },
}

/// Asynchronous notification or transport status delivered from the reader task.
#[derive(Clone, Debug, PartialEq)]
pub enum ClientInboundEvent {
    SessionEvent(WireSessionEventNotification),
    UnknownNotification {
        method: String,
        params: Option<Value>,
    },
    ProtocolViolation {
        line: String,
        detail: String,
    },
    Disconnected,
}

/// Receiving halves for asynchronous server events and server-to-client requests.
pub struct RpcChannels {
    pub events: mpsc::UnboundedReceiver<ClientInboundEvent>,
    pub requests: mpsc::UnboundedReceiver<ServerInboundRequest>,
}

enum WriteCommand {
    Line(String),
    Close(Option<oneshot::Sender<()>>),
}

type PendingWaiter = oneshot::Sender<Result<RpcResponse, CliError>>;
type PendingMap = HashMap<RpcId, PendingWaiter>;

/// Full-duplex JSON-RPC 2.0 v1 client supporting concurrent calls and bidirectional requests.
#[derive(Clone)]
pub struct RpcClient {
    next_id: Arc<AtomicI64>,
    writer_tx: mpsc::UnboundedSender<WriteCommand>,
    pending: Arc<Mutex<PendingMap>>,
}

impl RpcClient {
    /// Attaches an asynchronous JSON-RPC client to arbitrary byte streams (e.g. child stdio
    /// pipes or `tokio::io::duplex` streams in offline tests).
    #[must_use]
    pub fn from_streams<R, W>(reader: R, writer: W) -> (Self, RpcChannels)
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(HashMap::new()));
        let (writer_tx, writer_rx) = mpsc::unbounded_channel::<WriteCommand>();
        let (events_tx, events_rx) = mpsc::unbounded_channel::<ClientInboundEvent>();
        let (requests_tx, requests_rx) = mpsc::unbounded_channel::<ServerInboundRequest>();

        tokio::spawn(run_writer_task(writer, writer_rx, Arc::clone(&pending)));
        tokio::spawn(run_reader_task(
            reader,
            writer_tx.clone(),
            Arc::clone(&pending),
            events_tx,
            requests_tx,
        ));

        (
            Self {
                next_id: Arc::new(AtomicI64::new(1)),
                writer_tx,
                pending,
            },
            RpcChannels {
                events: events_rx,
                requests: requests_rx,
            },
        )
    }

    /// Sends a typed JSON-RPC request and awaits its response concurrently with other traffic.
    ///
    /// # Errors
    /// Returns [`CliError::Serialization`], [`CliError::ServerDisconnected`],
    /// [`CliError::ProtocolViolation`], or [`CliError::RpcError`].
    pub async fn call<P, R>(&self, method: &str, params: &P) -> Result<R, CliError>
    where
        P: Serialize + Sync,
        R: DeserializeOwned,
    {
        let params_value =
            serde_json::to_value(params).map_err(|err| CliError::Serialization(err.to_string()))?;
        let id = RpcId::Number(self.next_id.fetch_add(1, Ordering::Relaxed));
        let request = RpcRequest {
            jsonrpc: JsonRpcVersion::V2_0,
            id: id.clone(),
            method: method.to_owned(),
            params: Some(params_value),
        };
        let encoded = serde_json::to_string(&request)
            .map_err(|err| CliError::Serialization(err.to_string()))?;

        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            guard.insert(id.clone(), tx);
        }

        if self.writer_tx.send(WriteCommand::Line(encoded)).is_err() {
            let mut guard = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            guard.remove(&id);
            return Err(CliError::ServerDisconnected {
                detail: "RPC writer channel closed".to_owned(),
            });
        }

        let response = rx.await.map_err(|_| CliError::ServerDisconnected {
            detail: format!("RPC stream closed before `{method}` completed"),
        })??;

        if let Some(err_obj) = response.error {
            let data = err_obj
                .data
                .as_ref()
                .and_then(|val| serde_json::from_value::<WireErrorData>(val.clone()).ok());
            return Err(CliError::RpcError {
                code: err_obj.code,
                message: err_obj.message,
                data,
            });
        }

        let Some(result_val) = response.result else {
            return Err(CliError::ProtocolViolation {
                detail: format!("response for `{method}` contained neither `result` nor `error`"),
            });
        };

        serde_json::from_value(result_val).map_err(|err| CliError::ProtocolViolation {
            detail: format!("invalid `{method}` response payload: {err}"),
        })
    }

    /// Executes the mandatory `runtime/initialize` handshake and verifies protocol major `1`.
    ///
    /// # Errors
    /// Returns [`CliError::HandshakeFailed`], [`CliError::ProtocolViolation`], or
    /// [`CliError::ServerDisconnected`].
    pub async fn initialize(&self) -> Result<InitializeResult, CliError> {
        let params = InitializeParams {
            client: ClientInfo {
                name: CLI_NAME.to_owned(),
                version: CLI_VERSION.to_owned(),
            },
            protocol_version: PROTOCOL_VERSION_V1.to_owned(),
            capabilities: Some(ClientCapabilities {
                supports_approval_requests: true,
                supports_input_requests: true,
                supports_stream_deltas: true,
            }),
        };

        let result: InitializeResult = self
            .call(methods::RUNTIME_INITIALIZE, &params)
            .await
            .map_err(|err| match err {
                CliError::ProtocolViolation { .. } => err,
                other => CliError::HandshakeFailed {
                    reason: other.to_string(),
                },
            })?;

        let parsed = ParsedProtocolVersion::parse(&result.protocol_version).map_err(|err| {
            CliError::HandshakeFailed {
                reason: err.to_string(),
            }
        })?;
        if parsed.major != PROTOCOL_MAJOR_V1 {
            return Err(CliError::HandshakeFailed {
                reason: format!(
                    "unsupported server protocol major version {} (expected {PROTOCOL_MAJOR_V1}.x)",
                    parsed.major
                ),
            });
        }
        Ok(result)
    }

    /// Calls `runtime/ping`.
    ///
    /// # Errors
    /// Returns [`CliError`] if the RPC call fails or the transport disconnects.
    pub async fn ping(&self) -> Result<PingResult, CliError> {
        self.call(methods::RUNTIME_PING, &PingParams {}).await
    }

    /// Calls `session/create`.
    ///
    /// # Errors
    /// Returns [`CliError`] if session creation fails or the transport disconnects.
    pub async fn session_create(
        &self,
        params: &SessionCreateParams,
    ) -> Result<SessionCreateResult, CliError> {
        self.call(methods::SESSION_CREATE, params).await
    }

    /// Calls `session/list`.
    ///
    /// # Errors
    /// Returns [`CliError`] if listing sessions fails or the transport disconnects.
    pub async fn session_list(
        &self,
        params: &SessionListParams,
    ) -> Result<SessionListResult, CliError> {
        self.call(methods::SESSION_LIST, params).await
    }

    /// Calls `session/load`.
    ///
    /// # Errors
    /// Returns [`CliError`] if loading the session fails or the transport disconnects.
    pub async fn session_load(
        &self,
        params: &SessionLoadParams,
    ) -> Result<SessionLoadResult, CliError> {
        self.call(methods::SESSION_LOAD, params).await
    }

    /// Calls `turn/start`.
    ///
    /// # Errors
    /// Returns [`CliError`] if starting the turn fails or the transport disconnects.
    pub async fn turn_start(&self, params: &TurnStartParams) -> Result<TurnStartResult, CliError> {
        self.call(methods::TURN_START, params).await
    }

    /// Calls `turn/interrupt`.
    ///
    /// # Errors
    /// Returns [`CliError`] if interrupting the turn fails or the transport disconnects.
    pub async fn turn_interrupt(
        &self,
        params: &TurnInterruptParams,
    ) -> Result<TurnInterruptResult, CliError> {
        self.call(methods::TURN_INTERRUPT, params).await
    }

    /// Calls `turn/steer`.
    ///
    /// # Errors
    /// Returns [`CliError`] if steering the turn fails or the transport disconnects.
    pub async fn turn_steer(&self, params: &TurnSteerParams) -> Result<TurnSteerResult, CliError> {
        self.call(methods::TURN_STEER, params).await
    }

    /// Calls `turn/reconcile`.
    ///
    /// # Errors
    /// Returns [`CliError`] if reconciliation fails or the transport disconnects.
    pub async fn turn_reconcile(
        &self,
        params: &TurnReconcileParams,
    ) -> Result<TurnReconcileResult, CliError> {
        self.call(methods::TURN_RECONCILE, params).await
    }

    /// Calls `effect/resolve`.
    ///
    /// # Errors
    /// Returns [`CliError`] if manual effect resolution fails or the transport disconnects.
    pub async fn effect_resolve(
        &self,
        params: &EffectResolveParams,
    ) -> Result<EffectResolveResult, CliError> {
        self.call(methods::EFFECT_RESOLVE, params).await
    }

    /// Calls `turn/resume`.
    ///
    /// # Errors
    /// Returns [`CliError`] if resuming the turn fails or the transport disconnects.
    pub async fn turn_resume(
        &self,
        params: &TurnResumeParams,
    ) -> Result<TurnResumeResult, CliError> {
        self.call(methods::TURN_RESUME, params).await
    }

    /// Sends a successful JSON-RPC response to a server-to-client request.
    ///
    /// # Errors
    /// Returns [`CliError::Serialization`] or [`CliError::ServerDisconnected`].
    pub fn respond_ok<T: Serialize>(&self, id: RpcId, result: &T) -> Result<(), CliError> {
        let result_val =
            serde_json::to_value(result).map_err(|err| CliError::Serialization(err.to_string()))?;
        let response = RpcResponse::ok(id, result_val);
        self.send_response(&response)
    }

    /// Sends a JSON-RPC error response to a server-to-client request.
    ///
    /// # Errors
    /// Returns [`CliError::Serialization`] or [`CliError::ServerDisconnected`].
    pub fn respond_error(
        &self,
        id: RpcId,
        code: i64,
        message: impl Into<String>,
        data: Option<Value>,
    ) -> Result<(), CliError> {
        let response = RpcResponse::err(Some(id), code, message, data);
        self.send_response(&response)
    }

    /// Replies to an inbound `approval/request` server request.
    ///
    /// # Errors
    /// Returns [`CliError::Serialization`] or [`CliError::ServerDisconnected`].
    pub fn respond_approval(
        &self,
        id: RpcId,
        decision: &ApprovalRequestResult,
    ) -> Result<(), CliError> {
        self.respond_ok(id, decision)
    }

    /// Replies to an inbound `input/request` server request.
    ///
    /// # Errors
    /// Returns [`CliError::Serialization`] or [`CliError::ServerDisconnected`].
    pub fn respond_input(&self, id: RpcId, result: &InputRequestResult) -> Result<(), CliError> {
        self.respond_ok(id, result)
    }

    /// Shuts down and drops the outbound write stream so the server observes `stdin` EOF.
    pub async fn close(&self) {
        let (tx, rx) = oneshot::channel();
        if self.writer_tx.send(WriteCommand::Close(Some(tx))).is_ok() {
            let _ = rx.await;
        }
    }

    fn send_response(&self, response: &RpcResponse) -> Result<(), CliError> {
        let encoded = serde_json::to_string(response)
            .map_err(|err| CliError::Serialization(err.to_string()))?;
        self.writer_tx
            .send(WriteCommand::Line(encoded))
            .map_err(|_| CliError::ServerDisconnected {
                detail: "RPC writer channel closed".to_owned(),
            })
    }
}

/// Live `hameo-server` child process paired with an initialized protocol v1 [`RpcClient`].
pub struct ConnectedServer {
    pub process: ServerProcess,
    pub client: RpcClient,
    pub channels: RpcChannels,
    pub initialize: InitializeResult,
}

impl ConnectedServer {
    /// Discovers, spawns, and completes the mandatory `runtime/initialize` handshake with
    /// `hameo-server`.
    ///
    /// If the server exits before completing the handshake with exit code `2` and a config
    /// error diagnostic, returns [`CliError::ServerConfigError`] (exit code `2`) rather than
    /// [`CliError::HandshakeFailed`] (exit code `6`).
    ///
    /// # Errors
    /// Returns [`CliError`] if discovery, spawning, handshake, or protocol framing fails.
    pub async fn connect(spec: &ServerLaunchSpec) -> Result<Self, CliError> {
        let binary = resolve_server_binary(spec.server_path.as_deref())?;
        let SpawnedServer {
            mut process,
            stdin,
            stdout,
        } = ServerProcess::spawn(&binary, spec)?;
        let (client, channels) = RpcClient::from_streams(stdout, stdin);

        match client.initialize().await {
            Ok(initialize) => Ok(Self {
                process,
                client,
                channels,
                initialize,
            }),
            Err(err) => {
                client.close().await;
                let status = process.shutdown().await.ok().flatten();
                let classified = process.classify_startup_failure(status, err.to_string());
                if matches!(classified, CliError::ServerConfigError { .. }) {
                    Err(classified)
                } else if matches!(err, CliError::ProtocolViolation { .. }) {
                    Err(err)
                } else {
                    Err(classified)
                }
            }
        }
    }

    /// Closes the server's `stdin` stream and waits through three-stage zero-orphan shutdown.
    ///
    /// # Errors
    /// Returns [`CliError::Io`] if waiting on the child process fails.
    pub async fn shutdown(mut self) -> Result<Option<ExitStatus>, CliError> {
        self.client.close().await;
        self.process.shutdown().await
    }
}

async fn run_writer_task<W>(
    mut writer: W,
    mut writer_rx: mpsc::UnboundedReceiver<WriteCommand>,
    pending: Arc<Mutex<PendingMap>>,
) where
    W: AsyncWrite + Unpin + Send + 'static,
{
    while let Some(cmd) = writer_rx.recv().await {
        match cmd {
            WriteCommand::Line(line) => {
                if let Err(err) = write_ndjson_line(&mut writer, &line).await {
                    fail_all_pending(&pending, || CliError::ServerDisconnected {
                        detail: format!("failed writing to server stdin: {err}"),
                    });
                    break;
                }
            }
            WriteCommand::Close(ack) => {
                let _ = writer.shutdown().await;
                drop(writer);
                if let Some(tx) = ack {
                    let _ = tx.send(());
                }
                return;
            }
        }
    }
    let _ = writer.shutdown().await;
}

async fn write_ndjson_line<W: AsyncWrite + Unpin>(
    writer: &mut W,
    line: &str,
) -> std::io::Result<()> {
    writer.write_all(line.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await
}

async fn run_reader_task<R>(
    reader: R,
    writer_tx: mpsc::UnboundedSender<WriteCommand>,
    pending: Arc<Mutex<PendingMap>>,
    events_tx: mpsc::UnboundedSender<ClientInboundEvent>,
    requests_tx: mpsc::UnboundedSender<ServerInboundRequest>,
) where
    R: AsyncRead + Unpin + Send + 'static,
{
    let mut lines = BufReader::new(reader).lines();
    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match parse_ndjson_line(trimmed) {
                    Ok(RpcMessage::Response(resp)) => {
                        if let Some(ref id) = resp.id {
                            let waiter = {
                                let mut guard =
                                    pending.lock().unwrap_or_else(PoisonError::into_inner);
                                guard.remove(id)
                            };
                            if let Some(tx) = waiter {
                                let _ = tx.send(Ok(resp));
                            }
                        } else {
                            let detail =
                                format!("server sent response with `id: null`: {:?}", resp.error);
                            fail_all_pending(&pending, || CliError::ProtocolViolation {
                                detail: detail.clone(),
                            });
                            let _ = events_tx.send(ClientInboundEvent::ProtocolViolation {
                                line: trimmed.to_owned(),
                                detail,
                            });
                            break;
                        }
                    }
                    Ok(RpcMessage::Notification(notif)) => {
                        if notif.method == methods::SESSION_EVENT {
                            let payload = notif.params.unwrap_or(Value::Null);
                            match serde_json::from_value::<WireSessionEventNotification>(payload) {
                                Ok(event) => {
                                    let _ = events_tx.send(ClientInboundEvent::SessionEvent(event));
                                }
                                Err(err) => {
                                    let detail = format!("invalid `session/event` payload: {err}");
                                    fail_all_pending(&pending, || CliError::ProtocolViolation {
                                        detail: detail.clone(),
                                    });
                                    let _ = events_tx.send(ClientInboundEvent::ProtocolViolation {
                                        line: trimmed.to_owned(),
                                        detail,
                                    });
                                    break;
                                }
                            }
                        } else {
                            let _ = events_tx.send(ClientInboundEvent::UnknownNotification {
                                method: notif.method,
                                params: notif.params,
                            });
                        }
                    }
                    Ok(RpcMessage::Request(req)) => {
                        handle_server_request(req, &writer_tx, &requests_tx);
                    }
                    Err(err) => {
                        let detail = err.to_string();
                        fail_all_pending(&pending, || CliError::ProtocolViolation {
                            detail: detail.clone(),
                        });
                        let _ = events_tx.send(ClientInboundEvent::ProtocolViolation {
                            line: trimmed.to_owned(),
                            detail,
                        });
                        break;
                    }
                }
            }
            Ok(None) => {
                fail_all_pending(&pending, || CliError::ServerDisconnected {
                    detail: "server closed stdout".to_owned(),
                });
                let _ = events_tx.send(ClientInboundEvent::Disconnected);
                break;
            }
            Err(err) => {
                let reason = format!("error reading server stdout: {err}");
                fail_all_pending(&pending, || CliError::ServerDisconnected {
                    detail: reason.clone(),
                });
                let _ = events_tx.send(ClientInboundEvent::Disconnected);
                break;
            }
        }
    }
}

fn handle_server_request(
    req: RpcRequest,
    writer_tx: &mpsc::UnboundedSender<WriteCommand>,
    requests_tx: &mpsc::UnboundedSender<ServerInboundRequest>,
) {
    match req.method.as_str() {
        methods::APPROVAL_REQUEST => {
            let payload = req.params.unwrap_or(Value::Null);
            match serde_json::from_value::<ApprovalRequestParams>(payload) {
                Ok(params) => {
                    let _ = requests_tx.send(ServerInboundRequest::Approval { id: req.id, params });
                }
                Err(err) => {
                    send_invalid_params(
                        writer_tx,
                        req.id,
                        format!("invalid approval/request: {err}"),
                    );
                }
            }
        }
        methods::INPUT_REQUEST => {
            let payload = req.params.unwrap_or(Value::Null);
            match serde_json::from_value::<InputRequestParams>(payload) {
                Ok(params) => {
                    let _ = requests_tx.send(ServerInboundRequest::Input { id: req.id, params });
                }
                Err(err) => {
                    send_invalid_params(writer_tx, req.id, format!("invalid input/request: {err}"));
                }
            }
        }
        _ => {
            let _ = requests_tx.send(ServerInboundRequest::Unknown {
                id: req.id,
                method: req.method,
                params: req.params,
            });
        }
    }
}

fn send_invalid_params(
    writer_tx: &mpsc::UnboundedSender<WriteCommand>,
    id: RpcId,
    message: String,
) {
    let response = RpcResponse::err(Some(id), JSON_RPC_INVALID_PARAMS, message, None);
    if let Ok(encoded) = serde_json::to_string(&response) {
        let _ = writer_tx.send(WriteCommand::Line(encoded));
    }
}

fn fail_all_pending<F>(pending: &Arc<Mutex<PendingMap>>, mut make_err: F)
where
    F: FnMut() -> CliError,
{
    let waiters: Vec<PendingWaiter> = {
        let mut guard = pending.lock().unwrap_or_else(PoisonError::into_inner);
        guard.drain().map(|(_, tx)| tx).collect()
    };
    for waiter in waiters {
        let _ = waiter.send(Err(make_err()));
    }
}

#[cfg(test)]
mod tests {
    use hameo_protocol::EffectClass;
    use hameo_protocol::EffectDeclaration;
    use hameo_protocol::EffectId;
    use hameo_protocol::EffectState;
    use hameo_protocol::ErrorCode;
    use hameo_protocol::FailureKind;
    use hameo_protocol::JSON_RPC_INVALID_PARAMS;
    use hameo_protocol::JsonRpcVersion;
    use hameo_protocol::ReconcileOutcome;
    use hameo_protocol::RpcId;
    use hameo_protocol::RpcMessage;
    use hameo_protocol::RpcNotification;
    use hameo_protocol::RpcRequest;
    use hameo_protocol::RpcResponse;
    use hameo_protocol::SessionId;
    use hameo_protocol::StepId;
    use hameo_protocol::ToolCallId;
    use hameo_protocol::TurnId;
    use hameo_protocol::parse_ndjson_line;
    use hameo_protocol::wire::v1::EffectResolveParams;
    use hameo_protocol::wire::v1::InitializeResult;
    use hameo_protocol::wire::v1::InputRequestResult;
    use hameo_protocol::wire::v1::PingResult;
    use hameo_protocol::wire::v1::ServerCapabilities;
    use hameo_protocol::wire::v1::ServerInfo;
    use hameo_protocol::wire::v1::SessionCreateParams;
    use hameo_protocol::wire::v1::SessionListParams;
    use hameo_protocol::wire::v1::SessionLoadParams;
    use hameo_protocol::wire::v1::TurnInterruptParams;
    use hameo_protocol::wire::v1::TurnReconcileParams;
    use hameo_protocol::wire::v1::TurnResumeParams;
    use hameo_protocol::wire::v1::TurnStartParams;
    use hameo_protocol::wire::v1::TurnSteerParams;
    use hameo_protocol::wire::v1::WireApprovalDecision;
    use hameo_protocol::wire::v1::WireApprovalMode;
    use hameo_protocol::wire::v1::WireContentPart;
    use hameo_protocol::wire::v1::WireSessionEventNotification;
    use hameo_protocol::wire::v1::WireSessionEventPayload;
    use hameo_protocol::wire::v1::WireStreamDelta;
    use hameo_protocol::wire::v1::json_rpc_code;
    use hameo_protocol::wire::v1::methods;
    use hameo_protocol::wire::v1::rpc_error_with_data;
    use serde_json::Value;
    use serde_json::json;
    use tokio::io::AsyncBufReadExt as _;
    use tokio::io::AsyncWriteExt as _;
    use tokio::io::BufReader;

    use super::ClientInboundEvent;
    use super::RpcClient;
    use super::ServerInboundRequest;
    use crate::error::CliError;
    use crate::error::CliExitCode;

    fn sample_init_result(version: &str) -> Value {
        serde_json::to_value(InitializeResult {
            server: ServerInfo {
                name: "hameo-server".to_owned(),
                version: "0.1.0".to_owned(),
            },
            protocol_version: version.to_owned(),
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
        })
        .expect("serialize InitializeResult")
    }

    #[tokio::test]
    async fn initializes_dispatches_all_methods_handles_bidirectional_requests_and_concurrent_interrupt()
     {
        let (client_read, mut server_write) = tokio::io::duplex(16 * 1024);
        let (server_read, client_write) = tokio::io::duplex(16 * 1024);
        let (client, mut channels) = RpcClient::from_streams(client_read, client_write);

        let session_id = SessionId::generate();
        let turn_id = TurnId::generate();
        let step_id = StepId::generate();
        let call_id = ToolCallId::generate();
        let effect_id = EffectId::generate();
        let sid_clone = session_id.clone();
        let tid_clone = turn_id.clone();
        let step_clone = step_id.clone();
        let call_clone = call_id.clone();
        let eff_clone = effect_id.clone();

        let server_task = tokio::spawn(async move {
            let mut lines = BufReader::new(server_read).lines();
            let mut seen_methods = Vec::new();
            let mut pending_turn_start_id: Option<RpcId> = None;

            while let Some(line) = lines.next_line().await.expect("read line") {
                let msg = parse_ndjson_line(&line).expect("valid rpc frame");
                match msg {
                    RpcMessage::Request(req) => {
                        seen_methods.push(req.method.clone());
                        match req.method.as_str() {
                            methods::RUNTIME_INITIALIZE => {
                                let resp = RpcResponse::ok(req.id, sample_init_result("1.0"));
                                server_write
                                    .write_all(
                                        format!("{}\n", serde_json::to_string(&resp).unwrap())
                                            .as_bytes(),
                                    )
                                    .await
                                    .unwrap();
                            }
                            methods::RUNTIME_PING => {
                                let resp = RpcResponse::ok(
                                    req.id,
                                    serde_json::to_value(PingResult {
                                        status: "ok".to_owned(),
                                        protocol_version: "1.0".to_owned(),
                                        server_version: "0.1.0".to_owned(),
                                    })
                                    .unwrap(),
                                );
                                server_write
                                    .write_all(
                                        format!("{}\n", serde_json::to_string(&resp).unwrap())
                                            .as_bytes(),
                                    )
                                    .await
                                    .unwrap();
                            }
                            methods::SESSION_CREATE => {
                                let resp = RpcResponse::ok(
                                    req.id,
                                    json!({
                                        "session_id": sid_clone,
                                        "created_at_ms": 100,
                                        "approval_mode": "ask"
                                    }),
                                );
                                server_write
                                    .write_all(
                                        format!("{}\n", serde_json::to_string(&resp).unwrap())
                                            .as_bytes(),
                                    )
                                    .await
                                    .unwrap();
                            }
                            methods::SESSION_LIST => {
                                let resp = RpcResponse::ok(req.id, json!({ "sessions": [] }));
                                server_write
                                    .write_all(
                                        format!("{}\n", serde_json::to_string(&resp).unwrap())
                                            .as_bytes(),
                                    )
                                    .await
                                    .unwrap();
                            }
                            methods::SESSION_LOAD => {
                                let resp = RpcResponse::ok(
                                    req.id,
                                    json!({
                                        "session": {
                                            "session_id": sid_clone,
                                            "created_at_ms": 100,
                                            "updated_at_ms": 100,
                                            "event_count": 0,
                                            "turn_count": 0
                                        },
                                        "replayed_count": 0
                                    }),
                                );
                                server_write
                                    .write_all(
                                        format!("{}\n", serde_json::to_string(&resp).unwrap())
                                            .as_bytes(),
                                    )
                                    .await
                                    .unwrap();
                            }
                            methods::TURN_START => {
                                // Hold response briefly and send approval + input + interrupt race.
                                pending_turn_start_id = Some(req.id);
                                let approval_req = RpcRequest {
                                    jsonrpc: JsonRpcVersion::V2_0,
                                    id: RpcId::String("srv-app-1".to_owned()),
                                    method: methods::APPROVAL_REQUEST.to_owned(),
                                    params: Some(json!({
                                        "session_id": sid_clone,
                                        "turn_id": tid_clone,
                                        "step_id": step_clone,
                                        "call_id": call_clone,
                                        "tool_name": "write_file",
                                        "summary": "write foo.txt",
                                        "effect": {
                                            "effect_class": "idempotent_write",
                                            "resource_scope": "workspace:fs",
                                            "requires_idempotency_key": false
                                        }
                                    })),
                                };
                                server_write
                                    .write_all(
                                        format!(
                                            "{}\n",
                                            serde_json::to_string(&approval_req).unwrap()
                                        )
                                        .as_bytes(),
                                    )
                                    .await
                                    .unwrap();
                            }
                            methods::TURN_INTERRUPT => {
                                // Complete held turn/start after turn/interrupt arrives concurrently!
                                if let Some(start_id) = pending_turn_start_id.take() {
                                    let start_resp = RpcResponse::ok(
                                        start_id,
                                        json!({
                                            "session_id": sid_clone,
                                            "turn_id": tid_clone
                                        }),
                                    );
                                    server_write
                                        .write_all(
                                            format!(
                                                "{}\n",
                                                serde_json::to_string(&start_resp).unwrap()
                                            )
                                            .as_bytes(),
                                        )
                                        .await
                                        .unwrap();
                                }
                                let resp = RpcResponse::ok(
                                    req.id,
                                    json!({
                                        "session_id": sid_clone,
                                        "turn_id": tid_clone,
                                        "accepted": true
                                    }),
                                );
                                server_write
                                    .write_all(
                                        format!("{}\n", serde_json::to_string(&resp).unwrap())
                                            .as_bytes(),
                                    )
                                    .await
                                    .unwrap();
                            }
                            methods::TURN_STEER => {
                                let resp = RpcResponse::ok(
                                    req.id,
                                    json!({
                                        "session_id": sid_clone,
                                        "turn_id": tid_clone,
                                        "accepted": true
                                    }),
                                );
                                server_write
                                    .write_all(
                                        format!("{}\n", serde_json::to_string(&resp).unwrap())
                                            .as_bytes(),
                                    )
                                    .await
                                    .unwrap();
                            }
                            methods::TURN_RECONCILE => {
                                let resp = RpcResponse::ok(
                                    req.id,
                                    json!({
                                        "session_id": sid_clone,
                                        "turn_id": tid_clone,
                                        "items": [],
                                        "all_settled": false
                                    }),
                                );
                                server_write
                                    .write_all(
                                        format!("{}\n", serde_json::to_string(&resp).unwrap())
                                            .as_bytes(),
                                    )
                                    .await
                                    .unwrap();
                            }
                            methods::EFFECT_RESOLVE => {
                                let resp = RpcResponse::ok(
                                    req.id,
                                    json!({
                                        "session_id": sid_clone,
                                        "turn_id": tid_clone,
                                        "effect_id": eff_clone,
                                        "resulting_state": EffectState::Succeeded,
                                        "all_settled": true
                                    }),
                                );
                                server_write
                                    .write_all(
                                        format!("{}\n", serde_json::to_string(&resp).unwrap())
                                            .as_bytes(),
                                    )
                                    .await
                                    .unwrap();
                            }
                            methods::TURN_RESUME => {
                                let resp = RpcResponse::ok(
                                    req.id,
                                    json!({
                                        "session_id": sid_clone,
                                        "turn_id": tid_clone
                                    }),
                                );
                                server_write
                                    .write_all(
                                        format!("{}\n", serde_json::to_string(&resp).unwrap())
                                            .as_bytes(),
                                    )
                                    .await
                                    .unwrap();
                            }
                            other => panic!("unexpected method {other}"),
                        }
                    }
                    RpcMessage::Response(resp) => {
                        if resp.id == Some(RpcId::String("srv-app-1".to_owned())) {
                            // Also verify input/request round-trip and malformed params auto -32602.
                            let input_req = RpcRequest {
                                jsonrpc: JsonRpcVersion::V2_0,
                                id: RpcId::String("srv-inp-1".to_owned()),
                                method: methods::INPUT_REQUEST.to_owned(),
                                params: Some(json!({
                                    "session_id": sid_clone,
                                    "turn_id": tid_clone,
                                    "request_id": "req-1",
                                    "prompt": "Enter branch:"
                                })),
                            };
                            let bad_approval = RpcRequest {
                                jsonrpc: JsonRpcVersion::V2_0,
                                id: RpcId::String("srv-bad-app".to_owned()),
                                method: methods::APPROVAL_REQUEST.to_owned(),
                                params: Some(json!({ "broken": true })),
                            };
                            server_write
                                .write_all(
                                    format!(
                                        "{}\n{}\n",
                                        serde_json::to_string(&input_req).unwrap(),
                                        serde_json::to_string(&bad_approval).unwrap(),
                                    )
                                    .as_bytes(),
                                )
                                .await
                                .unwrap();
                        } else if resp.id == Some(RpcId::String("srv-bad-app".to_owned())) {
                            assert_eq!(
                                resp.error.as_ref().map(|e| e.code),
                                Some(JSON_RPC_INVALID_PARAMS)
                            );
                        }
                    }
                    RpcMessage::Notification(_) => {}
                }
            }
            seen_methods
        });

        let init = client.initialize().await.expect("initialize");
        assert_eq!(init.protocol_version, "1.0");
        assert_eq!(client.ping().await.expect("ping").status, "ok");

        let created = client
            .session_create(&SessionCreateParams {
                session_id: Some(session_id.clone()),
                ..SessionCreateParams::default()
            })
            .await
            .expect("session_create");
        assert_eq!(created.session_id, session_id);
        let listed = client
            .session_list(&SessionListParams::default())
            .await
            .expect("session_list");
        assert!(listed.sessions.is_empty());
        let loaded = client
            .session_load(&SessionLoadParams {
                session_id: session_id.clone(),
                from_seq: None,
            })
            .await
            .expect("session_load");
        assert_eq!(loaded.session.session_id, session_id);

        // Run turn_start concurrently with turn_interrupt and bidirectional approval/input replies.
        let turn_start_params = TurnStartParams {
            session_id: session_id.clone(),
            turn_id: Some(turn_id.clone()),
            input: vec![WireContentPart::Text {
                text: "hi".to_owned(),
            }],
            approval_mode: None,
            model_override: None,
        };
        let start_fut = client.turn_start(&turn_start_params);

        let client_clone = client.clone();
        let responder = tokio::spawn(async move {
            let mut got_approval = false;
            let mut got_input = false;
            while !(got_approval && got_input) {
                match channels.requests.recv().await.expect("inbound request") {
                    ServerInboundRequest::Approval { id, params } => {
                        assert_eq!(params.tool_name, "write_file");
                        client_clone
                            .respond_approval(id, &WireApprovalDecision::AllowOnce)
                            .expect("reply approval");
                        got_approval = true;
                        // Send concurrent interrupt while turn_start hasn't resolved yet.
                        let intr = client_clone
                            .turn_interrupt(&TurnInterruptParams {
                                session_id: params.session_id,
                                turn_id: params.turn_id,
                                reason: Some("ctrl-c".to_owned()),
                            })
                            .await
                            .expect("turn_interrupt");
                        assert!(intr.accepted);
                    }
                    ServerInboundRequest::Input { id, params } => {
                        assert_eq!(params.prompt, "Enter branch:");
                        client_clone
                            .respond_input(
                                id,
                                &InputRequestResult::Submitted {
                                    value: "main".to_owned(),
                                },
                            )
                            .expect("reply input");
                        got_input = true;
                    }
                    ServerInboundRequest::Unknown { .. } => {}
                }
            }
        });

        let started = start_fut.await.expect("turn_start");
        assert_eq!(started.turn_id, turn_id);
        responder.await.expect("responder");

        let steered = client
            .turn_steer(&TurnSteerParams {
                session_id: session_id.clone(),
                turn_id: turn_id.clone(),
                input: vec![WireContentPart::Text {
                    text: "steer".to_owned(),
                }],
            })
            .await
            .expect("turn_steer");
        assert!(steered.accepted);

        let reconciled = client
            .turn_reconcile(&TurnReconcileParams {
                session_id: session_id.clone(),
                turn_id: turn_id.clone(),
            })
            .await
            .expect("turn_reconcile");
        assert!(!reconciled.all_settled);

        let resolved = client
            .effect_resolve(&EffectResolveParams {
                session_id: session_id.clone(),
                turn_id: turn_id.clone(),
                effect_id,
                outcome: ReconcileOutcome::ConfirmedSucceeded {
                    summary: "done".to_owned(),
                },
            })
            .await
            .expect("effect_resolve");
        assert!(resolved.all_settled);

        let resumed = client
            .turn_resume(&TurnResumeParams {
                session_id,
                turn_id,
                approval_mode: None,
                model_override: None,
            })
            .await
            .expect("turn_resume");
        assert_eq!(resumed.session_id, created.session_id);

        client.close().await;
        let seen = server_task.await.expect("server task");
        assert_eq!(seen.len(), 11);
        let _ = (EffectDeclaration {
            effect_class: EffectClass::ReadOnly,
            resource_scope: String::new(),
            requires_idempotency_key: false,
        },);
    }

    #[tokio::test]
    async fn rejects_incompatible_major_protocol_version_with_exit_code_6() {
        let (client_read, mut server_write) = tokio::io::duplex(4096);
        let (server_read, client_write) = tokio::io::duplex(4096);
        let (client, _channels) = RpcClient::from_streams(client_read, client_write);

        tokio::spawn(async move {
            let mut lines = BufReader::new(server_read).lines();
            if let Some(line) = lines.next_line().await.unwrap() {
                let RpcMessage::Request(req) = parse_ndjson_line(&line).unwrap() else {
                    panic!("expected request");
                };
                let resp = RpcResponse::ok(req.id, sample_init_result("2.0"));
                server_write
                    .write_all(format!("{}\n", serde_json::to_string(&resp).unwrap()).as_bytes())
                    .await
                    .unwrap();
            }
        });

        let err = client
            .initialize()
            .await
            .expect_err("major version 2 must fail");
        assert_eq!(err.exit_code(), CliExitCode::ServerConnection);
    }

    #[tokio::test]
    async fn tolerates_forward_compatible_unknown_events_deltas_and_notifications() {
        let (client_read, mut server_write) = tokio::io::duplex(8192);
        let (_server_read, client_write) = tokio::io::duplex(1024);
        let (_client, mut channels) = RpcClient::from_streams(client_read, client_write);

        let sid = SessionId::generate();
        let tid = TurnId::generate();
        let stid = StepId::generate();

        let unknown_payload_notif = RpcNotification {
            jsonrpc: JsonRpcVersion::V2_0,
            method: methods::SESSION_EVENT.to_owned(),
            params: Some(json!({
                "kind": "persisted",
                "session_id": sid,
                "event": {
                    "seq": 1,
                    "timestamp_ms": 100,
                    "schema_version": 1,
                    "visibility": "audit_only",
                    "ignorable": true,
                    "payload": {
                        "type": "future_event_v1_9",
                        "extra": 42
                    }
                }
            })),
        };
        let unknown_delta_notif = RpcNotification {
            jsonrpc: JsonRpcVersion::V2_0,
            method: methods::SESSION_EVENT.to_owned(),
            params: Some(json!({
                "kind": "stream_delta",
                "session_id": sid,
                "turn_id": tid,
                "step_id": stid,
                "delta": {
                    "delta_kind": "future_audio_chunk",
                    "bytes": "AAAA"
                }
            })),
        };
        let unknown_kind_notif = RpcNotification {
            jsonrpc: JsonRpcVersion::V2_0,
            method: methods::SESSION_EVENT.to_owned(),
            params: Some(json!({
                "kind": "future_notice",
                "session_id": sid,
                "detail": "ok"
            })),
        };
        let unknown_method_notif = RpcNotification {
            jsonrpc: JsonRpcVersion::V2_0,
            method: "future/telemetry".to_owned(),
            params: Some(json!({ "ok": true })),
        };

        for frame in [
            unknown_payload_notif,
            unknown_delta_notif,
            unknown_kind_notif,
            unknown_method_notif,
        ] {
            server_write
                .write_all(format!("{}\n", serde_json::to_string(&frame).unwrap()).as_bytes())
                .await
                .unwrap();
        }
        drop(server_write);

        match channels.events.recv().await.expect("ev 1") {
            ClientInboundEvent::SessionEvent(WireSessionEventNotification::Known(inner)) => {
                match *inner {
                    hameo_protocol::wire::v1::KnownSessionEventNotification::Persisted {
                        event,
                        ..
                    } => {
                        assert!(matches!(
                            event.payload,
                            WireSessionEventPayload::Unknown { ref event_type, .. }
                            if event_type == "future_event_v1_9"
                        ));
                    }
                    other => panic!("unexpected notification {other:?}"),
                }
            }
            other => panic!("unexpected event {other:?}"),
        }

        match channels.events.recv().await.expect("ev 2") {
            ClientInboundEvent::SessionEvent(WireSessionEventNotification::Known(inner)) => {
                match *inner {
                    hameo_protocol::wire::v1::KnownSessionEventNotification::StreamDelta {
                        delta,
                        ..
                    } => {
                        assert!(matches!(
                            delta,
                            WireStreamDelta::Unknown { ref delta_kind, .. }
                            if delta_kind == "future_audio_chunk"
                        ));
                    }
                    other => panic!("unexpected notification {other:?}"),
                }
            }
            other => panic!("unexpected event {other:?}"),
        }

        match channels.events.recv().await.expect("ev 3") {
            ClientInboundEvent::SessionEvent(WireSessionEventNotification::Unknown {
                kind,
                ..
            }) => {
                assert_eq!(kind, "future_notice");
            }
            other => panic!("unexpected event {other:?}"),
        }

        match channels.events.recv().await.expect("ev 4") {
            ClientInboundEvent::UnknownNotification { method, .. } => {
                assert_eq!(method, "future/telemetry");
            }
            other => panic!("unexpected event {other:?}"),
        }

        assert_eq!(
            channels.events.recv().await,
            Some(ClientInboundEvent::Disconnected)
        );
    }

    #[tokio::test]
    async fn reports_p8_stdout_pollution_disconnect_and_rpc_error_exit_codes() {
        let (client_read, mut server_write) = tokio::io::duplex(4096);
        let (server_read, client_write) = tokio::io::duplex(4096);
        let (client, mut channels) = RpcClient::from_streams(client_read, client_write);

        tokio::spawn(async move {
            let mut lines = BufReader::new(server_read).lines();
            if lines.next_line().await.unwrap().is_some() {
                // Simulate P8 violation: non-JSON diagnostic written to server stdout.
                server_write
                    .write_all(b"INFO leaked log line on stdout\n")
                    .await
                    .unwrap();
            }
        });

        let err = client
            .ping()
            .await
            .expect_err("stdout pollution must fail call");
        assert!(matches!(err, CliError::ProtocolViolation { .. }));
        assert_eq!(err.exit_code(), CliExitCode::ServerConnection);
        assert!(matches!(
            channels.events.recv().await,
            Some(ClientInboundEvent::ProtocolViolation { .. })
        ));

        // Verify RPC error codes map accurately (-32010 -> 4, -32011 -> 3, -32013 -> 130, -32015 -> 1).
        let (client_read2, mut server_write2) = tokio::io::duplex(4096);
        let (server_read2, client_write2) = tokio::io::duplex(4096);
        let (client2, mut channels2) = RpcClient::from_streams(client_read2, client_write2);

        tokio::spawn(async move {
            let mut lines = BufReader::new(server_read2).lines();
            let codes = [
                ErrorCode::UnknownEffectOutcome,
                ErrorCode::VerificationFailed,
                ErrorCode::Cancelled,
                ErrorCode::ProviderFailure,
            ];
            for code in codes {
                if let Some(line) = lines.next_line().await.unwrap() {
                    let RpcMessage::Request(req) = parse_ndjson_line(&line).unwrap() else {
                        panic!("expected request");
                    };
                    let resp = rpc_error_with_data(
                        Some(req.id),
                        code,
                        FailureKind::NonRetryable,
                        "err",
                        None,
                    );
                    server_write2
                        .write_all(
                            format!("{}\n", serde_json::to_string(&resp).unwrap()).as_bytes(),
                        )
                        .await
                        .unwrap();
                }
            }
            // Drop server_write2 on the 5th request to test EOF disconnect -> code 6.
            let _ = lines.next_line().await;
        });

        assert_eq!(
            client2.ping().await.expect_err("32010").exit_code(),
            CliExitCode::AwaitingReconcile
        );
        assert_eq!(
            client2.ping().await.expect_err("32011").exit_code(),
            CliExitCode::VerificationFailed
        );
        assert_eq!(
            client2.ping().await.expect_err("32013").exit_code(),
            CliExitCode::Interrupted
        );
        assert_eq!(
            client2.ping().await.expect_err("32015").exit_code(),
            CliExitCode::Failed
        );
        let eof_err = client2.ping().await.expect_err("eof disconnect");
        assert_eq!(eof_err.exit_code(), CliExitCode::ServerConnection);
        assert_eq!(
            channels2.events.recv().await,
            Some(ClientInboundEvent::Disconnected)
        );
    }

    #[test]
    fn json_rpc_code_helpers_match_expected_numeric_values() {
        assert_eq!(json_rpc_code(ErrorCode::UnknownEffectOutcome), -32010);
        assert_eq!(json_rpc_code(ErrorCode::VerificationFailed), -32011);
        assert_eq!(json_rpc_code(ErrorCode::Cancelled), -32013);
    }
}
