use serde::Deserialize;
use serde::Serialize;

use crate::EffectDeclaration;
use crate::SessionId;
use crate::StepId;
use crate::ToolCallId;
use crate::TurnId;

/// Approval enforcement mode governing tool execution within a session or turn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WireApprovalMode {
    ReadOnly,
    #[default]
    Ask,
    AutoEdit,
    FullAuto,
}

/// Narrowed authorization scope for [`WireApprovalDecision::AllowScope`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WireApprovalScope {
    pub tool_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_prefix: Option<String>,
}

/// Client decision returned for an `approval/request` server request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum WireApprovalDecision {
    AllowOnce,
    AllowSession,
    AllowScope {
        scope: WireApprovalScope,
    },
    Deny {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

/// Audit provenance explaining how an approval checkpoint was resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum WireApprovalDecisionSource {
    PolicyAuto,
    ClientResponse,
    CachedGrant,
    FailClosedNoApprover,
    FailClosedTimeout,
    FailClosedDisconnect,
    FailClosedError,
}

/// Parameters sent by the server in an `approval/request` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ApprovalRequestParams {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub step_id: StepId,
    pub call_id: ToolCallId,
    pub tool_name: String,
    pub summary: String,
    pub effect: EffectDeclaration,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_scope: Option<WireApprovalScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// Result expected from the client in response to `approval/request`.
pub type ApprovalRequestResult = WireApprovalDecision;

/// Parameters sent by the server in an `input/request` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct InputRequestParams {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_id: Option<StepId>,
    pub request_id: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
    #[serde(default)]
    pub sensitive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// Result expected from the client in response to `input/request`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum InputRequestResult {
    Submitted {
        value: String,
    },
    Cancelled {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}
