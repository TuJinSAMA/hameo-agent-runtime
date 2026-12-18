use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::task::JoinHandle;

/// HTTP request captured by [`MockSseServer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedHttpRequest {
    pub method: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl RecordedHttpRequest {
    /// Parses the captured request body as JSON.
    ///
    /// # Errors
    /// Returns [`serde_json::Error`] if the body is not valid JSON.
    pub fn body_json(&self) -> Result<Value, serde_json::Error> {
        serde_json::from_slice(&self.body)
    }
}

/// One delayed byte chunk written as part of a [`ScriptedHttpResponse`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptedChunk {
    pub delay: Duration,
    pub bytes: Vec<u8>,
}

impl ScriptedChunk {
    /// Creates an immediate chunk with zero delay.
    #[must_use]
    pub fn immediate(bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            delay: Duration::ZERO,
            bytes: bytes.into(),
        }
    }

    /// Creates a chunk delivered after `delay`.
    #[must_use]
    pub fn delayed(delay: Duration, bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            delay,
            bytes: bytes.into(),
        }
    }
}

/// Scripted HTTP/SSE response returned by [`MockSseServer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptedHttpResponse {
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub chunks: Vec<ScriptedChunk>,
}

impl ScriptedHttpResponse {
    /// Builds a `200 OK` `text/event-stream` response yielding `chunks`.
    #[must_use]
    pub fn sse(chunks: Vec<ScriptedChunk>) -> Self {
        Self {
            status: 200,
            reason: "OK".to_owned(),
            headers: vec![
                ("Content-Type".to_owned(), "text/event-stream".to_owned()),
                ("Cache-Control".to_owned(), "no-cache".to_owned()),
            ],
            chunks,
        }
    }

    /// Builds an HTTP error response (for example `429 Too Many Requests` with `Retry-After`).
    #[must_use]
    pub fn http_error(status: u16, body: impl Into<String>, retry_after_secs: Option<u64>) -> Self {
        let mut headers = vec![("Content-Type".to_owned(), "application/json".to_owned())];
        if let Some(secs) = retry_after_secs {
            headers.push(("Retry-After".to_owned(), secs.to_string()));
        }
        let reason = match status {
            429 => "Too Many Requests",
            500 => "Internal Server Error",
            503 => "Service Unavailable",
            401 => "Unauthorized",
            404 => "Not Found",
            _ => "Error",
        };
        Self {
            status,
            reason: reason.to_owned(),
            headers,
            chunks: vec![ScriptedChunk::immediate(body.into().into_bytes())],
        }
    }
}

/// Dynamic HTTP response handler invoked with the 0-based arrival index and captured request.
pub type DynamicHttpHandler =
    Arc<dyn Fn(usize, &RecordedHttpRequest) -> ScriptedHttpResponse + Send + Sync>;

/// Local loopback HTTP server (`127.0.0.1:0`) serving scripted SSE streams and HTTP errors.
pub struct MockSseServer {
    addr: SocketAddr,
    recorded: Arc<Mutex<Vec<RecordedHttpRequest>>>,
    task: JoinHandle<()>,
}

impl MockSseServer {
    /// Starts the loopback mock server with a FIFO queue of [`ScriptedHttpResponse`] entries.
    ///
    /// # Errors
    /// Returns [`std::io::Error`] if binding to `127.0.0.1:0` fails.
    pub async fn start(responses: Vec<ScriptedHttpResponse>) -> Result<Self, std::io::Error> {
        let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
        Self::start_with_handler(move |_req_index, _req| {
            let popped = {
                let mut guard = match queue.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                guard.pop_front()
            };
            popped.unwrap_or_else(|| {
                ScriptedHttpResponse::http_error(
                    500,
                    "{\"error\":\"no scripted response remaining\"}",
                    None,
                )
            })
        })
        .await
    }

    /// Starts the loopback mock server using a dynamic request-inspection closure.
    ///
    /// The handler receives the 0-based arrival index and the captured [`RecordedHttpRequest`],
    /// enabling tests to inspect tool outputs (such as runtime-generated process IDs) before
    /// synthesizing the next scripted SSE response.
    ///
    /// # Errors
    /// Returns [`std::io::Error`] if binding to `127.0.0.1:0` fails.
    pub async fn start_with_handler<F>(handler: F) -> Result<Self, std::io::Error>
    where
        F: Fn(usize, &RecordedHttpRequest) -> ScriptedHttpResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let handler: DynamicHttpHandler = Arc::new(handler);
        let recorded = Arc::new(Mutex::new(Vec::new()));

        let task_handler = Arc::clone(&handler);
        let task_recorded = Arc::clone(&recorded);
        let task = tokio::spawn(async move {
            while let Ok((stream, _peer)) = listener.accept().await {
                let h = Arc::clone(&task_handler);
                let rec = Arc::clone(&task_recorded);
                tokio::spawn(async move {
                    let _ = handle_connection(stream, h, rec).await;
                });
            }
        });

        Ok(Self {
            addr,
            recorded,
            task,
        })
    }

    /// Returns the loopback base URL (e.g. `http://127.0.0.1:54321`).
    #[must_use]
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Returns all requests received so far in arrival order.
    #[must_use]
    pub fn recorded_requests(&self) -> Vec<RecordedHttpRequest> {
        let guard = match self.recorded.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.clone()
    }

    /// Stops the mock server accept loop.
    pub fn shutdown(self) {
        self.task.abort();
    }
}

impl Drop for MockSseServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle_connection(
    stream: TcpStream,
    handler: DynamicHttpHandler,
    recorded: Arc<Mutex<Vec<RecordedHttpRequest>>>,
) -> Result<(), std::io::Error> {
    let (reader_half, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader_half);

    let mut request_line = String::new();
    let read_len = reader.read_line(&mut request_line).await?;
    if read_len == 0 {
        return Ok(());
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();

    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((name, val)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), val.trim().to_owned());
        }
    }

    let body = read_http_body(&mut reader, &headers).await?;
    let recorded_req = RecordedHttpRequest {
        method,
        path,
        headers,
        body,
    };
    let req_index = {
        let mut guard = match recorded.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let index = guard.len();
        guard.push(recorded_req.clone());
        index
    };

    let response = handler(req_index, &recorded_req);

    let mut head = format!("HTTP/1.1 {} {}\r\n", response.status, response.reason);
    let is_sse = response
        .headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("content-type") && v.contains("text/event-stream"));
    for (k, v) in &response.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if !is_sse {
        let content_len: usize = response.chunks.iter().map(|c| c.bytes.len()).sum();
        head.push_str(&format!("Content-Length: {content_len}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");

    writer.write_all(head.as_bytes()).await?;
    writer.flush().await?;

    for chunk in response.chunks {
        if !chunk.delay.is_zero() {
            tokio::time::sleep(chunk.delay).await;
        }
        writer.write_all(&chunk.bytes).await?;
        writer.flush().await?;
    }
    writer.shutdown().await?;
    Ok(())
}

async fn read_http_body<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    headers: &BTreeMap<String, String>,
) -> Result<Vec<u8>, std::io::Error> {
    if headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        let mut out = Vec::new();
        loop {
            let mut size_line = String::new();
            let n = reader.read_line(&mut size_line).await?;
            if n == 0 {
                break;
            }
            let hex = size_line
                .trim()
                .split(';')
                .next()
                .unwrap_or_default()
                .trim();
            let chunk_len = usize::from_str_radix(hex, 16)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
            if chunk_len == 0 {
                let mut trailer = String::new();
                let _ = reader.read_line(&mut trailer).await?;
                break;
            }
            let mut buf = vec![0u8; chunk_len];
            reader.read_exact(&mut buf).await?;
            out.extend_from_slice(&buf);
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf).await?;
        }
        return Ok(out);
    }

    if let Some(len_str) = headers.get("content-length") {
        let len = len_str
            .parse::<usize>()
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).await?;
        return Ok(buf);
    }

    Ok(Vec::new())
}

/// Builds scripted SSE chunks representing a plain-text OpenAI Responses completion.
#[must_use]
pub fn openai_responses_text_sse(response_id: &str, text: &str) -> Vec<ScriptedChunk> {
    let created = json!({
        "type": "response.created",
        "response": { "id": response_id }
    });
    let delta = json!({
        "type": "response.output_text.delta",
        "delta": text
    });
    let completed = json!({
        "type": "response.completed",
        "response": {
            "id": response_id,
            "usage": {
                "input_tokens": 12,
                "output_tokens": 6
            }
        }
    });
    let payload = format!(
        "event: response.created\ndata: {created}\n\n\
         event: response.output_text.delta\ndata: {delta}\n\n\
         event: response.completed\ndata: {completed}\n\n"
    );
    vec![ScriptedChunk::immediate(payload.into_bytes())]
}

/// Builds scripted SSE chunks representing an OpenAI Responses completion that calls one
/// function tool with the full argument payload inline.
#[must_use]
pub fn openai_responses_tool_call_sse(
    response_id: &str,
    call_id: &str,
    name: &str,
    arguments_json: &str,
) -> Vec<ScriptedChunk> {
    let created = json!({
        "type": "response.created",
        "response": { "id": response_id }
    });
    let item = json!({
        "id": format!("fc-{call_id}"),
        "type": "function_call",
        "call_id": call_id,
        "name": name,
        "arguments": arguments_json,
    });
    let added = json!({
        "type": "response.output_item.added",
        "item": item
    });
    let item_done = json!({
        "type": "response.output_item.done",
        "item": item
    });
    let completed = json!({
        "type": "response.completed",
        "response": {
            "id": response_id,
            "usage": {
                "input_tokens": 12,
                "output_tokens": 6
            }
        }
    });
    let payload = format!(
        "event: response.created\ndata: {created}\n\n\
         event: response.output_item.added\ndata: {added}\n\n\
         event: response.output_item.done\ndata: {item_done}\n\n\
         event: response.completed\ndata: {completed}\n\n"
    );
    vec![ScriptedChunk::immediate(payload.into_bytes())]
}

/// Builds scripted SSE chunks for an OpenAI Responses text completion whose terminal events
/// arrive after `delay`, keeping the model stream open for concurrency tests.
#[must_use]
pub fn openai_responses_slow_text_sse(
    response_id: &str,
    text: &str,
    delay: Duration,
) -> Vec<ScriptedChunk> {
    let created = json!({
        "type": "response.created",
        "response": { "id": response_id }
    });
    let delta = json!({
        "type": "response.output_text.delta",
        "delta": text
    });
    let completed = json!({
        "type": "response.completed",
        "response": {
            "id": response_id,
            "usage": {
                "input_tokens": 12,
                "output_tokens": 6
            }
        }
    });
    vec![
        ScriptedChunk::immediate(
            format!("event: response.created\ndata: {created}\n\n").into_bytes(),
        ),
        ScriptedChunk::delayed(
            delay,
            format!(
                "event: response.output_text.delta\ndata: {delta}\n\n\
                 event: response.completed\ndata: {completed}\n\n"
            )
            .into_bytes(),
        ),
    ]
}

/// Builds scripted SSE chunks representing an OpenAI Responses stream truncated by output
/// token limits (`response.incomplete` with `reason = "max_output_tokens"` and no
/// `response.completed`), triggering `ResponseNotTruncatedVerifier`.
#[must_use]
pub fn openai_responses_truncated_text_sse(response_id: &str, text: &str) -> Vec<ScriptedChunk> {
    let created = json!({
        "type": "response.created",
        "response": { "id": response_id }
    });
    let delta = json!({
        "type": "response.output_text.delta",
        "delta": text
    });
    let incomplete = json!({
        "type": "response.incomplete",
        "response": {
            "id": response_id,
            "incomplete_details": {
                "reason": "max_output_tokens"
            },
            "usage": {
                "input_tokens": 12,
                "output_tokens": 6
            }
        }
    });
    let payload = format!(
        "event: response.created\ndata: {created}\n\n\
         event: response.output_text.delta\ndata: {delta}\n\n\
         event: response.incomplete\ndata: {incomplete}\n\n"
    );
    vec![ScriptedChunk::immediate(payload.into_bytes())]
}

/// Builds scripted SSE chunks that emit `first_chunk` immediately and then hold the stream
/// open for `delay` before emitting `second_chunk` and `response.completed`.
#[must_use]
pub fn openai_responses_chunked_slow_text_sse(
    response_id: &str,
    first_chunk: &str,
    second_chunk: &str,
    delay: Duration,
) -> Vec<ScriptedChunk> {
    let created = json!({
        "type": "response.created",
        "response": { "id": response_id }
    });
    let first_delta = json!({
        "type": "response.output_text.delta",
        "delta": first_chunk
    });
    let second_delta = json!({
        "type": "response.output_text.delta",
        "delta": second_chunk
    });
    let completed = json!({
        "type": "response.completed",
        "response": {
            "id": response_id,
            "usage": {
                "input_tokens": 12,
                "output_tokens": 6
            }
        }
    });
    vec![
        ScriptedChunk::immediate(
            format!(
                "event: response.created\ndata: {created}\n\n\
                 event: response.output_text.delta\ndata: {first_delta}\n\n"
            )
            .into_bytes(),
        ),
        ScriptedChunk::delayed(
            delay,
            format!(
                "event: response.output_text.delta\ndata: {second_delta}\n\n\
                 event: response.completed\ndata: {completed}\n\n"
            )
            .into_bytes(),
        ),
    ]
}
/// Builds scripted SSE chunks representing a plain-text OpenAI Chat Completions stream.
#[must_use]
pub fn openai_chat_text_sse(completion_id: &str, text: &str) -> Vec<ScriptedChunk> {
    let chunk_delta = json!({
        "id": completion_id,
        "choices": [{ "delta": { "content": text }, "finish_reason": null }]
    });
    let chunk_done = json!({
        "id": completion_id,
        "choices": [{ "delta": {}, "finish_reason": "stop" }]
    });
    let chunk_usage = json!({
        "id": completion_id,
        "choices": [],
        "usage": { "prompt_tokens": 12, "completion_tokens": 6 }
    });
    let payload = format!(
        "data: {chunk_delta}\n\n\
         data: {chunk_done}\n\n\
         data: {chunk_usage}\n\n\
         data: [DONE]\n\n"
    );
    vec![ScriptedChunk::immediate(payload.into_bytes())]
}

/// Builds scripted SSE chunks representing a plain-text Anthropic Messages stream.
#[must_use]
pub fn anthropic_messages_text_sse(message_id: &str, text: &str) -> Vec<ScriptedChunk> {
    let msg_start = json!({
        "type": "message_start",
        "message": { "id": message_id, "usage": { "input_tokens": 12, "output_tokens": 0 } }
    });
    let block_start = json!({
        "type": "content_block_start",
        "index": 0,
        "content_block": { "type": "text", "text": "" }
    });
    let block_delta = json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": { "type": "text_delta", "text": text }
    });
    let block_stop = json!({
        "type": "content_block_stop",
        "index": 0
    });
    let msg_delta = json!({
        "type": "message_delta",
        "delta": { "stop_reason": "end_turn" },
        "usage": { "output_tokens": 6 }
    });
    let msg_stop = json!({ "type": "message_stop" });
    let payload = format!(
        "event: message_start\ndata: {msg_start}\n\n\
         event: content_block_start\ndata: {block_start}\n\n\
         event: content_block_delta\ndata: {block_delta}\n\n\
         event: content_block_stop\ndata: {block_stop}\n\n\
         event: message_delta\ndata: {msg_delta}\n\n\
         event: message_stop\ndata: {msg_stop}\n\n"
    );
    vec![ScriptedChunk::immediate(payload.into_bytes())]
}

/// Builds scripted SSE chunks representing an OpenAI Chat Completions stream that calls one
/// function tool with `arguments_json`.
#[must_use]
pub fn openai_chat_tool_call_sse(
    completion_id: &str,
    call_id: &str,
    name: &str,
    arguments_json: &str,
) -> Vec<ScriptedChunk> {
    let chunk_tool = json!({
        "id": completion_id,
        "choices": [{
            "delta": {
                "role": "assistant",
                "tool_calls": [{
                    "index": 0,
                    "id": call_id,
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": arguments_json
                    }
                }]
            },
            "finish_reason": null
        }]
    });
    let chunk_done = json!({
        "id": completion_id,
        "choices": [{ "delta": {}, "finish_reason": "tool_calls" }]
    });
    let chunk_usage = json!({
        "id": completion_id,
        "choices": [],
        "usage": { "prompt_tokens": 12, "completion_tokens": 6 }
    });
    let payload = format!(
        "data: {chunk_tool}\n\n\
         data: {chunk_done}\n\n\
         data: {chunk_usage}\n\n\
         data: [DONE]\n\n"
    );
    vec![ScriptedChunk::immediate(payload.into_bytes())]
}

/// Builds scripted SSE chunks representing an Anthropic Messages stream that emits one
/// `tool_use` content block with `input_json`.
#[must_use]
pub fn anthropic_messages_tool_call_sse(
    message_id: &str,
    call_id: &str,
    name: &str,
    input_json: &str,
) -> Vec<ScriptedChunk> {
    let msg_start = json!({
        "type": "message_start",
        "message": { "id": message_id, "usage": { "input_tokens": 12, "output_tokens": 0 } }
    });
    let block_start = json!({
        "type": "content_block_start",
        "index": 0,
        "content_block": {
            "type": "tool_use",
            "id": call_id,
            "name": name,
            "input": {}
        }
    });
    let block_delta = json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {
            "type": "input_json_delta",
            "partial_json": input_json
        }
    });
    let block_stop = json!({
        "type": "content_block_stop",
        "index": 0
    });
    let msg_delta = json!({
        "type": "message_delta",
        "delta": { "stop_reason": "tool_use" },
        "usage": { "output_tokens": 6 }
    });
    let msg_stop = json!({ "type": "message_stop" });
    let payload = format!(
        "event: message_start\ndata: {msg_start}\n\n\
         event: content_block_start\ndata: {block_start}\n\n\
         event: content_block_delta\ndata: {block_delta}\n\n\
         event: content_block_stop\ndata: {block_stop}\n\n\
         event: message_delta\ndata: {msg_delta}\n\n\
         event: message_stop\ndata: {msg_stop}\n\n"
    );
    vec![ScriptedChunk::immediate(payload.into_bytes())]
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use serde_json::json;
    use tokio::io::AsyncReadExt as _;
    use tokio::io::AsyncWriteExt as _;
    use tokio::net::TcpStream;

    use super::MockSseServer;
    use super::ScriptedHttpResponse;
    use super::anthropic_messages_tool_call_sse;
    use super::openai_chat_tool_call_sse;
    use super::openai_responses_text_sse;

    #[test]
    fn tool_call_sse_builders_emit_expected_frames() {
        let chat_bytes: Vec<u8> =
            openai_chat_tool_call_sse("cmpl_1", "call_1", "read_file", r#"{"path":"a.txt"}"#)
                .into_iter()
                .flat_map(|c| c.bytes)
                .collect();
        let chat = String::from_utf8(chat_bytes).expect("utf8 chat sse");
        assert!(chat.contains("\"tool_calls\""));
        assert!(chat.contains("\"finish_reason\":\"tool_calls\""));
        assert!(chat.contains("\"name\":\"read_file\""));
        assert!(chat.contains("data: [DONE]"));

        let anth_bytes: Vec<u8> = anthropic_messages_tool_call_sse(
            "msg_1",
            "toolu_1",
            "read_file",
            r#"{"path":"a.txt"}"#,
        )
        .into_iter()
        .flat_map(|c| c.bytes)
        .collect();
        let anth = String::from_utf8(anth_bytes).expect("utf8 anthropic sse");
        assert!(anth.contains("event: content_block_start"));
        assert!(anth.contains("\"type\":\"tool_use\""));
        assert!(anth.contains("\"type\":\"input_json_delta\""));
        assert!(anth.contains("\"stop_reason\":\"tool_use\""));
        assert!(anth.contains("event: message_stop"));
    }

    #[tokio::test]
    async fn dynamic_handler_receives_index_and_request_body() {
        let server = MockSseServer::start_with_handler(|idx, req| {
            let body = req.body_json().unwrap_or_else(|_| json!({}));
            let tag = body
                .get("tag")
                .and_then(|v| v.as_str())
                .unwrap_or("missing");
            ScriptedHttpResponse::sse(openai_responses_text_sse(
                "dyn_resp",
                &format!("idx={idx};tag={tag}"),
            ))
        })
        .await
        .expect("start dynamic mock");

        let addr = server.base_url().trim_start_matches("http://").to_owned();
        let mut stream = TcpStream::connect(&addr).await.expect("connect mock");
        let payload = br#"{"tag":"alpha"}"#;
        let req = format!(
            "POST /v1/responses HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        stream.write_all(req.as_bytes()).await.expect("write head");
        stream.write_all(payload).await.expect("write body");
        stream.flush().await.expect("flush");

        let mut resp = String::new();
        stream
            .read_to_string(&mut resp)
            .await
            .expect("read response");
        assert!(resp.contains("idx=0;tag=alpha"), "unexpected resp: {resp}");
        assert_eq!(server.recorded_requests().len(), 1);
    }
}
