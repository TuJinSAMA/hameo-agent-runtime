use std::collections::BTreeMap;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use serde_json::Value;
use tokio::sync::RwLock;

use crate::error::McpError;
use crate::protocol::McpJsonRpcError;
use crate::protocol::McpJsonRpcNotification;
use crate::protocol::McpJsonRpcRequest;
use crate::transport::McpTransport;

const MCP_SESSION_ID_HEADER: &str = "mcp-session-id";
const MAX_HTTP_ERROR_BODY_BYTES: usize = 8192;

/// Streamable HTTP MCP transport supporting JSON and SSE (`text/event-stream`) responses
/// alongside `Mcp-Session-Id` header lifecycle management.
pub struct HttpMcpTransport {
    endpoint_url: String,
    headers: BTreeMap<String, String>,
    client: reqwest::Client,
    session_id: RwLock<Option<String>>,
    next_id: AtomicU64,
    max_response_bytes: usize,
}

impl std::fmt::Debug for HttpMcpTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redacted_headers: BTreeMap<&str, &str> = self
            .headers
            .keys()
            .map(|k| (k.as_str(), "[REDACTED]"))
            .collect();
        f.debug_struct("HttpMcpTransport")
            .field("endpoint_url", &self.endpoint_url)
            .field("headers", &redacted_headers)
            .field("max_response_bytes", &self.max_response_bytes)
            .finish_non_exhaustive()
    }
}

impl HttpMcpTransport {
    /// Initializes a Streamable HTTP MCP transport targeting `endpoint_url`.
    ///
    /// # Errors
    /// Returns [`McpError::Transport`] if the underlying `reqwest` client cannot be built.
    pub fn new(
        endpoint_url: impl Into<String>,
        headers: BTreeMap<String, String>,
        connect_timeout: Duration,
        max_response_bytes: usize,
    ) -> Result<Self, McpError> {
        let client = reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .build()
            .map_err(|err| {
                McpError::Transport(format!("failed initializing HTTP MCP client: {err}"))
            })?;
        Ok(Self {
            endpoint_url: endpoint_url.into(),
            headers,
            client,
            session_id: RwLock::new(None),
            next_id: AtomicU64::new(1),
            max_response_bytes,
        })
    }

    async fn read_bounded_bytes(
        mut response: reqwest::Response,
        max_bytes: usize,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>, McpError> {
        let mut buf = Vec::new();
        loop {
            let chunk_opt = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(McpError::Cancelled),
                res = response.chunk() => res.map_err(|err| {
                    McpError::TransportClosedAfterSend(format!(
                        "HTTP MCP response stream interrupted: {err}"
                    ))
                })?,
            };
            let Some(chunk) = chunk_opt else {
                break;
            };
            if buf.len() + chunk.len() > max_bytes {
                return Err(McpError::ResponseTooLarge { max_bytes });
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(buf)
    }

    async fn read_sse_matching_id(
        mut response: reqwest::Response,
        expected_id: u64,
        max_bytes: usize,
        cancel: &CancellationToken,
    ) -> Result<Value, McpError> {
        let mut total_bytes = 0usize;
        let mut line_buf = String::new();
        let mut event_data_lines: Vec<String> = Vec::new();

        loop {
            let chunk_opt = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(McpError::Cancelled),
                res = response.chunk() => res.map_err(|err| {
                    McpError::TransportClosedAfterSend(format!(
                        "MCP SSE stream interrupted: {err}"
                    ))
                })?,
            };
            let Some(chunk) = chunk_opt else {
                if !line_buf.is_empty() {
                    process_sse_line(&line_buf, &mut event_data_lines);
                }
                if let Some(res) = flush_sse_event(&mut event_data_lines, expected_id)? {
                    return Ok(res);
                }
                return Err(McpError::TransportClosedAfterSend(format!(
                    "MCP SSE stream ended before response for id={expected_id}"
                )));
            };

            total_bytes += chunk.len();
            if total_bytes > max_bytes {
                return Err(McpError::ResponseTooLarge { max_bytes });
            }
            let text = std::str::from_utf8(&chunk).map_err(|err| {
                McpError::Protocol(format!("MCP SSE stream was not valid UTF-8: {err}"))
            })?;
            line_buf.push_str(text);

            while let Some(nl_idx) = line_buf.find('\n') {
                let raw_line = line_buf[..nl_idx].trim_end_matches('\r').to_owned();
                line_buf.drain(..=nl_idx);
                if raw_line.is_empty() {
                    if let Some(res) = flush_sse_event(&mut event_data_lines, expected_id)? {
                        return Ok(res);
                    }
                } else {
                    process_sse_line(&raw_line, &mut event_data_lines);
                }
            }
        }
    }
}

impl McpTransport for HttpMcpTransport {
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
            let req_body = McpJsonRpcRequest {
                jsonrpc: "2.0",
                id,
                method: method.to_owned(),
                params,
            };

            let builder = apply_headers_with_sensitivity(
                self.client.post(&self.endpoint_url),
                &self.headers,
            )?;
            let mut builder = builder;
            if let Some(sid) = self.session_id.read().await.as_deref() {
                builder = builder.header(MCP_SESSION_ID_HEADER, sid);
            }
            builder = builder
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .json(&req_body);

            let deadline = tokio::time::sleep(timeout);
            tokio::pin!(deadline);

            let response = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(McpError::Cancelled),
                () = &mut deadline => return Err(McpError::Timeout),
                res = builder.send() => match res {
                    Ok(resp) => resp,
                    Err(err) => {
                        if err.is_connect() {
                            return Err(McpError::Transport(format!("HTTP MCP connect failed: {err}")));
                        }
                        if err.is_timeout() {
                            return Err(McpError::Timeout);
                        }
                        return Err(McpError::TransportClosedAfterSend(format!(
                            "HTTP MCP request failed: {err}"
                        )));
                    }
                }
            };

            if let Some(new_sid) = response
                .headers()
                .get(MCP_SESSION_ID_HEADER)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let mut guard = self.session_id.write().await;
                *guard = Some(new_sid.to_owned());
            }

            let status = response.status();
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();

            if !status.is_success() {
                let err_bytes =
                    Self::read_bounded_bytes(response, MAX_HTTP_ERROR_BODY_BYTES, cancel)
                        .await
                        .unwrap_or_default();
                let snippet = String::from_utf8_lossy(&err_bytes);
                let msg = format!("MCP HTTP status {}: {}", status.as_u16(), snippet.trim());
                if status.as_u16() == 502 || status.as_u16() == 503 || status.as_u16() == 504 {
                    return Err(McpError::TransportClosedAfterSend(msg));
                }
                return Err(McpError::Transport(msg));
            }

            if content_type.contains("text/event-stream") {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => Err(McpError::Cancelled),
                    () = &mut deadline => Err(McpError::Timeout),
                    res = Self::read_sse_matching_id(response, id, self.max_response_bytes, cancel) => res,
                }
            } else {
                let body = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Err(McpError::Cancelled),
                    () = &mut deadline => return Err(McpError::Timeout),
                    res = Self::read_bounded_bytes(response, self.max_response_bytes, cancel) => res?,
                };
                let parsed: Value = serde_json::from_slice(&body).map_err(|err| {
                    McpError::Protocol(format!("invalid MCP JSON response body: {err}"))
                })?;
                extract_json_rpc_result(&parsed, Some(id))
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
            let builder = apply_headers_with_sensitivity(
                self.client.post(&self.endpoint_url),
                &self.headers,
            )?;
            let mut builder = builder;
            if let Some(sid) = self.session_id.read().await.as_deref() {
                builder = builder.header(MCP_SESSION_ID_HEADER, sid);
            }
            builder = builder
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .json(&notif);

            let resp = builder.send().await.map_err(|err| {
                McpError::Transport(format!("failed sending MCP HTTP notification: {err}"))
            })?;
            if !resp.status().is_success() {
                return Err(McpError::Transport(format!(
                    "MCP HTTP notification rejected with status {}",
                    resp.status().as_u16()
                )));
            }
            Ok(())
        })
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, Result<(), McpError>> {
        Box::pin(async move {
            let sid = { self.session_id.write().await.take() };
            if let Some(session_id) = sid
                && let Ok(builder) = apply_headers_with_sensitivity(
                    self.client
                        .delete(&self.endpoint_url)
                        .header(MCP_SESSION_ID_HEADER, session_id),
                    &self.headers,
                )
            {
                let _ = builder.send().await;
            }
            Ok(())
        })
    }
}

fn is_sensitive_header(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower == "authorization"
        || lower == "proxy-authorization"
        || lower == "x-api-key"
        || lower == "cookie"
        || lower == "set-cookie"
        || lower.contains("key")
        || lower.contains("token")
        || lower.contains("secret")
        || lower.contains("password")
        || lower.contains("credential")
}

fn apply_headers_with_sensitivity(
    mut builder: reqwest::RequestBuilder,
    headers: &BTreeMap<String, String>,
) -> Result<reqwest::RequestBuilder, McpError> {
    for (k, v) in headers {
        if is_sensitive_header(k) {
            let mut val = reqwest::header::HeaderValue::from_str(v).map_err(|err| {
                McpError::InvalidConfig(format!("invalid sensitive MCP header `{k}`: {err}"))
            })?;
            val.set_sensitive(true);
            builder = builder.header(k, val);
        } else {
            builder = builder.header(k, v);
        }
    }
    Ok(builder)
}

fn process_sse_line(line: &str, event_data_lines: &mut Vec<String>) {
    if line.starts_with(':') {
        return;
    }
    if let Some(rest) = line.strip_prefix("data:") {
        let trimmed = rest.strip_prefix(' ').unwrap_or(rest);
        event_data_lines.push(trimmed.to_owned());
    }
}

fn flush_sse_event(
    event_data_lines: &mut Vec<String>,
    expected_id: u64,
) -> Result<Option<Value>, McpError> {
    if event_data_lines.is_empty() {
        return Ok(None);
    }
    let payload = std::mem::take(event_data_lines).join("\n");
    let trimmed = payload.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed: Value = serde_json::from_str(trimmed).map_err(|err| {
        McpError::Protocol(format!("invalid JSON inside MCP SSE `data:` frame: {err}"))
    })?;
    if parsed.get("id").and_then(Value::as_u64) != Some(expected_id) {
        return Ok(None);
    }
    extract_json_rpc_result(&parsed, Some(expected_id)).map(Some)
}

fn extract_json_rpc_result(value: &Value, expected_id: Option<u64>) -> Result<Value, McpError> {
    if let Some(expected) = expected_id
        && let Some(actual) = value.get("id").and_then(Value::as_u64)
        && actual != expected
    {
        return Err(McpError::Protocol(format!(
            "JSON-RPC response id mismatch: expected {expected}, got {actual}"
        )));
    }
    if let Some(err_val) = value.get("error") {
        let rpc_err: McpJsonRpcError = serde_json::from_value(err_val.clone()).map_err(|err| {
            McpError::Protocol(format!("malformed MCP JSON-RPC error object: {err}"))
        })?;
        return Err(McpError::Rpc {
            code: rpc_err.code,
            message: rpc_err.message,
            data: rpc_err.data,
        });
    }
    value
        .get("result")
        .cloned()
        .ok_or_else(|| McpError::Protocol("MCP response missing `result` and `error`".to_owned()))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::extract_json_rpc_result;
    use super::flush_sse_event;
    use super::process_sse_line;
    use crate::error::McpError;

    #[test]
    fn parses_multiline_sse_frames_and_json_rpc_errors_unconditionally() {
        let mut lines = Vec::new();
        process_sse_line(": keepalive", &mut lines);
        process_sse_line("event: message", &mut lines);
        process_sse_line("data: {\"jsonrpc\":\"2.0\",\"id\":7,", &mut lines);
        process_sse_line("data: \"result\":{\"ok\":true}}", &mut lines);

        // Wrong id is ignored safely.
        assert_eq!(
            flush_sse_event(&mut lines.clone(), 99).expect("other id"),
            None
        );

        let result = flush_sse_event(&mut lines, 7)
            .expect("valid sse")
            .expect("matching id");
        assert_eq!(result, json!({ "ok": true }));
        assert!(lines.is_empty());

        let err_payload = json!({
            "jsonrpc": "2.0",
            "id": 8,
            "error": { "code": -32602, "message": "bad params", "data": { "field": "x" } }
        });
        let err = extract_json_rpc_result(&err_payload, Some(8)).expect_err("rpc error");
        assert!(matches!(err, McpError::Rpc { code: -32602, .. }));
    }
}
