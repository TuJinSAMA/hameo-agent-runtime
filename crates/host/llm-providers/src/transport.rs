use std::collections::VecDeque;
use std::fmt;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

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
    pub retry_after_ms: Option<u64>,
    pub body: Box<dyn HttpByteStream>,
}

impl HttpStreamResponse {
    /// Creates an [`HttpStreamResponse`] without a `Retry-After` directive.
    #[must_use]
    pub fn new(status: u16, body: Box<dyn HttpByteStream>) -> Self {
        Self {
            status,
            retry_after_ms: None,
            body,
        }
    }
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
    /// Returns [`LlmError::InvalidRequest`] if the underlying HTTP client cannot initialize.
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
            .map_err(|err| LlmError::InvalidRequest(format!("failed to build HTTP client: {err}")))
    }

    fn get_client(&self) -> Result<reqwest::Client, LlmError> {
        let entry = self.client.get_or_init(|| {
            Self::build_client(self.connect_timeout).map_err(|err| err.to_string())
        });
        match entry {
            Ok(client) => Ok(client.clone()),
            Err(msg) => Err(LlmError::InvalidRequest(msg.clone())),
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
                if is_sensitive_header(name) {
                    let mut header_val =
                        reqwest::header::HeaderValue::from_str(value).map_err(|err| {
                            LlmError::InvalidRequest(format!(
                                "invalid sensitive HTTP header `{name}`: {err}"
                            ))
                        })?;
                    header_val.set_sensitive(true);
                    builder = builder.header(name, header_val);
                } else {
                    builder = builder.header(name, value);
                }
            }
            let send_fut = builder.json(&req.body).send();
            let response = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(LlmError::Cancelled),
                res = send_fut => res.map_err(|err| {
                    // Builder errors (bad URL, header, body) fail identically on every attempt.
                    if err.is_builder() {
                        LlmError::InvalidRequest(format!("HTTP request could not be built: {err}"))
                    } else {
                        LlmError::ProviderTransport(format!("HTTP request failed: {err}"))
                    }
                })?,
            };

            let status = response.status().as_u16();
            let now_secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let retry_after_ms = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|val| val.to_str().ok())
                .and_then(|raw| parse_retry_after_header(raw, now_secs));
            Ok(HttpStreamResponse {
                status,
                retry_after_ms,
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
        let retry_after_ms = response.retry_after_ms;
        let detail = drain_error_body(response.body, cancel, idle_timeout).await;
        return Err(classify_http_status(
            response.status,
            detail,
            retry_after_ms,
        ));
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

/// Provider error `code`/`type` values reported inside a 2xx SSE stream that mean a
/// transient server-side condition.
const TRANSIENT_STREAM_ERROR_KINDS: &[&str] = &[
    "server_error",
    "api_error",
    "overloaded_error",
    "internal_error",
    "internal_server_error",
    "service_unavailable",
];

/// Provider error `code`/`type` values reported inside a 2xx SSE stream that mean throttling.
const RATE_LIMIT_STREAM_ERROR_KINDS: &[&str] = &["rate_limit_exceeded", "rate_limit_error"];

/// Classifies an error event that a provider emitted inside an SSE stream.
///
/// Only recognized transient or rate-limit kinds stay retryable. Unknown or missing kinds are
/// treated as permanent (`InvalidRequest`) so the runtime retry policy does not re-send a
/// request the provider rejected for its content (context length, invalid prompt, policy).
pub(crate) fn classify_stream_error_event(kinds: &[Option<&str>], message: String) -> LlmError {
    let has_kind = |set: &[&str]| kinds.iter().flatten().any(|kind| set.contains(kind));
    if has_kind(RATE_LIMIT_STREAM_ERROR_KINDS) {
        LlmError::rate_limited(message)
    } else if has_kind(TRANSIENT_STREAM_ERROR_KINDS) {
        LlmError::ProviderTransport(message)
    } else {
        LlmError::InvalidRequest(message)
    }
}

fn classify_http_status(status: u16, detail: String, retry_after_ms: Option<u64>) -> LlmError {
    match status {
        401 | 403 => LlmError::AuthenticationFailed(format!("HTTP {status}: {detail}")),
        429 => LlmError::RateLimited {
            message: format!("HTTP {status}: {detail}"),
            retry_after_ms,
        },
        400 | 422 => LlmError::InvalidRequest(format!("HTTP {status}: {detail}")),
        500..=599 => LlmError::HttpStatus {
            status,
            message: detail,
            retryable: true,
            retry_after_ms,
        },
        _ => LlmError::HttpStatus {
            status,
            message: detail,
            retryable: false,
            retry_after_ms: None,
        },
    }
}

pub(crate) fn parse_retry_after_header(raw: &str, now_unix_secs: u64) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return trimmed.parse::<u64>().ok().map(|s| s.saturating_mul(1_000));
    }
    parse_imf_fixdate(trimmed).map(|target_secs| {
        target_secs
            .saturating_sub(now_unix_secs)
            .saturating_mul(1_000)
    })
}

fn parse_imf_fixdate(raw: &str) -> Option<u64> {
    // Expected format: "Wed, 21 Oct 2015 07:28:00 GMT"
    let (weekday, rest) = raw.split_once(", ")?;
    if !matches!(
        weekday,
        "Mon" | "Tue" | "Wed" | "Thu" | "Fri" | "Sat" | "Sun"
    ) {
        return None;
    }
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() != 5 || parts[4] != "GMT" {
        return None;
    }
    let day = parts[0].parse::<u32>().ok()?;
    let month = match parts[1] {
        "Jan" => 1_u32,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year = parts[2].parse::<i64>().ok()?;
    if year < 1970 {
        return None;
    }
    let max_day = days_in_month(year, month);
    if day == 0 || day > max_day {
        return None;
    }
    let mut time_parts = parts[3].split(':');
    let hour = time_parts.next()?.parse::<u64>().ok()?;
    let minute = time_parts.next()?.parse::<u64>().ok()?;
    let second = time_parts.next()?.parse::<u64>().ok()?;
    if time_parts.next().is_some() || hour >= 24 || minute >= 60 || second >= 60 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    u64::try_from(days)
        .ok()
        .map(|d| d.saturating_mul(86_400) + hour * 3_600 + minute * 60 + second)
}

const fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Howard Hinnant's civil-from-epoch algorithm converting Gregorian date to days since 1970-01-01.
const fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = month as i64;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + (day as i64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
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
    fn classifies_in_stream_error_kinds_by_retryability() {
        use hameo_llm::LlmError;

        use super::classify_stream_error_event;

        let permanent = classify_stream_error_event(
            &[
                Some("context_length_exceeded"),
                Some("invalid_request_error"),
            ],
            "too long".to_owned(),
        );
        assert!(matches!(permanent, LlmError::InvalidRequest(_)));
        assert!(!permanent.is_retryable());

        let unknown = classify_stream_error_event(&[None], "boom".to_owned());
        assert!(!unknown.is_retryable());

        let rate = classify_stream_error_event(&[Some("rate_limit_error")], "slow".to_owned());
        assert!(matches!(rate, LlmError::RateLimited { .. }));
        assert!(rate.is_retryable());

        let overloaded =
            classify_stream_error_event(&[None, Some("overloaded_error")], "busy".to_owned());
        assert!(matches!(overloaded, LlmError::ProviderTransport(_)));
        assert!(overloaded.is_retryable());
    }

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

    #[test]
    fn parses_retry_after_delta_seconds_and_imf_fixdate_and_preserves_on_errors() {
        use hameo_llm::LlmError;

        use super::classify_http_status;
        use super::parse_retry_after_header;

        assert_eq!(parse_retry_after_header("0", 1_000), Some(0));
        assert_eq!(parse_retry_after_header(" 3 ", 1_000), Some(3_000));
        assert_eq!(parse_retry_after_header("120", 1_000), Some(120_000));
        assert_eq!(parse_retry_after_header("-5", 1_000), None);
        assert_eq!(parse_retry_after_header("", 1_000), None);

        // Wed, 21 Oct 2015 07:28:00 GMT == 1445412480 Unix seconds
        let target_secs = 1_445_412_480;
        assert_eq!(
            parse_retry_after_header("Wed, 21 Oct 2015 07:28:00 GMT", target_secs - 5),
            Some(5_000)
        );
        assert_eq!(
            parse_retry_after_header("Wed, 21 Oct 2015 07:28:00 GMT", target_secs + 10),
            Some(0)
        );
        assert_eq!(
            parse_retry_after_header("Wed, 32 Oct 2015 07:28:00 GMT", target_secs),
            None
        );

        let err_429 = classify_http_status(429, "slow down".to_owned(), Some(1_000));
        assert_eq!(
            err_429,
            LlmError::RateLimited {
                message: "HTTP 429: slow down".to_owned(),
                retry_after_ms: Some(1_000),
            }
        );

        let err_503 = classify_http_status(503, "busy".to_owned(), Some(2_000));
        assert_eq!(
            err_503,
            LlmError::HttpStatus {
                status: 503,
                message: "busy".to_owned(),
                retryable: true,
                retry_after_ms: Some(2_000),
            }
        );

        let err_404 = classify_http_status(404, "missing".to_owned(), Some(2_000));
        assert_eq!(
            err_404,
            LlmError::HttpStatus {
                status: 404,
                message: "missing".to_owned(),
                retryable: false,
                retry_after_ms: None,
            }
        );
    }

    #[tokio::test]
    async fn reqwest_transport_extracts_retry_after_header_on_429() {
        use std::io::Read as _;
        use std::io::Write as _;
        use std::net::TcpListener;
        use std::net::TcpStream;
        use std::thread;
        use std::time::Duration;

        use hameo_llm::LlmError;
        use hameo_protocol::CancellationToken;
        use serde_json::json;

        use super::HttpStreamRequest;
        use super::HttpTransport;
        use super::ReqwestTransport;
        use super::drain_error_body;

        let require_live = std::env::var_os("HAMEO_REQUIRE_LIVE_HOST_TESTS")
            .is_some_and(|v| !v.is_empty() && v != "0");
        let probe = match TcpListener::bind("127.0.0.1:0") {
            Ok(probe) => probe,
            Err(err) => {
                assert!(
                    !require_live,
                    "HAMEO_REQUIRE_LIVE_HOST_TESTS is set, but loopback bind failed: {err}"
                );
                return;
            }
        };
        let Ok(probe_addr) = probe.local_addr() else {
            assert!(
                !require_live,
                "HAMEO_REQUIRE_LIVE_HOST_TESTS is set, but loopback local_addr failed"
            );
            return;
        };
        if let Err(err) = TcpStream::connect(probe_addr) {
            assert!(
                !require_live,
                "HAMEO_REQUIRE_LIVE_HOST_TESTS is set, but loopback connect failed: {err}"
            );
            return;
        }
        drop(probe);

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().expect("accept");
            let mut buf = [0_u8; 2048];
            let _ = sock.read(&mut buf);
            let resp = "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 2\r\nContent-Length: 9\r\nConnection: close\r\n\r\nslow down";
            sock.write_all(resp.as_bytes()).expect("write response");
            sock.flush().expect("flush");
        });

        let transport = ReqwestTransport::try_new(Duration::from_secs(2)).expect("reqwest client");
        let cancel = CancellationToken::new();
        let req = HttpStreamRequest {
            url: format!("http://{addr}/v1/responses"),
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: json!({"model": "test"}),
        };
        let raw_resp = transport
            .post_stream(req, &cancel)
            .await
            .expect("receive 429 response");
        assert_eq!(raw_resp.status, 429);
        assert_eq!(raw_resp.retry_after_ms, Some(2_000));
        let retry_after_ms = raw_resp.retry_after_ms;
        let detail = drain_error_body(raw_resp.body, &cancel, Duration::from_secs(2)).await;
        let err = super::classify_http_status(raw_resp.status, detail, retry_after_ms);
        assert_eq!(
            err,
            LlmError::RateLimited {
                message: "HTTP 429: slow down".to_owned(),
                retry_after_ms: Some(2_000),
            }
        );

        server.join().expect("join loopback thread");
    }
}
