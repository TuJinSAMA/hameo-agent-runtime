use std::sync::Arc;

use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_tools::EffectClass;
use hameo_tools::EffectDeclaration;
use hameo_tools::ToolCallContext;
use hameo_tools::ToolError;
use hameo_tools::ToolExecutionOutput;
use hameo_tools::ToolExecutionRequest;
use hameo_tools::ToolHandler;
use hameo_tools::ToolSpec;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use url::Url;

use crate::client::WebFetchClient;
use crate::extract::WebExtractFormat;
use crate::ssrf::validate_url_policy;

const DEFAULT_MAX_CHARS: usize = 32_000;
const MAX_ALLOWED_CHARS: usize = 200_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WebFetchArgs {
    url: String,
    #[serde(default)]
    format: Option<WebExtractFormat>,
    #[serde(default)]
    max_chars: Option<usize>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

/// SSRF-hardened `web_fetch` [`ToolHandler`] retrieving and extracting web content.
#[derive(Debug)]
pub struct WebFetchTool {
    spec: ToolSpec,
    client: Arc<WebFetchClient>,
}

impl WebFetchTool {
    /// Creates a new `web_fetch` tool backed by `client`.
    #[must_use]
    pub fn new(client: Arc<WebFetchClient>) -> Self {
        let max_timeout = client.spec().timeout_ms;
        Self {
            spec: ToolSpec {
                name: "web_fetch".to_owned(),
                description: "Fetches an HTTP/HTTPS web page with SSRF protection, DNS pinning, redirect validation, and readable markdown/text extraction.".to_owned(),
                parameters_schema: json!({
                    "type": "object",
                    "properties": {
                        "url": { "type": "string", "description": "Target HTTP or HTTPS URL" },
                        "format": {
                            "type": "string",
                            "enum": ["markdown", "text", "raw"],
                            "description": "Output format (default 'markdown')"
                        },
                        "max_chars": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 200000
                        },
                        "timeout_ms": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": max_timeout
                        }
                    },
                    "required": ["url"],
                    "additionalProperties": false
                }),
                effect: EffectDeclaration {
                    effect_class: EffectClass::ReadOnly,
                    resource_scope: "network:http:read".to_owned(),
                    requires_idempotency_key: false,
                },
                strict: None,
            },
            client,
        }
    }

    fn parse_and_validate(
        &self,
        arguments: &Value,
    ) -> Result<(String, WebExtractFormat, usize, Option<u64>), ToolError> {
        let args: WebFetchArgs = serde_json::from_value(arguments.clone()).map_err(|err| {
            ToolError::InvalidArguments(format!("invalid `web_fetch` arguments: {err}"))
        })?;
        let trimmed_url = args.url.trim();
        if trimmed_url.is_empty() {
            return Err(ToolError::InvalidArguments(
                "field `url` must not be empty".to_owned(),
            ));
        }

        let parsed = Url::parse(trimmed_url).map_err(|err| {
            ToolError::InvalidArguments(format!("invalid URL `{}`: {err}", args.url))
        })?;
        if let Err(err) = validate_url_policy(&parsed, self.client.spec()) {
            return Err(err.into());
        }

        let max_chars = match args.max_chars {
            Some(0) => {
                return Err(ToolError::InvalidArguments(
                    "max_chars must be >= 1".to_owned(),
                ));
            }
            Some(n) if n > MAX_ALLOWED_CHARS => {
                return Err(ToolError::InvalidArguments(format!(
                    "max_chars ({n}) must be <= {MAX_ALLOWED_CHARS}"
                )));
            }
            Some(n) => n,
            None => DEFAULT_MAX_CHARS,
        };

        if let Some(timeout_ms) = args.timeout_ms {
            let max_allowed = self.client.spec().timeout_ms;
            if timeout_ms == 0 || timeout_ms > max_allowed {
                return Err(ToolError::InvalidArguments(format!(
                    "timeout_ms ({timeout_ms}) must be within 1..={max_allowed}"
                )));
            }
        }

        Ok((
            trimmed_url.to_owned(),
            args.format.unwrap_or(WebExtractFormat::Markdown),
            max_chars,
            args.timeout_ms,
        ))
    }
}

impl ToolHandler for WebFetchTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn validate_arguments(&self, arguments: &Value) -> Result<(), ToolError> {
        self.parse_and_validate(arguments).map(|_| ())
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let (url, format, max_chars, timeout_ms) =
                self.parse_and_validate(&request.arguments)?;
            let fetched = self
                .client
                .fetch(&url, format, timeout_ms, cancel)
                .await
                .map_err(ToolError::from)?;

            let mut content = fetched.content;
            let mut chars_truncated = false;
            if content.chars().count() > max_chars {
                let cut_byte = content
                    .char_indices()
                    .nth(max_chars)
                    .map_or(content.len(), |(idx, _)| idx);
                content.truncate(cut_byte);
                chars_truncated = true;
            }

            let mut header_lines = vec![
                format!("url: {}", fetched.final_url),
                format!("status: {}", fetched.status),
            ];
            if let Some(ref ct) = fetched.content_type {
                header_lines.push(format!("content_type: {ct}"));
            }
            if let Some(ref title) = fetched.title {
                header_lines.push(format!("title: {title}"));
            }
            if fetched.truncated || chars_truncated {
                header_lines.push("truncated: true".to_owned());
            }

            let rendered = format!("{}\n\n{content}", header_lines.join("\n"));
            Ok(ToolExecutionOutput::text(rendered)
                .with_audit_summary(format!(
                    "web_fetch url={} status={} bytes={} redirects={}",
                    fetched.final_url, fetched.status, fetched.byte_len, fetched.redirects_followed
                ))
                .with_metadata(json!({
                    "requested_url": fetched.requested_url,
                    "final_url": fetched.final_url,
                    "status": fetched.status,
                    "content_type": fetched.content_type,
                    "title": fetched.title,
                    "byte_len": fetched.byte_len,
                    "truncated": fetched.truncated || chars_truncated,
                    "redirects_followed": fetched.redirects_followed,
                })))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::collections::VecDeque;
    use std::net::IpAddr;
    use std::net::Ipv4Addr;
    use std::net::Ipv6Addr;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::time::Duration;

    use hameo_host_local::NetworkAccess;
    use hameo_protocol::BoxFuture;
    use hameo_protocol::CancellationToken;
    use hameo_protocol::SessionId;
    use hameo_protocol::StepId;
    use hameo_protocol::ToolCallId;
    use hameo_protocol::TurnId;
    use hameo_tools::GuardDecision;
    use hameo_tools::MonotonicGuard;
    use hameo_tools::PreExecuteDecision;
    use hameo_tools::PreExecuteHook;
    use hameo_tools::SandboxMode;
    use hameo_tools::ToolCallContext;
    use hameo_tools::ToolError;
    use hameo_tools::ToolExecutionRequest;
    use hameo_tools::ToolHandler;
    use hameo_tools::ToolSchemaPolicy;
    use hameo_tools::prepare_tool_schema;
    use serde_json::json;
    use tokio::io::AsyncBufReadExt;
    use tokio::io::AsyncWriteExt;
    use tokio::io::BufReader;
    use tokio::net::TcpListener;
    use url::Url;

    use super::WebFetchTool;
    use crate::client::DnsResolver;
    use crate::client::WebFetchClient;
    use crate::client::WebHttpResponse;
    use crate::client::WebHttpTransport;
    use crate::config::WebFetchConfigRequest;
    use crate::error::WebError;
    use crate::extract::WebExtractFormat;
    use crate::extract::extract_html_content;
    use crate::policy::NetworkMonotonicGuard;
    use crate::policy::WebFetchApprovalHook;
    use crate::ssrf::is_non_public_ip;

    struct MapDns(BTreeMap<String, Vec<SocketAddr>>);

    impl DnsResolver for MapDns {
        fn resolve<'a>(
            &'a self,
            host: &'a str,
            _port: u16,
        ) -> BoxFuture<'a, Result<Vec<SocketAddr>, WebError>> {
            Box::pin(async move { Ok(self.0.get(host).cloned().unwrap_or_default()) })
        }
    }

    struct ScriptedWebTransport {
        responses: Mutex<VecDeque<Result<WebHttpResponse, WebError>>>,
        captured_headers: Mutex<Vec<BTreeMap<String, String>>>,
    }

    impl ScriptedWebTransport {
        fn new(responses: Vec<Result<WebHttpResponse, WebError>>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                captured_headers: Mutex::new(Vec::new()),
            }
        }
    }

    impl WebHttpTransport for ScriptedWebTransport {
        fn get_pinned<'a>(
            &'a self,
            _url: &'a Url,
            _resolved_addrs: &'a [SocketAddr],
            headers: &'a BTreeMap<String, String>,
            _user_agent: &'a str,
            max_bytes: usize,
            _timeout: Duration,
            _cancel: &'a CancellationToken,
        ) -> BoxFuture<'a, Result<WebHttpResponse, WebError>> {
            Box::pin(async move {
                self.captured_headers
                    .lock()
                    .expect("lock headers")
                    .push(headers.clone());
                let mut res = self
                    .responses
                    .lock()
                    .expect("lock responses")
                    .pop_front()
                    .unwrap_or_else(|| Err(WebError::Transport("no mock response".to_owned())))?;
                if res.body.len() > max_bytes {
                    res.body.truncate(max_bytes);
                    res.truncated = true;
                }
                Ok(res)
            })
        }
    }

    fn sample_ctx(call_id: &ToolCallId) -> ToolCallContext {
        ToolCallContext {
            session_id: SessionId::generate(),
            turn_id: TurnId::generate(),
            step_id: StepId::generate(),
            call_id: call_id.clone(),
            idempotency_key: None,
        }
    }

    #[test]
    fn ssrf_classifier_blocks_all_non_public_ipv4_ipv6_and_mapped_ranges() {
        for ip in [
            IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(172, 16, 5, 4)),
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
            IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
            IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(0, 0, 0, 0)),
            IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1)),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            IpAddr::V6("fc00::1".parse().expect("ula")),
            IpAddr::V6("fe80::1".parse().expect("link local")),
            IpAddr::V6("::ffff:127.0.0.1".parse().expect("mapped loopback")),
            IpAddr::V6("::ffff:169.254.169.254".parse().expect("mapped metadata")),
        ] {
            assert!(is_non_public_ip(ip), "expected non-public: {ip}");
        }

        for pub_ip in [
            IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
            IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)),
            IpAddr::V6("2606:2800:220:1:248:1893:25c8:1946".parse().expect("v6")),
        ] {
            assert!(!is_non_public_ip(pub_ip), "expected public: {pub_ip}");
        }
    }

    #[test]
    fn html_extractor_strips_scripts_styles_and_decodes_entities() {
        let html = "<!doctype html><html><head><title>Docs &amp; Guide</title>\
            <style>body{color:red}</style><script>alert('xss')</script></head>\
            <body><h1>Welcome</h1><p>Read &lt;code&gt; &amp; enjoy.</p>\
            <ul><li>First</li><li>Second</li></ul></body></html>";
        let md = extract_html_content(html, WebExtractFormat::Markdown);
        assert_eq!(md.title.as_deref(), Some("Docs & Guide"));
        assert!(md.content.contains("# Welcome"));
        assert!(md.content.contains("Read <code> & enjoy."));
        assert!(md.content.contains("- First"));
        assert!(!md.content.contains("alert"));
        assert!(!md.content.contains("color:red"));
    }

    #[tokio::test]
    async fn blocks_redirect_to_metadata_strips_cross_origin_auth_and_truncates_stream() {
        let req = WebFetchConfigRequest {
            max_response_bytes: Some(128),
            default_headers: BTreeMap::from([
                (
                    "Authorization".to_owned(),
                    "Bearer secret-web-tok".to_owned(),
                ),
                ("X-Safe".to_owned(), "keep".to_owned()),
            ]),
            ..Default::default()
        };
        let spec = req.resolve().expect("resolve");
        assert!(!format!("{spec:?}").contains("secret-web-tok"));

        let mut dns_map = BTreeMap::new();
        dns_map.insert(
            "docs.example.com".to_owned(),
            vec![SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
                443,
            )],
        );
        dns_map.insert(
            "cdn.example.org".to_owned(),
            vec![SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(93, 184, 216, 35)),
                443,
            )],
        );
        dns_map.insert(
            "rebind.example.com".to_owned(),
            vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 8)), 80)],
        );
        let dns = Arc::new(MapDns(dns_map));

        // 1) Cross-origin redirect to public CDN strips Authorization header and truncates body.
        let transport = Arc::new(ScriptedWebTransport::new(vec![
            Ok(WebHttpResponse {
                status: 302,
                headers: BTreeMap::from([(
                    "location".to_owned(),
                    "https://cdn.example.org/page".to_owned(),
                )]),
                body: Vec::new(),
                truncated: false,
            }),
            Ok(WebHttpResponse {
                status: 200,
                headers: BTreeMap::from([("content-type".to_owned(), "text/plain".to_owned())]),
                body: vec![b'a'; 256],
                truncated: false,
            }),
        ]));
        let client = Arc::new(WebFetchClient::with_backends(
            spec.clone(),
            Arc::clone(&dns) as Arc<dyn DnsResolver>,
            transport.clone(),
        ));
        let tool = WebFetchTool::new(Arc::clone(&client));

        let prepared = prepare_tool_schema(
            tool.spec(),
            &ToolSchemaPolicy::default().with_prefer_strict(true),
        )
        .expect("strict schema");
        assert_eq!(prepared.strict, Some(true));

        tool.validate_arguments(&json!({
            "url": "https://docs.example.com/start",
            "format": null,
            "max_chars": null,
            "timeout_ms": null
        }))
        .expect("accepts null optionals");

        let bad_scheme = tool
            .validate_arguments(&json!({ "url": "file:///etc/passwd" }))
            .expect_err("rejects file scheme pre-WAL");
        assert!(matches!(bad_scheme, ToolError::Denied(_)));

        let zero_chars = tool
            .validate_arguments(&json!({ "url": "https://docs.example.com", "max_chars": 0 }))
            .expect_err("rejects zero max_chars pre-WAL");
        assert!(matches!(zero_chars, ToolError::InvalidArguments(_)));

        let call_id = ToolCallId::generate();
        let out = tool
            .execute(
                &sample_ctx(&call_id),
                &ToolExecutionRequest {
                    call_id: call_id.clone(),
                    tool_name: "web_fetch".to_owned(),
                    arguments: json!({
                        "url": "https://docs.example.com/start",
                        "format": "text"
                    }),
                },
                &CancellationToken::new(),
            )
            .await
            .expect("cross-origin fetch");
        assert!(out.text_content().contains("https://cdn.example.org/page"));
        assert!(out.text_content().contains("truncated: true"));

        let captured = transport.captured_headers.lock().expect("headers").clone();
        assert_eq!(captured.len(), 2);
        assert!(captured[0].contains_key("Authorization"));
        assert!(!captured[1].contains_key("Authorization"));
        assert_eq!(captured[1].get("X-Safe").map(String::as_str), Some("keep"));

        // 2) Hop-2 redirect to AWS metadata IP 169.254.169.254 is blocked!
        let ssrf_transport = Arc::new(ScriptedWebTransport::new(vec![Ok(WebHttpResponse {
            status: 301,
            headers: BTreeMap::from([(
                "location".to_owned(),
                "http://169.254.169.254/latest/meta-data".to_owned(),
            )]),
            body: Vec::new(),
            truncated: false,
        })]));
        let ssrf_client = Arc::new(WebFetchClient::with_backends(
            spec.clone(),
            Arc::clone(&dns) as Arc<dyn DnsResolver>,
            ssrf_transport,
        ));
        let ssrf_err = ssrf_client
            .fetch(
                "https://docs.example.com/start",
                WebExtractFormat::Markdown,
                None,
                &CancellationToken::new(),
            )
            .await
            .expect_err("metadata redirect blocked");
        assert!(matches!(ssrf_err, WebError::SsrfBlocked(_)));

        // 3) DNS rebinding returning 10.0.0.8 is blocked!
        let rebind_err = client
            .fetch(
                "https://rebind.example.com/",
                WebExtractFormat::Markdown,
                None,
                &CancellationToken::new(),
            )
            .await
            .expect_err("private DNS blocked");
        assert!(matches!(rebind_err, WebError::SsrfBlocked(_)));
    }

    #[tokio::test]
    async fn monotonic_guard_and_approval_hook_enforce_network_policy() {
        let spec = WebFetchConfigRequest::default().resolve().expect("resolve");
        let tool = WebFetchTool::new(Arc::new(WebFetchClient::new(spec)));
        let call_id = ToolCallId::generate();
        let ctx = sample_ctx(&call_id);
        let req = ToolExecutionRequest {
            call_id,
            tool_name: "web_fetch".to_owned(),
            arguments: json!({ "url": "https://docs.example.com/rust" }),
        };

        let denied_guard =
            NetworkMonotonicGuard::new(SandboxMode::WorkspaceWrite, NetworkAccess::Denied);
        assert!(matches!(
            denied_guard.check(&ctx, &req, tool.spec()).expect("check"),
            GuardDecision::Deny { .. }
        ));

        let restricted_guard =
            NetworkMonotonicGuard::new(SandboxMode::RestrictedNetwork, NetworkAccess::Allowed);
        assert!(matches!(
            restricted_guard
                .check(&ctx, &req, tool.spec())
                .expect("check"),
            GuardDecision::Deny { .. }
        ));

        let allowed_guard =
            NetworkMonotonicGuard::new(SandboxMode::WorkspaceWrite, NetworkAccess::Allowed);
        assert_eq!(
            allowed_guard.check(&ctx, &req, tool.spec()).expect("check"),
            GuardDecision::Abstain
        );

        let hook = WebFetchApprovalHook::with_auto_approved(["*.trusted.org"]);
        let ask = hook
            .before_execute(&ctx, &req, tool.spec())
            .await
            .expect("hook");
        assert!(matches!(ask, PreExecuteDecision::Ask { .. }));

        let trusted_req = ToolExecutionRequest {
            call_id: req.call_id.clone(),
            tool_name: "web_fetch".to_owned(),
            arguments: json!({ "url": "https://api.trusted.org/spec" }),
        };
        let allow = hook
            .before_execute(&ctx, &trusted_req, tool.spec())
            .await
            .expect("hook");
        assert_eq!(allow, PreExecuteDecision::Allow);
    }

    #[tokio::test]
    async fn live_loopback_http_smoke_when_permitted() {
        let require_live = std::env::var_os("HAMEO_REQUIRE_LIVE_HOST_TESTS")
            .is_some_and(|v| !v.is_empty() && v != "0");
        let probe = match TcpListener::bind("127.0.0.1:0").await {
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
        if let Err(err) = tokio::net::TcpStream::connect(probe_addr).await {
            assert!(
                !require_live,
                "HAMEO_REQUIRE_LIVE_HOST_TESTS is set, but loopback connect failed: {err}"
            );
            return;
        }
        drop(probe);

        let listener = match TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(err) => {
                assert!(
                    !require_live,
                    "HAMEO_REQUIRE_LIVE_HOST_TESTS is set, but listener bind failed: {err}"
                );
                return;
            }
        };
        let Ok(addr) = listener.local_addr() else {
            assert!(
                !require_live,
                "HAMEO_REQUIRE_LIVE_HOST_TESTS is set, but listener local_addr failed"
            );
            return;
        };

        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut reader = BufReader::new(&mut sock);
                let mut line = String::new();
                while reader.read_line(&mut line).await.is_ok() {
                    if line.trim().is_empty() {
                        break;
                    }
                    line.clear();
                }
                let body = "<html><head><title>Smoke</title></head><body><p>OK</p></body></html>";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let cfg = WebFetchConfigRequest {
            block_private_networks: false,
            ..Default::default()
        };
        let client = WebFetchClient::new(cfg.resolve().expect("resolve"));
        let fetched = client
            .fetch(
                &format!("http://{addr}/index.html"),
                WebExtractFormat::Markdown,
                None,
                &CancellationToken::new(),
            )
            .await
            .expect("loopback fetch");
        assert_eq!(fetched.status, 200);
        assert_eq!(fetched.title.as_deref(), Some("Smoke"));
        assert_eq!(fetched.content, "OK");
    }
}
