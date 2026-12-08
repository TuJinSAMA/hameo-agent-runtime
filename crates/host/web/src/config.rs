use std::collections::BTreeMap;
use std::fmt;

use crate::error::WebError;

/// Default maximum HTTP response body size read by `web_fetch` (1 MiB).
pub const DEFAULT_WEB_FETCH_MAX_BYTES: usize = 1024 * 1024;

/// Default total request timeout across redirects and streaming (15 seconds).
pub const DEFAULT_WEB_FETCH_TIMEOUT_MS: u64 = 15_000;

/// Hard upper bound on `web_fetch` request timeout (60 seconds).
pub const MAX_WEB_FETCH_TIMEOUT_MS: u64 = 60_000;

/// Default maximum HTTP redirects followed per `web_fetch` call.
pub const DEFAULT_WEB_FETCH_MAX_REDIRECTS: usize = 5;

/// Hard upper bound on HTTP redirects followed per `web_fetch` call.
pub const MAX_WEB_FETCH_REDIRECTS: usize = 10;

/// Default User-Agent header sent on outbound `web_fetch` requests.
pub const DEFAULT_WEB_FETCH_USER_AGENT: &str = "hameo-agent-runtime/0.1";

/// Unvalidated configuration proposal for [`crate::WebFetchClient`] resolved into [`WebFetchConfigSpec`].
#[derive(Clone)]
pub struct WebFetchConfigRequest {
    pub allowed_schemes: Vec<String>,
    pub block_private_networks: bool,
    pub allowed_domains: Vec<String>,
    pub blocked_domains: Vec<String>,
    pub max_response_bytes: Option<usize>,
    pub timeout_ms: Option<u64>,
    pub max_redirects: Option<usize>,
    pub user_agent: Option<String>,
    pub default_headers: BTreeMap<String, String>,
}

impl Default for WebFetchConfigRequest {
    fn default() -> Self {
        Self {
            allowed_schemes: vec!["http".to_owned(), "https".to_owned()],
            block_private_networks: true,
            allowed_domains: Vec::new(),
            blocked_domains: Vec::new(),
            max_response_bytes: None,
            timeout_ms: None,
            max_redirects: None,
            user_agent: None,
            default_headers: BTreeMap::new(),
        }
    }
}

impl fmt::Debug for WebFetchConfigRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers: BTreeMap<&str, &str> = self
            .default_headers
            .keys()
            .map(|k| (k.as_str(), "[REDACTED]"))
            .collect();
        f.debug_struct("WebFetchConfigRequest")
            .field("allowed_schemes", &self.allowed_schemes)
            .field("block_private_networks", &self.block_private_networks)
            .field("allowed_domains", &self.allowed_domains)
            .field("blocked_domains", &self.blocked_domains)
            .field("max_response_bytes", &self.max_response_bytes)
            .field("timeout_ms", &self.timeout_ms)
            .field("max_redirects", &self.max_redirects)
            .field("user_agent", &self.user_agent)
            .field("default_headers", &redacted_headers)
            .finish()
    }
}

/// Validated, explicitly materialized `web_fetch` configuration.
#[derive(Clone)]
pub struct WebFetchConfigSpec {
    pub allowed_schemes: Vec<String>,
    pub block_private_networks: bool,
    pub allowed_domains: Vec<String>,
    pub blocked_domains: Vec<String>,
    pub max_response_bytes: usize,
    pub timeout_ms: u64,
    pub max_redirects: usize,
    pub user_agent: String,
    pub default_headers: BTreeMap<String, String>,
}

impl fmt::Debug for WebFetchConfigSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers: BTreeMap<&str, &str> = self
            .default_headers
            .keys()
            .map(|k| (k.as_str(), "[REDACTED]"))
            .collect();
        f.debug_struct("WebFetchConfigSpec")
            .field("allowed_schemes", &self.allowed_schemes)
            .field("block_private_networks", &self.block_private_networks)
            .field("allowed_domains", &self.allowed_domains)
            .field("blocked_domains", &self.blocked_domains)
            .field("max_response_bytes", &self.max_response_bytes)
            .field("timeout_ms", &self.timeout_ms)
            .field("max_redirects", &self.max_redirects)
            .field("user_agent", &self.user_agent)
            .field("default_headers", &redacted_headers)
            .finish()
    }
}

impl WebFetchConfigRequest {
    /// Validates schemes, domain filters, timeouts, and header bounds into [`WebFetchConfigSpec`].
    ///
    /// # Errors
    /// Returns [`WebError::InvalidConfig`] when any bound or allowed scheme is invalid.
    pub fn resolve(self) -> Result<WebFetchConfigSpec, WebError> {
        if self.allowed_schemes.is_empty() {
            return Err(WebError::InvalidConfig(
                "allowed_schemes must include at least one of http or https".to_owned(),
            ));
        }
        let mut allowed_schemes = Vec::with_capacity(self.allowed_schemes.len());
        for raw in self.allowed_schemes {
            let lower = raw.trim().to_ascii_lowercase();
            if lower != "http" && lower != "https" {
                return Err(WebError::InvalidConfig(format!(
                    "unsupported scheme `{raw}` (only http and https are allowed)"
                )));
            }
            if !allowed_schemes.contains(&lower) {
                allowed_schemes.push(lower);
            }
        }

        let allowed_domains = normalize_domain_list(self.allowed_domains, "allowed_domains")?;
        let blocked_domains = normalize_domain_list(self.blocked_domains, "blocked_domains")?;

        let max_response_bytes = self
            .max_response_bytes
            .unwrap_or(DEFAULT_WEB_FETCH_MAX_BYTES);
        if max_response_bytes == 0 {
            return Err(WebError::InvalidConfig(
                "max_response_bytes must be greater than zero".to_owned(),
            ));
        }

        let timeout_ms = self.timeout_ms.unwrap_or(DEFAULT_WEB_FETCH_TIMEOUT_MS);
        if timeout_ms == 0 || timeout_ms > MAX_WEB_FETCH_TIMEOUT_MS {
            return Err(WebError::InvalidConfig(format!(
                "timeout_ms ({timeout_ms}) must be within 1..={MAX_WEB_FETCH_TIMEOUT_MS}"
            )));
        }

        let max_redirects = self
            .max_redirects
            .unwrap_or(DEFAULT_WEB_FETCH_MAX_REDIRECTS);
        if max_redirects > MAX_WEB_FETCH_REDIRECTS {
            return Err(WebError::InvalidConfig(format!(
                "max_redirects ({max_redirects}) must be <= {MAX_WEB_FETCH_REDIRECTS}"
            )));
        }

        let user_agent = match self.user_agent {
            Some(ua) => {
                let trimmed = ua.trim();
                if trimmed.is_empty() {
                    return Err(WebError::InvalidConfig(
                        "user_agent must not be blank".to_owned(),
                    ));
                }
                trimmed.to_owned()
            }
            None => DEFAULT_WEB_FETCH_USER_AGENT.to_owned(),
        };

        Ok(WebFetchConfigSpec {
            allowed_schemes,
            block_private_networks: self.block_private_networks,
            allowed_domains,
            blocked_domains,
            max_response_bytes,
            timeout_ms,
            max_redirects,
            user_agent,
            default_headers: self.default_headers,
        })
    }
}

fn normalize_domain_list(raw: Vec<String>, label: &str) -> Result<Vec<String>, WebError> {
    let mut normalized = Vec::with_capacity(raw.len());
    for entry in raw {
        let trimmed = entry.trim().trim_end_matches('.').to_ascii_lowercase();
        if trimmed.is_empty() || trimmed == "*." {
            return Err(WebError::InvalidConfig(format!(
                "{label} contains an empty domain entry `{entry}`"
            )));
        }
        if trimmed.contains('/') || trimmed.contains(':') {
            return Err(WebError::InvalidConfig(format!(
                "{label} entry `{entry}` must be a hostname or wildcard like `*.example.com`"
            )));
        }
        if !normalized.contains(&trimmed) {
            normalized.push(trimmed);
        }
    }
    Ok(normalized)
}
