use serde::Deserialize;
use serde::Serialize;

use super::approval::WireApprovalMode;
use super::events::WireTokenUsage;
use crate::EffectDeclaration;
use crate::EffectId;
use crate::EffectState;
use crate::EventSeq;
use crate::SessionId;
use crate::ToolCallId;
use crate::TurnId;
use crate::TurnState;

/// Summary metadata describing a persisted session in `session/list` and `session/load`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WireSessionSummary {
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub event_count: u64,
    pub turn_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn_state: Option<TurnState>,
    #[serde(default)]
    pub usage: WireTokenUsage,
}

/// Summary of an unsettled effect returned when loading a paused or crashed session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WireUnsettledEffectSummary {
    pub turn_id: TurnId,
    pub effect_id: EffectId,
    pub call_id: ToolCallId,
    pub tool_name: String,
    pub state: EffectState,
    pub declaration: EffectDeclaration,
}

/// Parameters for `session/create`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SessionCreateParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<WireApprovalMode>,
}

/// Result returned by `session/create`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SessionCreateResult {
    pub session_id: SessionId,
    pub created_at_ms: u64,
    pub approval_mode: WireApprovalMode,
}

/// Parameters for `session/list`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SessionListParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// Result returned by `session/list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SessionListResult {
    pub sessions: Vec<WireSessionSummary>,
}

/// Parameters for `session/load`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SessionLoadParams {
    pub session_id: SessionId,
    /// Optional inclusive sequence number from which persisted `session/event`
    /// notifications are replayed before returning the load response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_seq: Option<EventSeq>,
}

/// Result returned by `session/load`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SessionLoadResult {
    pub session: WireSessionSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_seq: Option<EventSeq>,
    pub replayed_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_turn_id: Option<TurnId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsettled_effects: Vec<WireUnsettledEffectSummary>,
}
