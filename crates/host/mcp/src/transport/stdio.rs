use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use hameo_host_local::OsSandboxSpec;
use hameo_host_local::RedactedSecrets;
use hameo_host_local::scrub_process_env;
use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::process::Child;
use tokio::process::ChildStdin;
use tokio::process::Command;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::error::McpError;
use crate::protocol::McpJsonRpcError;
use crate::protocol::McpJsonRpcNotification;
use crate::protocol::McpJsonRpcRequest;
use crate::transport::McpTransport;

const MAX_STDERR_BYTES: usize = 16 * 1024;

type PendingMap = Arc<StdMutex<HashMap<u64, oneshot::Sender<Result<Value, McpError>>>>>;
type StderrRing = Arc<StdMutex<VecDeque<u8>>>;

/// Stdio newline-delimited JSON-RPC 2.0 transport spawning and supervising a child MCP server.
pub struct StdioMcpTransport {
    stdin: AsyncMutex<Option<ChildStdin>>,
    child: AsyncMutex<Option<Child>>,
    pending: PendingMap,
    stderr_ring: StderrRing,
    next_id: AtomicU64,
    max_response_bytes: usize,
    reader_task: StdMutex<Option<JoinHandle<()>>>,
    stderr_task: StdMutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for StdioMcpTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StdioMcpTransport")
            .field("max_response_bytes", &self.max_response_bytes)
            .finish_non_exhaustive()
    }
}

impl StdioMcpTransport {
    /// Spawns a child MCP server speaking newline-delimited JSON-RPC over stdin/stdout.
    ///
    /// # Errors
    /// Returns [`McpError`] when OS sandbox wrapping or spawning fails.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        command: &str,
        args: &[String],
        cwd: Option<&PathBuf>,
        env: &BTreeMap<String, String>,
        inherit_scrubbed_env: bool,
        scrubbed_secrets: &RedactedSecrets,
        os_sandbox: Option<&OsSandboxSpec>,
        max_response_bytes: usize,
    ) -> Result<Self, McpError> {
        let mut final_env: BTreeMap<OsString, OsString> = if inherit_scrubbed_env {
            scrub_process_env(scrubbed_secrets).into_iter().collect()
        } else {
            BTreeMap::new()
        };
        for (k, v) in env {
            final_env.insert(OsString::from(k), OsString::from(v));
        }

        let (program, cmd_args, effective_cwd): (OsString, Vec<OsString>, Option<PathBuf>) =
            if let Some(sb) = os_sandbox {
                let effective_dir = cwd.unwrap_or(&sb.workspace_root);
                let wrapped = sb.wrap_command(command, args, effective_dir)?;
                (wrapped.program, wrapped.args, wrapped.cwd)
            } else {
                (
                    OsString::from(command),
                    args.iter().map(OsString::from).collect(),
                    cwd.cloned(),
                )
            };

        let mut cmd = Command::new(&program);
        cmd.args(&cmd_args)
            .env_clear()
            .envs(final_env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(dir) = effective_cwd {
            cmd.current_dir(dir);
        }

        let mut child = cmd.spawn().map_err(|err| {
            McpError::Transport(format!(
                "failed to spawn MCP stdio server `{}`: {err}",
                program.to_string_lossy()
            ))
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| McpError::Transport("failed to capture MCP child stdin".to_owned()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| McpError::Transport("failed to capture MCP child stdout".to_owned()))?;
        let stderr = child.stderr.take();

        let pending: PendingMap = Arc::new(StdMutex::new(HashMap::new()));
        let stderr_ring: StderrRing = Arc::new(StdMutex::new(VecDeque::new()));

        let stderr_task = stderr.map(|mut pipe| {
            let ring = Arc::clone(&stderr_ring);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                loop {
                    match pipe.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if let Ok(mut guard) = ring.lock() {
                                for &b in &buf[..n] {
                                    if guard.len() >= MAX_STDERR_BYTES {
                                        let _ = guard.pop_front();
                                    }
                                    guard.push_back(b);
                                }
                            }
                        }
                    }
                }
            })
        });

        let reader_pending = Arc::clone(&pending);
        let reader_stderr = Arc::clone(&stderr_ring);
        let reader_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut line_buf = Vec::new();
            let termination_reason = loop {
                line_buf.clear();
                match read_line_bounded(&mut reader, max_response_bytes, &mut line_buf).await {
                    Ok(true) => {
                        let line_str = String::from_utf8_lossy(&line_buf);
                        let trimmed = line_str.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        handle_stdout_frame(trimmed, &reader_pending);
                    }
                    Ok(false) => {
                        break "MCP stdio server closed stdout".to_owned();
                    }
                    Err(err) => {
                        break format!("MCP stdio reader failed: {err}");
                    }
                }
            };

            let stderr_excerpt = snapshot_stderr(&reader_stderr);
            let detail = if stderr_excerpt.is_empty() {
                termination_reason
            } else {
                format!("{termination_reason}; stderr: {stderr_excerpt}")
            };

            let drained = if let Ok(mut guard) = reader_pending.lock() {
                std::mem::take(&mut *guard)
            } else {
                HashMap::new()
            };
            for (_, tx) in drained {
                let _ = tx.send(Err(McpError::TransportClosedAfterSend(detail.clone())));
            }
        });

        Ok(Self {
            stdin: AsyncMutex::new(Some(stdin)),
            child: AsyncMutex::new(Some(child)),
            pending,
            stderr_ring,
            next_id: AtomicU64::new(1),
            max_response_bytes,
            reader_task: StdMutex::new(Some(reader_task)),
            stderr_task: StdMutex::new(stderr_task),
        })
    }

    async fn write_frame(&self, bytes: &[u8]) -> Result<(), McpError> {
        let mut guard = self.stdin.lock().await;
        let Some(stdin) = guard.as_mut() else {
            return Err(McpError::Transport(
                "MCP stdio transport is closed".to_owned(),
            ));
        };
        stdin
            .write_all(bytes)
            .await
            .map_err(|err| McpError::Transport(format!("failed writing MCP stdin: {err}")))?;
        stdin
            .flush()
            .await
            .map_err(|err| McpError::Transport(format!("failed flushing MCP stdin: {err}")))?;
        Ok(())
    }

    fn remove_pending(&self, id: u64) {
        if let Ok(mut guard) = self.pending.lock() {
            let _ = guard.remove(&id);
        }
    }
}

impl Drop for StdioMcpTransport {
    fn drop(&mut self) {
        if let Ok(mut task) = self.reader_task.lock()
            && let Some(handle) = task.take()
        {
            handle.abort();
        }
        if let Ok(mut task) = self.stderr_task.lock()
            && let Some(handle) = task.take()
        {
            handle.abort();
        }
        if let Ok(mut guard) = self.child.try_lock()
            && let Some(mut child) = guard.take()
        {
            let _ = child.start_kill();
        }
    }
}

impl McpTransport for StdioMcpTransport {
    fn send_request<'a>(
        &'a self,
        method: &'a str,
        params: Option<Value>,
        timeout: Duration,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Value, McpError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(McpError::Cancelled);
            }
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let req = McpJsonRpcRequest {
                jsonrpc: "2.0",
                id,
                method: method.to_owned(),
                params,
            };
            let mut frame = serde_json::to_vec(&req).map_err(|err| {
                McpError::Protocol(format!("failed serializing MCP request: {err}"))
            })?;
            frame.push(b'\n');

            let (tx, rx) = oneshot::channel();
            {
                let mut guard = self
                    .pending
                    .lock()
                    .map_err(|_| McpError::Transport("pending request lock poisoned".to_owned()))?;
                guard.insert(id, tx);
            }

            if let Err(err) = self.write_frame(&frame).await {
                self.remove_pending(id);
                return Err(err);
            }

            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    self.remove_pending(id);
                    let _ = self
                        .send_notification(
                            "notifications/cancelled",
                            Some(json!({ "requestId": id, "reason": "cancelled" })),
                        )
                        .await;
                    Err(McpError::Cancelled)
                }
                () = tokio::time::sleep(timeout) => {
                    self.remove_pending(id);
                    let _ = self
                        .send_notification(
                            "notifications/cancelled",
                            Some(json!({ "requestId": id, "reason": "timeout" })),
                        )
                        .await;
                    Err(McpError::Timeout)
                }
                res = rx => match res {
                    Ok(inner) => inner,
                    Err(_) => {
                        let excerpt = snapshot_stderr(&self.stderr_ring);
                        let msg = if excerpt.is_empty() {
                            "MCP stdio transport terminated while awaiting response".to_owned()
                        } else {
                            format!("MCP stdio transport terminated while awaiting response; stderr: {excerpt}")
                        };
                        Err(McpError::TransportClosedAfterSend(msg))
                    }
                }
            }
        })
    }

    fn send_notification<'a>(
        &'a self,
        method: &'a str,
        params: Option<Value>,
    ) -> BoxFuture<'a, Result<(), McpError>> {
        Box::pin(async move {
            let notif = McpJsonRpcNotification {
                jsonrpc: "2.0",
                method: method.to_owned(),
                params,
            };
            let mut frame = serde_json::to_vec(&notif).map_err(|err| {
                McpError::Protocol(format!("failed serializing MCP notification: {err}"))
            })?;
            frame.push(b'\n');
            self.write_frame(&frame).await
        })
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, Result<(), McpError>> {
        Box::pin(async move {
            {
                let mut stdin_guard = self.stdin.lock().await;
                *stdin_guard = None;
            }
            {
                let mut child_guard = self.child.lock().await;
                if let Some(mut child) = child_guard.take() {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                }
            }
            if let Ok(mut task) = self.reader_task.lock()
                && let Some(handle) = task.take()
            {
                handle.abort();
            }
            if let Ok(mut task) = self.stderr_task.lock()
                && let Some(handle) = task.take()
            {
                handle.abort();
            }
            Ok(())
        })
    }
}

async fn read_line_bounded<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    max_bytes: usize,
    out: &mut Vec<u8>,
) -> Result<bool, McpError> {
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|err| McpError::Transport(format!("stdio read error: {err}")))?;
        if available.is_empty() {
            return Ok(!out.is_empty());
        }
        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            let take = nl_pos + 1;
            if out.len() + take > max_bytes {
                return Err(McpError::ResponseTooLarge { max_bytes });
            }
            out.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(true);
        }
        let len = available.len();
        if out.len() + len > max_bytes {
            return Err(McpError::ResponseTooLarge { max_bytes });
        }
        out.extend_from_slice(available);
        reader.consume(len);
    }
}

fn handle_stdout_frame(raw: &str, pending: &PendingMap) {
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        tracing::debug!("ignoring non-JSON line from MCP stdio server");
        return;
    };
    let Some(id) = value.get("id").and_then(Value::as_u64) else {
        tracing::debug!("ignoring MCP server notification without numeric id");
        return;
    };
    if value.get("method").is_some()
        && value.get("result").is_none()
        && value.get("error").is_none()
    {
        tracing::debug!(id, "ignoring unexpected server-to-client MCP request");
        return;
    }

    let sender = if let Ok(mut guard) = pending.lock() {
        guard.remove(&id)
    } else {
        None
    };
    let Some(tx) = sender else {
        return;
    };

    let outcome = if let Some(err_val) = value.get("error") {
        match serde_json::from_value::<McpJsonRpcError>(err_val.clone()) {
            Ok(rpc_err) => Err(McpError::Rpc {
                code: rpc_err.code,
                message: rpc_err.message,
                data: rpc_err.data,
            }),
            Err(err) => Err(McpError::Protocol(format!(
                "malformed MCP JSON-RPC error object: {err}"
            ))),
        }
    } else if let Some(result) = value.get("result") {
        Ok(result.clone())
    } else {
        Err(McpError::Protocol(
            "MCP JSON-RPC response contained neither `result` nor `error`".to_owned(),
        ))
    };

    let _ = tx.send(outcome);
}

fn snapshot_stderr(ring: &StderrRing) -> String {
    let Ok(guard) = ring.lock() else {
        return String::new();
    };
    if guard.is_empty() {
        return String::new();
    }
    let bytes: Vec<u8> = guard.iter().copied().collect();
    String::from_utf8_lossy(&bytes).trim().to_owned()
}
