use std::collections::BTreeMap;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use url::Host;
use url::Url;

use crate::config::WebFetchConfigSpec;
use crate::error::WebError;
use crate::extract::WebExtractFormat;
use crate::extract::extract_html_content;
use crate::ssrf::is_non_public_ip;
use crate::ssrf::validate_url_policy;

/// Abstracts hostname DNS resolution for deterministic SSRF and DNS-rebinding testing.
pub trait DnsResolver: Send + Sync {
    /// Resolves `(host, port)` to a list of socket addresses.
    fn resolve<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> BoxFuture<'a, Result<Vec<SocketAddr>, WebError>>;
}

/// Default DNS resolver powered by `tokio::net::lookup_host`.
#[derive(Clone, Debug, Default)]
pub struct SystemDnsResolver;

impl DnsResolver for SystemDnsResolver {
    fn resolve<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> BoxFuture<'a, Result<Vec<SocketAddr>, WebError>> {
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host, port)).await.map_err(|err| {
                WebError::Transport(format!("DNS lookup failed for `{host}`: {err}"))
            })?;
            Ok(addrs.collect())
        })
    }
}

/// Single-hop HTTP response returned by [`WebHttpTransport`].
#[derive(Clone, Debug)]
pub struct WebHttpResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
    pub truncated: bool,
}

/// Single-hop HTTP GET transport pinned to validated `resolved_addrs`.
pub trait WebHttpTransport: Send + Sync {
    /// Sends one HTTP GET request without following redirects automatically.
    #[allow(clippy::too_many_arguments)]
    fn get_pinned<'a>(
        &'a self,
        url: &'a Url,
        resolved_addrs: &'a [SocketAddr],
        headers: &'a BTreeMap<String, String>,
        user_agent: &'a str,
        max_bytes: usize,
        timeout: Duration,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<WebHttpResponse, WebError>>;
}

/// Production HTTP GET transport powered by `reqwest` with automatic redirects disabled
/// and explicit DNS address pinning via `ClientBuilder::resolve_to_addrs`.
#[derive(Clone, Debug, Default)]
pub struct ReqwestWebTransport;

impl WebHttpTransport for ReqwestWebTransport {
    #[allow(clippy::too_many_arguments)]
    fn get_pinned<'a>(
        &'a self,
        url: &'a Url,
        resolved_addrs: &'a [SocketAddr],
        headers: &'a BTreeMap<String, String>,
        user_agent: &'a str,
        max_bytes: usize,
        timeout: Duration,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<WebHttpResponse, WebError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(WebError::Cancelled);
            }

            let mut client_builder = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(timeout.min(Duration::from_secs(10)));

            if let Some(host) = url.host_str() {
                let clean_host = host.trim_matches(['[', ']']);
                if !resolved_addrs.is_empty()
                    && !matches!(url.host(), Some(Host::Ipv4(_) | Host::Ipv6(_)))
                {
                    client_builder = client_builder.resolve_to_addrs(clean_host, resolved_addrs);
                }
            }

            let client = client_builder.build().map_err(|err| {
                WebError::Transport(format!("failed building HTTP client: {err}"))
            })?;

            let mut req_builder = client
                .get(url.as_str())
                .header(reqwest::header::USER_AGENT, user_agent);
            for (k, v) in headers {
                req_builder = req_builder.header(k, v);
            }

            let deadline = tokio::time::sleep(timeout);
            tokio::pin!(deadline);

            let mut response = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(WebError::Cancelled),
                () = &mut deadline => return Err(WebError::Timeout),
                res = req_builder.send() => res.map_err(|err| {
                    if err.is_timeout() {
                        WebError::Timeout
                    } else {
                        WebError::Transport(format!("HTTP request failed: {err}"))
                    }
                })?,
            };

            let status = response.status().as_u16();
            let mut resp_headers = BTreeMap::new();
            for (name, val) in response.headers() {
                if let Ok(val_str) = val.to_str() {
                    resp_headers.insert(name.as_str().to_ascii_lowercase(), val_str.to_owned());
                }
            }

            let mut body = Vec::new();
            let mut truncated = false;
            loop {
                let chunk_opt = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Err(WebError::Cancelled),
                    () = &mut deadline => return Err(WebError::Timeout),
                    res = response.chunk() => res.map_err(|err| {
                        WebError::Transport(format!("HTTP body read error: {err}"))
                    })?,
                };
                let Some(chunk) = chunk_opt else {
                    break;
                };
                if body.len() + chunk.len() > max_bytes {
                    let take = max_bytes.saturating_sub(body.len());
                    body.extend_from_slice(&chunk[..take]);
                    truncated = true;
                    break;
                }
                body.extend_from_slice(&chunk);
            }

            Ok(WebHttpResponse {
                status,
                headers: resp_headers,
                body,
                truncated,
            })
        })
    }
}

/// Extracted response returned by [`WebFetchClient::fetch`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchedWebResponse {
    pub requested_url: String,
    pub final_url: String,
    pub status: u16,
    pub content_type: Option<String>,
    pub title: Option<String>,
    pub content: String,
    pub byte_len: usize,
    pub truncated: bool,
    pub redirects_followed: usize,
}

/// SSRF-hardened HTTP fetch client performing DNS pinning, per-hop redirect validation,
/// cross-origin credential header stripping, and bounded extraction.
pub struct WebFetchClient {
    spec: WebFetchConfigSpec,
    dns: Arc<dyn DnsResolver>,
    transport: Arc<dyn WebHttpTransport>,
}

impl std::fmt::Debug for WebFetchClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebFetchClient")
            .field("spec", &self.spec)
            .finish_non_exhaustive()
    }
}

impl WebFetchClient {
    /// Creates a production client backed by system DNS and `reqwest`.
    #[must_use]
    pub fn new(spec: WebFetchConfigSpec) -> Self {
        Self {
            spec,
            dns: Arc::new(SystemDnsResolver),
            transport: Arc::new(ReqwestWebTransport),
        }
    }

    /// Creates a client with custom DNS and HTTP transport backends (for testing).
    #[must_use]
    pub fn with_backends(
        spec: WebFetchConfigSpec,
        dns: Arc<dyn DnsResolver>,
        transport: Arc<dyn WebHttpTransport>,
    ) -> Self {
        Self {
            spec,
            dns,
            transport,
        }
    }

    /// Returns the resolved configuration spec.
    #[must_use]
    pub const fn spec(&self) -> &WebFetchConfigSpec {
        &self.spec
    }

    /// Fetches `raw_url` securely, validating every redirect hop against SSRF and domain policies.
    ///
    /// # Errors
    /// Returns [`WebError`] on policy violation, SSRF block, redirect overflow, timeout, cancel,
    /// HTTP 4xx/5xx status, or transport error.
    pub async fn fetch(
        &self,
        raw_url: &str,
        format: WebExtractFormat,
        timeout_override_ms: Option<u64>,
        cancel: &CancellationToken,
    ) -> Result<FetchedWebResponse, WebError> {
        if cancel.is_cancelled() {
            return Err(WebError::Cancelled);
        }

        let requested_url = Url::parse(raw_url.trim())
            .map_err(|err| WebError::InvalidUrl(format!("invalid URL `{raw_url}`: {err}")))?;
        let effective_timeout_ms = timeout_override_ms
            .unwrap_or(self.spec.timeout_ms)
            .min(self.spec.timeout_ms);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(effective_timeout_ms);

        let mut current_url = requested_url.clone();
        let initial_origin = url_origin_key(&requested_url);
        let mut active_headers = self.spec.default_headers.clone();

        for hop in 0..=self.spec.max_redirects {
            validate_url_policy(&current_url, &self.spec)?;
            if url_origin_key(&current_url) != initial_origin {
                strip_sensitive_cross_origin_headers(&mut active_headers);
            }

            let resolved_addrs = self.resolve_and_validate_addrs(&current_url).await?;
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(WebError::Timeout);
            }

            let resp = self
                .transport
                .get_pinned(
                    &current_url,
                    &resolved_addrs,
                    &active_headers,
                    &self.spec.user_agent,
                    self.spec.max_response_bytes,
                    remaining,
                    cancel,
                )
                .await?;

            if is_redirect_status(resp.status) {
                if hop >= self.spec.max_redirects {
                    return Err(WebError::TooManyRedirects {
                        max_redirects: self.spec.max_redirects,
                    });
                }
                let Some(location) = resp.headers.get("location") else {
                    return Err(WebError::Transport(format!(
                        "redirect HTTP {} missing Location header",
                        resp.status
                    )));
                };
                current_url = current_url.join(location).map_err(|err| {
                    WebError::InvalidUrl(format!("invalid redirect location `{location}`: {err}"))
                })?;
                continue;
            }

            if !(200..300).contains(&resp.status) {
                let preview = String::from_utf8_lossy(&resp.body[..resp.body.len().min(512)]);
                return Err(WebError::HttpStatus {
                    status: resp.status,
                    message: preview.trim().to_owned(),
                });
            }

            let content_type = resp.headers.get("content-type").cloned();
            let byte_len = resp.body.len();
            let (title, content) =
                format_response_body(content_type.as_deref(), &resp.body, format);

            return Ok(FetchedWebResponse {
                requested_url: requested_url.to_string(),
                final_url: current_url.to_string(),
                status: resp.status,
                content_type,
                title,
                content,
                byte_len,
                truncated: resp.truncated,
                redirects_followed: hop,
            });
        }

        Err(WebError::TooManyRedirects {
            max_redirects: self.spec.max_redirects,
        })
    }

    async fn resolve_and_validate_addrs(&self, url: &Url) -> Result<Vec<SocketAddr>, WebError> {
        let port = url.port_or_known_default().unwrap_or(80);
        let addrs = match url.host() {
            Some(Host::Ipv4(v4)) => vec![SocketAddr::new(IpAddr::V4(v4), port)],
            Some(Host::Ipv6(v6)) => vec![SocketAddr::new(IpAddr::V6(v6), port)],
            Some(Host::Domain(domain)) => {
                let resolved = self.dns.resolve(domain, port).await?;
                if resolved.is_empty() {
                    return Err(WebError::Transport(format!(
                        "DNS lookup returned zero addresses for `{domain}`"
                    )));
                }
                resolved
            }
            None => {
                return Err(WebError::InvalidUrl("URL is missing a host".to_owned()));
            }
        };

        if self.spec.block_private_networks {
            for addr in &addrs {
                if is_non_public_ip(addr.ip()) {
                    return Err(WebError::SsrfBlocked(format!(
                        "resolved IP `{}` for `{}` is in a blocked non-public range",
                        addr.ip(),
                        url.host_str().unwrap_or("<unknown>")
                    )));
                }
            }
        }
        Ok(addrs)
    }
}

fn is_redirect_status(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

fn url_origin_key(url: &Url) -> (String, String, Option<u16>) {
    (
        url.scheme().to_ascii_lowercase(),
        url.host_str().unwrap_or("").to_ascii_lowercase(),
        url.port_or_known_default(),
    )
}

fn strip_sensitive_cross_origin_headers(headers: &mut BTreeMap<String, String>) {
    headers.retain(|k, _| {
        let lower = k.to_ascii_lowercase();
        lower != "authorization" && lower != "cookie" && lower != "proxy-authorization"
    });
}

fn format_response_body(
    content_type: Option<&str>,
    body: &[u8],
    format: WebExtractFormat,
) -> (Option<String>, String) {
    let mime = content_type
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    if !mime.is_empty()
        && !mime.contains("html")
        && !mime.starts_with("text/")
        && !mime.contains("json")
        && !mime.contains("xml")
    {
        return (
            None,
            format!(
                "[binary or unsupported content-type `{mime}` ({} bytes)]",
                body.len()
            ),
        );
    }

    let text = String::from_utf8_lossy(body);
    let looks_html = mime.contains("html")
        || (mime.is_empty()
            && text
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("<!doctype html"));

    if looks_html {
        let extracted = extract_html_content(&text, format);
        (extracted.title, extracted.content)
    } else {
        (None, text.into_owned())
    }
}
