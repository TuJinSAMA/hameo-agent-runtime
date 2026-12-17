use serde::Deserialize;
use serde::Serialize;

/// Approval enforcement mode governing tool execution within a session or turn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    /// Permits `ReadOnly` tools and automatically denies mutating/external tools without prompting.
    ReadOnly,
    /// Permits `ReadOnly` tools and prompts for `IdempotentWrite` and `NonIdempotentExternal` tools.
    #[default]
    Ask,
    /// Permits `ReadOnly` and workspace-scoped `IdempotentWrite` tools; prompts for external/out-of-workspace effects.
    AutoEdit,
    /// Automatically approves tool calls at the approval layer while still enforcing monotonic guards and OS sandbox.
    FullAuto,
}

/// Narrowed authorization scope for [`ApprovalDecision::AllowScope`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ApprovalScope {
    pub tool_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_prefix: Option<String>,
}

/// Outcome returned by an approval checkpoint or cached in memory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum ApprovalDecision {
    /// Permits this single tool invocation only.
    AllowOnce,
    /// Permits matching interactive approval prompts for the remainder of the in-memory session.
    AllowSession,
    /// Permits subsequent invocations within the specified [`ApprovalScope`] in memory.
    AllowScope { scope: ApprovalScope },
    /// Denies the tool invocation with an optional reason.
    Deny {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

impl ApprovalDecision {
    /// Constructs a [`ApprovalDecision::Deny`] carrying an explicit reason.
    #[must_use]
    pub fn deny(reason: impl Into<String>) -> Self {
        Self::Deny {
            reason: Some(reason.into()),
        }
    }

    /// Returns `true` when the decision allows execution to proceed.
    #[must_use]
    pub const fn is_allowed(&self) -> bool {
        !matches!(self, Self::Deny { .. })
    }
}

/// Audit provenance explaining how an approval checkpoint was resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecisionSource {
    /// Automatically allowed or denied by the active [`ApprovalMode`] policy.
    PolicyAuto,
    /// Explicitly decided by an interactive approval provider or client.
    ClientResponse,
    /// Satisfied by an in-memory session or scoped grant cache.
    CachedGrant,
    /// Failed closed because no approval provider was configured.
    FailClosedNoApprover,
    /// Failed closed because the approval request timed out.
    FailClosedTimeout,
    /// Failed closed because the client/approver disconnected.
    FailClosedDisconnect,
    /// Failed closed because the approval provider returned an error or invalid scope.
    FailClosedError,
}

#[cfg(test)]
mod tests {
    use super::ApprovalDecision;
    use super::ApprovalDecisionSource;
    use super::ApprovalMode;
    use super::ApprovalScope;

    #[test]
    fn roundtrips_approval_modes_decisions_scopes_and_sources() {
        for mode in [
            ApprovalMode::ReadOnly,
            ApprovalMode::Ask,
            ApprovalMode::AutoEdit,
            ApprovalMode::FullAuto,
        ] {
            let encoded = serde_json::to_string(&mode).expect("serialize mode");
            let decoded: ApprovalMode = serde_json::from_str(&encoded).expect("deserialize mode");
            assert_eq!(decoded, mode);
        }

        let scope = ApprovalScope {
            tool_name: "write_file".to_owned(),
            path_prefix: Some("src/".to_owned()),
            command_prefix: None,
        };
        let cases = [
            (ApprovalDecision::AllowOnce, "\"decision\":\"allow_once\""),
            (
                ApprovalDecision::AllowSession,
                "\"decision\":\"allow_session\"",
            ),
            (
                ApprovalDecision::AllowScope { scope },
                "\"decision\":\"allow_scope\"",
            ),
            (
                ApprovalDecision::deny("operator declined"),
                "\"decision\":\"deny\"",
            ),
            (
                ApprovalDecision::Deny { reason: None },
                "\"decision\":\"deny\"",
            ),
        ];

        for (decision, expected_tag) in cases {
            let encoded = serde_json::to_string(&decision).expect("serialize decision");
            assert!(
                encoded.contains(expected_tag),
                "missing tag `{expected_tag}` in `{encoded}`"
            );
            let decoded: ApprovalDecision =
                serde_json::from_str(&encoded).expect("deserialize decision");
            assert_eq!(decoded, decision);
            assert_eq!(
                decoded.is_allowed(),
                !matches!(decoded, ApprovalDecision::Deny { .. })
            );
        }

        let cmd_scope = ApprovalScope {
            tool_name: "run_command".to_owned(),
            path_prefix: None,
            command_prefix: Some("cargo test".to_owned()),
        };
        let encoded_scope = serde_json::to_string(&cmd_scope).expect("serialize scope");
        let decoded_scope: ApprovalScope =
            serde_json::from_str(&encoded_scope).expect("deserialize scope");
        assert_eq!(decoded_scope, cmd_scope);

        for source in [
            ApprovalDecisionSource::PolicyAuto,
            ApprovalDecisionSource::ClientResponse,
            ApprovalDecisionSource::CachedGrant,
            ApprovalDecisionSource::FailClosedNoApprover,
            ApprovalDecisionSource::FailClosedTimeout,
            ApprovalDecisionSource::FailClosedDisconnect,
            ApprovalDecisionSource::FailClosedError,
        ] {
            let encoded = serde_json::to_string(&source).expect("serialize source");
            let decoded: ApprovalDecisionSource =
                serde_json::from_str(&encoded).expect("deserialize source");
            assert_eq!(decoded, source);
        }
    }
}
