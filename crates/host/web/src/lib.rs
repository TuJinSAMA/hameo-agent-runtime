//! SSRF-hardened `web_fetch` host client, HTML content extractor, monotonic network guard,
//! and `ToolHandler` implementation for Hameo.

#![forbid(unsafe_code)]

mod client;
mod config;
mod error;
mod extract;
mod policy;
mod ssrf;
mod tool;

pub use client::DnsResolver;
pub use client::FetchedWebResponse;
pub use client::ReqwestWebTransport;
pub use client::SystemDnsResolver;
pub use client::WebFetchClient;
pub use client::WebHttpResponse;
pub use client::WebHttpTransport;
pub use config::DEFAULT_WEB_FETCH_MAX_BYTES;
pub use config::DEFAULT_WEB_FETCH_MAX_REDIRECTS;
pub use config::DEFAULT_WEB_FETCH_TIMEOUT_MS;
pub use config::DEFAULT_WEB_FETCH_USER_AGENT;
pub use config::MAX_WEB_FETCH_REDIRECTS;
pub use config::MAX_WEB_FETCH_TIMEOUT_MS;
pub use config::WebFetchConfigRequest;
pub use config::WebFetchConfigSpec;
pub use error::WebError;
pub use extract::ExtractedPage;
pub use extract::WebExtractFormat;
pub use extract::extract_html_content;
pub use policy::NetworkMonotonicGuard;
pub use policy::WebFetchApprovalHook;
pub use ssrf::is_non_public_ip;
pub use ssrf::validate_url_policy;
pub use tool::WebFetchTool;
