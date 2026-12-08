use std::collections::BTreeSet;

use hameo_host_local::NetworkAccess;
use hameo_host_local::effective_network_access;
use hameo_protocol::BoxFuture;
use hameo_tools::GuardDecision;
use hameo_tools::MonotonicGuard;
use hameo_tools::PreExecuteDecision;
use hameo_tools::PreExecuteHook;
use hameo_tools::SandboxMode;
use hameo_tools::ToolCallContext;
use hameo_tools::ToolError;
use hameo_tools::ToolExecutionRequest;
use hameo_tools::ToolSpec;
use url::Url;

/// Non-bypassable guard blocking `network:*` tools whenever [`effective_network_access`] is
/// [`NetworkAccess::Denied`].
#[derive(Clone, Copy, Debug)]
pub struct NetworkMonotonicGuard {
    sandbox_mode: SandboxMode,
    network_access: NetworkAccess,
}

impl NetworkMonotonicGuard {
    /// Creates a monotonic network guard from `sandbox_mode` and requested `network_access`.
    #[must_use]
    pub const fn new(sandbox_mode: SandboxMode, network_access: NetworkAccess) -> Self {
        Self {
            sandbox_mode,
            network_access,
        }
    }
}

impl MonotonicGuard for NetworkMonotonicGuard {
    fn check(
        &self,
        _ctx: &ToolCallContext,
        request: &ToolExecutionRequest,
        spec: &ToolSpec,
    ) -> Result<GuardDecision, ToolError> {
        if spec.effect.resource_scope.starts_with("network:")
            && effective_network_access(self.sandbox_mode, self.network_access)
                == NetworkAccess::Denied
        {
            return Ok(GuardDecision::Deny {
                reason: format!(
                    "network access is denied under sandbox mode {:?}; blocking `{}`",
                    self.sandbox_mode, request.tool_name
                ),
            });
        }
        Ok(GuardDecision::Abstain)
    }
}

/// Optional pre-execution hook requesting interactive approval for `web_fetch` calls whose host
/// is not listed in `auto_approved_domains`.
#[derive(Clone, Debug, Default)]
pub struct WebFetchApprovalHook {
    auto_approved_domains: BTreeSet<String>,
}

impl WebFetchApprovalHook {
    /// Creates an approval hook requiring confirmation for all `web_fetch` calls.
    #[must_use]
    pub fn require_all() -> Self {
        Self::default()
    }

    /// Creates an approval hook bypassing prompts solely for exact or `*.domain` matches.
    #[must_use]
    pub fn with_auto_approved<I, S>(domains: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let normalized = domains
            .into_iter()
            .map(|d| d.into().trim().trim_end_matches('.').to_ascii_lowercase())
            .filter(|d| !d.is_empty())
            .collect();
        Self {
            auto_approved_domains: normalized,
        }
    }

    fn is_auto_approved(&self, url: &str) -> bool {
        let Ok(parsed) = Url::parse(url.trim()) else {
            return false;
        };
        let Some(host) = parsed.host_str() else {
            return false;
        };
        let norm = host
            .trim_matches(['[', ']'])
            .trim_end_matches('.')
            .to_ascii_lowercase();
        self.auto_approved_domains.iter().any(|pat| {
            if let Some(suffix) = pat.strip_prefix("*.") {
                norm.len() > suffix.len()
                    && norm.ends_with(suffix)
                    && norm.as_bytes()[norm.len() - suffix.len() - 1] == b'.'
            } else {
                norm == *pat
            }
        })
    }
}

impl PreExecuteHook for WebFetchApprovalHook {
    fn before_execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        spec: &'a ToolSpec,
    ) -> BoxFuture<'a, Result<PreExecuteDecision, ToolError>> {
        let decision = if spec.effect.resource_scope.starts_with("network:") {
            let url = request
                .arguments
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("<unspecified>");
            if self.is_auto_approved(url) {
                PreExecuteDecision::Allow
            } else {
                PreExecuteDecision::Ask {
                    prompt: format!(
                        "approve external web fetch `{}` to `{url}`",
                        request.tool_name
                    ),
                }
            }
        } else {
            PreExecuteDecision::Allow
        };
        Box::pin(std::future::ready(Ok(decision)))
    }
}
