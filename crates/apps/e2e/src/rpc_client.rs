use std::collections::HashMap;
use std::path::Path;
use std::process::ExitStatus;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use hameo_protocol::JsonRpcVersion;
use hameo_protocol::RpcErrorObject;
use hameo_protocol::RpcId;
use hameo_protocol::RpcMessage;
use hameo_protocol::RpcNotification;
use hameo_protocol::RpcRequest;
use hameo_protocol::RpcResponse;
use hameo_protocol::parse_ndjson_line;
use hameo_protocol::wire::v1::WireSessionEventNotification;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use thiserror::Error;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::process::Child;
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// Errors surfaced by [`JsonRpcTestClient`] or [`SpawnedServerClient`].
#[derive(Clone, Debug, Error)]
pub enum RpcClientError {
    #[error("transport IO error: {0}")]
    Io(String),

    #[error("JSON serialization error: {0}")]
    Json(String),

    #[error("server stdout protocol violation ({detail}) on line: {line}")]
    StdoutProtocolViolation { line: String, detail: String },

    #[error("JSON-RPC error {}: {} (id={:?})", error.code, error.message, id)]
    RpcError {
        id: Option<RpcId>,
        error: RpcErrorObject,
    },

    #[error("timed out waiting for {0}")]
    Timeout(String),

    #[error("JSON-RPC peer disconnected")]
    Disconnected,

    #[error("invalid response payload: {0}")]
    InvalidResponse(String),
}

impl From<std::io::Error> for RpcClientError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

impl From<serde_json::Error> for RpcClientError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err.to_string())
    }
}

/// Server-to-client request received over the bidirectional NDJSON channel.
#[derive(Clone, Debug, PartialEq)]
pub struct IncomingServerRequest {
    pub id: RpcId,
    pub method: String,
    pub params: Option<Value>,
}

enum WriteCommand {
    Line(String),
    Close,
}

type PendingMap = HashMap<RpcId, oneshot::Sender<RpcResponse>>;

/// Asynchronous bidirectional NDJSON client for conformance and harness tests.
///
/// Every non-empty line arriving on the inbound stream is strictly validated with
/// [`parse_ndjson_line`]; any non-JSON or malformed JSON-RPC 2.0 frame triggers
/// a [`RpcClientError::StdoutProtocolViolation`] (enforcing Gate P8).
pub struct JsonRpcTestClient {
    next_id: AtomicI64,
    writer_tx: Mutex<Option<mpsc::UnboundedSender<WriteCommand>>>,
    pending: Arc<Mutex<PendingMap>>,
    null_id_rx: mpsc::UnboundedReceiver<RpcResponse>,
    notifications_rx: mpsc::UnboundedReceiver<RpcNotification>,
    server_requests_rx: mpsc::UnboundedReceiver<IncomingServerRequest>,
    violations: Arc<Mutex<Vec<RpcClientError>>>,
    reader_task: JoinHandle<()>,
    writer_task: JoinHandle<()>,
}

impl JsonRpcTestClient {
    /// Attaches a test client to arbitrary async byte streams (e.g., `tokio::io::duplex`
    /// or child stdio pipes).
    pub fn from_streams<R, W>(reader: R, mut writer: W) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(HashMap::new()));
        let violations: Arc<Mutex<Vec<RpcClientError>>> = Arc::new(Mutex::new(Vec::new()));
        let (write_tx, mut write_rx) = mpsc::unbounded_channel::<WriteCommand>();
        let (null_id_tx, null_id_rx) = mpsc::unbounded_channel::<RpcResponse>();
        let (notifications_tx, notifications_rx) = mpsc::unbounded_channel::<RpcNotification>();
        let (server_requests_tx, server_requests_rx) =
            mpsc::unbounded_channel::<IncomingServerRequest>();

        let writer_violations = Arc::clone(&violations);
        let writer_task = tokio::spawn(async move {
            while let Some(cmd) = write_rx.recv().await {
                match cmd {
                    WriteCommand::Line(line) => {
                        if let Err(err) = writer.write_all(line.as_bytes()).await {
                            record_violation(&writer_violations, RpcClientError::from(err));
                            break;
                        }
                        if let Err(err) = writer.write_all(b"\n").await {
                            record_violation(&writer_violations, RpcClientError::from(err));
                            break;
                        }
                        if let Err(err) = writer.flush().await {
                            record_violation(&writer_violations, RpcClientError::from(err));
                            break;
                        }
                    }
                    WriteCommand::Close => {
                        let _ = writer.shutdown().await;
                        break;
                    }
                }
            }
            drop(writer);
        });

        let reader_pending = Arc::clone(&pending);
        let reader_violations = Arc::clone(&violations);
        let reader_task = tokio::spawn(async move {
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
                                    let tx = {
                                        let mut guard = match reader_pending.lock() {
                                            Ok(g) => g,
                                            Err(poisoned) => poisoned.into_inner(),
                                        };
                                        guard.remove(id)
                                    };
                                    if let Some(waiter) = tx {
                                        let _ = waiter.send(resp);
                                    }
                                } else {
                                    let _ = null_id_tx.send(resp);
                                }
                            }
                            Ok(RpcMessage::Notification(notif)) => {
                                let _ = notifications_tx.send(notif);
                            }
                            Ok(RpcMessage::Request(req)) => {
                                let _ = server_requests_tx.send(IncomingServerRequest {
                                    id: req.id,
                                    method: req.method,
                                    params: req.params,
                                });
                            }
                            Err(err) => {
                                record_violation(
                                    &reader_violations,
                                    RpcClientError::StdoutProtocolViolation {
                                        line,
                                        detail: err.to_string(),
                                    },
                                );
                                break;
                            }
                        }
                    }
                    Ok(None) => break,
                    Err(err) => {
                        record_violation(&reader_violations, RpcClientError::from(err));
                        break;
                    }
                }
            }
            // Drop any unresolved response waiters so callers see Disconnected promptly.
            let mut guard = match reader_pending.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.clear();
        });

        Self {
            next_id: AtomicI64::new(1),
            writer_tx: Mutex::new(Some(write_tx)),
            pending,
            null_id_rx,
            notifications_rx,
            server_requests_rx,
            violations,
            reader_task,
            writer_task,
        }
    }

    /// Sends a raw NDJSON line without modification (useful for malformed frame / batch tests).
    ///
    /// # Errors
    /// Returns [`RpcClientError::Disconnected`] if the writer channel has closed.
    pub fn send_raw_line(&self, raw_line: impl Into<String>) -> Result<(), RpcClientError> {
        let guard = match self.writer_tx.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let Some(tx) = guard.as_ref() else {
            return Err(RpcClientError::Disconnected);
        };
        tx.send(WriteCommand::Line(raw_line.into()))
            .map_err(|_| RpcClientError::Disconnected)
    }

    /// Sends an outbound JSON-RPC request and returns a non-borrowing [`PendingRpcCall`]
    /// handle so the caller can interleave `session/event` and server-request processing.
    ///
    /// # Errors
    /// Returns [`RpcClientError`] on serialization or write-channel failure.
    pub fn send_request(
        &self,
        method: impl Into<String>,
        params: Option<Value>,
    ) -> Result<PendingRpcCall, RpcClientError> {
        let id = RpcId::Number(self.next_id.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = match self.pending.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.insert(id.clone(), tx);
        }

        let req = RpcRequest {
            jsonrpc: JsonRpcVersion::V2_0,
            id: id.clone(),
            method: method.into(),
            params,
        };
        let encoded = match serde_json::to_string(&req) {
            Ok(s) => s,
            Err(err) => {
                let mut guard = match self.pending.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                guard.remove(&id);
                return Err(RpcClientError::from(err));
            }
        };

        if let Err(err) = self.send_raw_line(encoded) {
            let mut guard = match self.pending.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.remove(&id);
            return Err(err);
        }

        Ok(PendingRpcCall {
            id,
            rx,
            pending: Arc::clone(&self.pending),
            violations: Arc::clone(&self.violations),
        })
    }

    /// Sends an outbound JSON-RPC request and waits up to `timeout` for its raw [`RpcResponse`].
    ///
    /// # Errors
    /// Returns [`RpcClientError`] on serialization failure, disconnect, protocol violation, or timeout.
    pub async fn call_raw(
        &self,
        method: impl Into<String>,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<RpcResponse, RpcClientError> {
        self.send_request(method, params)?.wait_raw(timeout).await
    }

    /// Sends a JSON-RPC request and extracts its `result` object, failing on JSON-RPC `error`.
    ///
    /// # Errors
    /// Returns [`RpcClientError::RpcError`] when the server returns an error payload,
    /// or other [`RpcClientError`] variants on transport/timeout failures.
    pub async fn call(
        &self,
        method: impl Into<String>,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, RpcClientError> {
        let resp = self.call_raw(method, params, timeout).await?;
        if let Some(error) = resp.error {
            return Err(RpcClientError::RpcError { id: resp.id, error });
        }
        resp.result.ok_or_else(|| {
            RpcClientError::InvalidResponse("response missing both `result` and `error`".to_owned())
        })
    }

    /// Sends a strongly typed request and deserializes its response payload.
    ///
    /// # Errors
    /// Returns [`RpcClientError`] on serialization, RPC error, deserialization, or timeout.
    pub async fn call_typed<P: Serialize, R: DeserializeOwned>(
        &self,
        method: impl Into<String>,
        params: &P,
        timeout: Duration,
    ) -> Result<R, RpcClientError> {
        let value = serde_json::to_value(params)?;
        let result = self.call(method, Some(value), timeout).await?;
        Ok(serde_json::from_value(result)?)
    }

    /// Sends a JSON-RPC response to an inbound server-initiated request.
    ///
    /// # Errors
    /// Returns [`RpcClientError`] if encoding or writing fails.
    pub fn respond(&self, response: RpcResponse) -> Result<(), RpcClientError> {
        let encoded = serde_json::to_string(&response)?;
        self.send_raw_line(encoded)
    }

    /// Receives the next response carrying `"id": null`.
    ///
    /// # Errors
    /// Returns [`RpcClientError::Timeout`] or [`RpcClientError::Disconnected`].
    pub async fn next_null_id_response(
        &mut self,
        timeout: Duration,
    ) -> Result<RpcResponse, RpcClientError> {
        match tokio::time::timeout(timeout, self.null_id_rx.recv()).await {
            Ok(Some(resp)) => Ok(resp),
            Ok(None) => Err(RpcClientError::Disconnected),
            Err(_) => Err(RpcClientError::Timeout("null-id response".to_owned())),
        }
    }

    /// Receives the next server-to-client JSON-RPC notification.
    ///
    /// # Errors
    /// Returns [`RpcClientError::Timeout`] or [`RpcClientError::Disconnected`].
    pub async fn next_notification(
        &mut self,
        timeout: Duration,
    ) -> Result<RpcNotification, RpcClientError> {
        match tokio::time::timeout(timeout, self.notifications_rx.recv()).await {
            Ok(Some(notif)) => Ok(notif),
            Ok(None) => Err(RpcClientError::Disconnected),
            Err(_) => Err(RpcClientError::Timeout("notification".to_owned())),
        }
    }

    /// Receives and parses the next `session/event` notification.
    ///
    /// # Errors
    /// Returns [`RpcClientError`] if another notification method arrives, decoding fails,
    /// or the timeout expires.
    pub async fn next_session_event(
        &mut self,
        timeout: Duration,
    ) -> Result<WireSessionEventNotification, RpcClientError> {
        let notif = self.next_notification(timeout).await?;
        if notif.method != "session/event" {
            return Err(RpcClientError::InvalidResponse(format!(
                "expected `session/event` notification, got `{}`",
                notif.method
            )));
        }
        let params = notif.params.ok_or_else(|| {
            RpcClientError::InvalidResponse(
                "`session/event` notification missing `params`".to_owned(),
            )
        })?;
        Ok(serde_json::from_value(params)?)
    }

    /// Receives the next server-initiated request (`approval/request` or `input/request`).
    ///
    /// # Errors
    /// Returns [`RpcClientError::Timeout`] or [`RpcClientError::Disconnected`].
    pub async fn next_server_request(
        &mut self,
        timeout: Duration,
    ) -> Result<IncomingServerRequest, RpcClientError> {
        match tokio::time::timeout(timeout, self.server_requests_rx.recv()).await {
            Ok(Some(req)) => Ok(req),
            Ok(None) => Err(RpcClientError::Disconnected),
            Err(_) => Err(RpcClientError::Timeout("server request".to_owned())),
        }
    }

    /// Closes the outbound write stream, delivering EOF to the server's stdin.
    pub fn close_stdin(&self) {
        let tx = {
            let mut guard = match self.writer_tx.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.take()
        };
        if let Some(sender) = tx {
            let _ = sender.send(WriteCommand::Close);
        }
    }

    /// Returns any stdout protocol violations or transport errors observed by background tasks.
    #[must_use]
    pub fn stdout_violations(&self) -> Vec<RpcClientError> {
        let guard = match self.violations.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.clone()
    }
}

impl Drop for JsonRpcTestClient {
    fn drop(&mut self) {
        self.close_stdin();
        self.reader_task.abort();
        self.writer_task.abort();
    }
}

/// Child process wrapper pairing a real spawned `hameo-server` process with a
/// [`JsonRpcTestClient`] and captured stderr diagnostics.
pub struct SpawnedServerClient {
    pub client: JsonRpcTestClient,
    child: Child,
    stderr_lines: Arc<Mutex<Vec<String>>>,
    stderr_task: JoinHandle<()>,
}

impl SpawnedServerClient {
    /// Spawns `program` with piped stdin/stdout/stderr and attaches [`JsonRpcTestClient`].
    ///
    /// # Errors
    /// Returns [`RpcClientError`] if spawning fails or stdio pipes are unavailable.
    pub fn spawn(
        program: &Path,
        args: &[&str],
        env_vars: &[(&str, &str)],
    ) -> Result<Self, RpcClientError> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in env_vars {
            cmd.env(k, v);
        }

        let mut child = cmd.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| RpcClientError::Io("spawned child missing piped stdin".to_owned()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| RpcClientError::Io("spawned child missing piped stdout".to_owned()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| RpcClientError::Io("spawned child missing piped stderr".to_owned()))?;

        let stderr_lines = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&stderr_lines);
        let stderr_task = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut guard = match captured.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                guard.push(line);
            }
        });

        let client = JsonRpcTestClient::from_streams(stdout, stdin);
        Ok(Self {
            client,
            child,
            stderr_lines,
            stderr_task,
        })
    }

    /// Waits up to `timeout` for the server process to exit after disconnect/EOF.
    ///
    /// # Errors
    /// Returns [`RpcClientError::Timeout`] if the server fails to exit in time.
    pub async fn wait_for_exit(&mut self, timeout: Duration) -> Result<ExitStatus, RpcClientError> {
        match tokio::time::timeout(timeout, self.child.wait()).await {
            Ok(Ok(status)) => Ok(status),
            Ok(Err(err)) => Err(RpcClientError::from(err)),
            Err(_) => Err(RpcClientError::Timeout("server process exit".to_owned())),
        }
    }

    /// Returns the OS process identifier if the child has not exited yet.
    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    /// Forcefully terminates the server process (for crash recovery / `kill -9` scenarios).
    ///
    /// # Errors
    /// Returns [`RpcClientError`] if killing or waiting fails.
    pub async fn kill(&mut self) -> Result<(), RpcClientError> {
        self.child.kill().await?;
        Ok(())
    }

    /// Returns all lines captured from the server's stderr stream.
    #[must_use]
    pub fn stderr_text(&self) -> String {
        let guard = match self.stderr_lines.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.join("\n")
    }
}

impl Drop for SpawnedServerClient {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        self.stderr_task.abort();
    }
}

/// Non-borrowing handle representing an in-flight JSON-RPC request created by
/// [`JsonRpcTestClient::send_request`].
pub struct PendingRpcCall {
    id: RpcId,
    rx: oneshot::Receiver<RpcResponse>,
    pending: Arc<Mutex<PendingMap>>,
    violations: Arc<Mutex<Vec<RpcClientError>>>,
}

impl PendingRpcCall {
    /// Returns the correlation ID assigned to this request.
    #[must_use]
    pub const fn id(&self) -> &RpcId {
        &self.id
    }

    /// Waits up to `timeout` for the raw [`RpcResponse`].
    ///
    /// # Errors
    /// Returns [`RpcClientError`] on disconnect, stdout protocol violation, or timeout.
    pub async fn wait_raw(self, timeout: Duration) -> Result<RpcResponse, RpcClientError> {
        let id = self.id;
        let pending = self.pending;
        let violations = self.violations;
        match tokio::time::timeout(timeout, self.rx).await {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(_)) => {
                let first_violation = {
                    let guard = match violations.lock() {
                        Ok(g) => g,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    guard.first().cloned()
                };
                if let Some(err) = first_violation {
                    return Err(err);
                }
                Err(RpcClientError::Disconnected)
            }
            Err(_) => {
                let mut guard = match pending.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                guard.remove(&id);
                Err(RpcClientError::Timeout(format!("response for id {id:?}")))
            }
        }
    }

    /// Waits up to `timeout` and extracts the JSON `result` object, failing on JSON-RPC `error`.
    ///
    /// # Errors
    /// Returns [`RpcClientError::RpcError`] when the response contains `error`, or other
    /// [`RpcClientError`] variants on transport/timeout failures.
    pub async fn wait(self, timeout: Duration) -> Result<Value, RpcClientError> {
        let resp = self.wait_raw(timeout).await?;
        if let Some(error) = resp.error {
            return Err(RpcClientError::RpcError { id: resp.id, error });
        }
        resp.result.ok_or_else(|| {
            RpcClientError::InvalidResponse("response missing both `result` and `error`".to_owned())
        })
    }
}

fn record_violation(target: &Mutex<Vec<RpcClientError>>, err: RpcClientError) {
    let mut guard = match target.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard.push(err);
}
