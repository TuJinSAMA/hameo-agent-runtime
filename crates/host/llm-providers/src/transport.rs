use std::collections::VecDeque;
use std::fmt;
use std::sync::OnceLock;
use std::time::Duration;

use bytes::Bytes;
use hameo_llm::LlmError;
use hameo_llm::ModelStream;
use hameo_llm::StreamChunk;
use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use serde_json::Value;

use crate::sse::SseDecoder;
use crate::sse::SseEventParser;

const MAX_ERROR_BODY_BYTES: usize = 8192;

fn is_sensitive_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "authorization"
        || lower == "x-api-key"
        || lower.contains("key")
        || lower.contains("token")
}

/// Outbound HTTP POST request payload for opening a streaming model completion.
#[derive(Clone)]
pub struct HttpStreamRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

impl fmt::Debug for HttpStreamRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(k, v)| {
                if is_sensitive_header(k) {
                    (k.as_str(), "[REDACTED]")
                } else {
                    (k.as_str(), v.as_str())
                }
            })
            .collect();
        f.debug_struct("HttpStreamRequest")
            .field("url", &self.url)
            .field("headers", &redacted_headers)
            .field("body", &self.body)
            .finish()
    }
}

/// Asynchronous stream of raw HTTP response body chunks.
pub trait HttpByteStream: Send {
    /// Reads the next byte chunk from the HTTP response body, or `None` on EOF.
    fn next_bytes(&mut self) -> BoxFuture<'_, Option<Result<Bytes, LlmError>>>;
}

/// Raw HTTP response returned by an [`HttpTransport`].
pub struct HttpStreamResponse {
    pub status: u16,
    pub body: Box<dyn HttpByteStream>,
}

/// Injectable HTTP streaming transport seam implemented by `reqwest` in production
/// and mock transports in offline tests.
pub trait HttpTransport: Send + Sync {
    /// Executes an HTTP POST request and opens a streaming byte response.
    fn post_stream<'a>(
        &'a self,
        req: HttpStreamRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<HttpStreamResponse, LlmError>>;
}

/// Production [`HttpTransport`] powered by `reqwest` (`rustls-tls`).
#[derive(Debug)]
pub struct ReqwestTransport {
    connect_timeout: Duration,
    client: OnceLock<Result<reqwest::Client, String>>,
}

impl ReqwestTransport {
    /// Creates a transport configuring `connect_timeout` and validating TLS client setup upfront.
    ///
    /// # Errors
    /// Returns [`LlmError::ProviderTransport`] if the underlying HTTP client cannot initialize.
    pub fn try_new(connect_timeout: Duration) -> Result<Self, LlmError> {
        let client = Self::build_client(connect_timeout)?;
        let cell = OnceLock::new();
        let _ = cell.set(Ok(client));
        Ok(Self {
            connect_timeout,
            client: cell,
        })
    }

    /// Creates a lazy-initializing transport validated on first outbound request.
    #[must_use]
    pub fn lazy(connect_timeout: Duration) -> Self {
        Self {
            connect_timeout,
            client: OnceLock::new(),
        }
    }

    fn build_client(connect_timeout: Duration) -> Result<reqwest::Client, LlmError> {
        reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .build()
            .map_err(|err| {
                LlmError::ProviderTransport(format!("failed to build HTTP client: {err}"))
            })
    }

    fn get_client(&self) -> Result<reqwest::Client, LlmError> {
        let entry = self.client.get_or_init(|| {
            Self::build_client(self.connect_timeout).map_err(|err| err.to_string())
        });
        match entry {
            Ok(client) => Ok(client.clone()),
            Err(msg) => Err(LlmError::ProviderTransport(msg.clone())),
        }
    }
}

impl HttpTransport for ReqwestTransport {
    fn post_stream<'a>(
        &'a self,
        req: HttpStreamRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<HttpStreamResponse, LlmError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(LlmError::Cancelled);
            }
            let client = self.get_client()?;
            let mut builder = client.post(&req.url);
            for (name, value) in &req.headers {
                builder = builder.header(name, value);
            }
            let send_fut = builder.json(&req.body).send();
            let response = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(LlmError::Cancelled),
                res = send_fut => res.map_err(|err| LlmError::ProviderTransport(format!("HTTP request failed: {err}")))?,
            };

            let status = response.status().as_u16();
            Ok(HttpStreamResponse {
                status,
                body: Box::new(ReqwestByteStream { response }),
            })
        })
    }
}

struct ReqwestByteStream {
    response: reqwest::Response,
}

impl HttpByteStream for ReqwestByteStream {
    fn next_bytes(&mut self) -> BoxFuture<'_, Option<Result<Bytes, LlmError>>> {
        Box::pin(async move {
            match self.response.chunk().await {
                Ok(Some(chunk)) => Some(Ok(chunk)),
                Ok(None) => None,
                Err(err) => Some(Err(LlmError::ProviderTransport(format!(
                    "HTTP response stream error: {err}"
                )))),
            }
        })
    }
}

pub(crate) async fn open_sse_stream<P: SseEventParser + 'static>(
    transport: &dyn HttpTransport,
    req: HttpStreamRequest,
    cancel: &CancellationToken,
    idle_timeout: Duration,
    parser: P,
) -> Result<Box<dyn ModelStream>, LlmError> {
    if cancel.is_cancelled() {
        return Err(LlmError::Cancelled);
    }
    let response = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(LlmError::Cancelled),
        () = tokio::time::sleep(idle_timeout) => {
            return Err(LlmError::ProviderTransport(format!(
                "HTTP response header timeout after {} ms",
                idle_timeout.as_millis()
            )));
        }
        res = transport.post_stream(req, cancel) => res?,
    };
    if !(200..300).contains(&response.status) {
        let detail = drain_error_body(response.body, cancel, idle_timeout).await;
        return Err(classify_http_status(response.status, detail));
    }

    Ok(Box::new(HttpSseModelStream {
        byte_stream: response.body,
        decoder: SseDecoder::default(),
        parser,
        pending: VecDeque::new(),
        cancel: cancel.clone(),
        idle_timeout,
        finished: false,
    }))
}

async fn drain_error_body(
    mut body: Box<dyn HttpByteStream>,
    cancel: &CancellationToken,
    idle_timeout: Duration,
) -> String {
    let mut buf = Vec::new();
    while buf.len() < MAX_ERROR_BODY_BYTES {
        if cancel.is_cancelled() {
            break;
        }
        let next = tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            () = tokio::time::sleep(idle_timeout) => break,
            chunk = body.next_bytes() => chunk,
        };
        match next {
            Some(Ok(bytes)) => {
                let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(buf.len());
                let take = remaining.min(bytes.len());
                buf.extend_from_slice(&bytes[..take]);
                if bytes.len() > remaining {
                    break;
                }
            }
            Some(Err(_)) | None => break,
        }
    }

    let text = String::from_utf8_lossy(&buf).trim().to_owned();
    if text.is_empty() {
        "empty error body".to_owned()
    } else {
        text
    }
}

fn classify_http_status(status: u16, detail: String) -> LlmError {
    match status {
        401 | 403 => LlmError::AuthenticationFailed(format!("HTTP {status}: {detail}")),
        429 => LlmError::RateLimited(format!("HTTP {status}: {detail}")),
        400 | 422 => LlmError::InvalidRequest(format!("HTTP {status}: {detail}")),
        500..=599 => LlmError::HttpStatus {
            status,
            message: detail,
            retryable: true,
        },
        _ => LlmError::HttpStatus {
            status,
            message: detail,
            retryable: false,
        },
    }
}

struct HttpSseModelStream<P: SseEventParser> {
    byte_stream: Box<dyn HttpByteStream>,
    decoder: SseDecoder,
    parser: P,
    pending: VecDeque<StreamChunk>,
    cancel: CancellationToken,
    idle_timeout: Duration,
    finished: bool,
}

impl<P: SseEventParser> HttpSseModelStream<P> {
    async fn next_chunk_inner(&mut self) -> Option<Result<StreamChunk, LlmError>> {
        if self.cancel.is_cancelled() {
            self.finished = true;
            return Some(Err(LlmError::Cancelled));
        }
        if let Some(chunk) = self.pending.pop_front() {
            return Some(Ok(chunk));
        }
        if self.finished {
            return None;
        }

        loop {
            if self.cancel.is_cancelled() {
                self.finished = true;
                return Some(Err(LlmError::Cancelled));
            }

            let next = tokio::select! {
                biased;
                () = self.cancel.cancelled() => {
                    self.finished = true;
                    return Some(Err(LlmError::Cancelled));
                }
                () = tokio::time::sleep(self.idle_timeout) => {
                    self.finished = true;
                    return Some(Err(LlmError::ProviderTransport(format!(
                        "SSE stream idle timeout after {} ms",
                        self.idle_timeout.as_millis()
                    ))));
                }
                chunk = self.byte_stream.next_bytes() => chunk,
            };

            match next {
                Some(Ok(bytes)) => {
                    let events = match self.decoder.feed(&bytes) {
                        Ok(events) => events,
                        Err(err) => {
                            self.finished = true;
                            return Some(Err(err));
                        }
                    };
                    for event in events {
                        match self.parser.parse_event(event) {
                            Ok(chunks) => self.pending.extend(chunks),
                            Err(err) => {
                                self.finished = true;
                                return Some(Err(err));
                            }
                        }
                    }
                    if let Some(chunk) = self.pending.pop_front() {
                        return Some(Ok(chunk));
                    }
                }
                Some(Err(err)) => {
                    self.finished = true;
                    return Some(Err(err));
                }
                None => {
                    match self.decoder.finish() {
                        Ok(Some(event)) => match self.parser.parse_event(event) {
                            Ok(chunks) => self.pending.extend(chunks),
                            Err(err) => {
                                self.finished = true;
                                return Some(Err(err));
                            }
                        },
                        Ok(None) => {}
                        Err(err) => {
                            self.finished = true;
                            return Some(Err(err));
                        }
                    }
                    match self.parser.finish() {
                        Ok(chunks) => self.pending.extend(chunks),
                        Err(err) => {
                            self.finished = true;
                            return Some(Err(err));
                        }
                    }
                    self.finished = true;
                    return self.pending.pop_front().map(Ok);
                }
            }
        }
    }
}

impl<P: SseEventParser> ModelStream for HttpSseModelStream<P> {
    fn next_chunk(&mut self) -> BoxFuture<'_, Option<Result<StreamChunk, LlmError>>> {
        Box::pin(self.next_chunk_inner())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::HttpStreamRequest;

    #[test]
    fn redacts_sensitive_headers_in_debug() {
        let req = HttpStreamRequest {
            url: "https://api.example.com/v1/responses".to_owned(),
            headers: vec![
                ("Authorization".to_owned(), "Bearer sk-secret".to_owned()),
                ("x-api-key".to_owned(), "ant-secret".to_owned()),
                ("Content-Type".to_owned(), "application/json".to_owned()),
            ],
            body: json!({"model": "test"}),
        };
        let rendered = format!("{req:?}");
        assert!(!rendered.contains("sk-secret"));
        assert!(!rendered.contains("ant-secret"));
        assert!(rendered.contains("[REDACTED]"));
        assert!(rendered.contains("application/json"));
    }
}
