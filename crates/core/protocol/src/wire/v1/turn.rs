use serde::Deserialize;
use serde::Serialize;

use super::approval::WireApprovalMode;
use super::events::WireContentPart;
use crate::EffectId;
use crate::EffectState;
use crate::ReconcileOutcome;
use crate::SessionId;
use crate::ToolCallId;
use crate::TurnId;

/// Optional per-turn model override supplied by a client.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WireModelOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

/// Parameters for `turn/start`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TurnStartParams {
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    pub input: Vec<WireContentPart>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<WireApprovalMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<WireModelOverride>,
}

/// Immediate acknowledgment returned by `turn/start`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TurnStartResult {
    pub session_id: SessionId,
    pub turn_id: TurnId,
}

/// Parameters for `turn/interrupt`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TurnInterruptParams {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Result returned by `turn/interrupt`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TurnInterruptResult {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub accepted: bool,
}

/// Parameters for `turn/steer`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TurnSteerParams {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub input: Vec<WireContentPart>,
}

/// Result returned by `turn/steer`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TurnSteerResult {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub accepted: bool,
}

/// Per-effect outcome produced by `turn/reconcile`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WireReconcileItem {
    pub effect_id: EffectId,
    pub call_id: ToolCallId,
    pub outcome: ReconcileOutcome,
    pub resulting_state: EffectState,
}

/// Parameters for `turn/reconcile`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TurnReconcileParams {
    pub session_id: SessionId,
    pub turn_id: TurnId,
}

/// Result returned by `turn/reconcile`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TurnReconcileResult {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub items: Vec<WireReconcileItem>,
    pub all_settled: bool,
}

/// Parameters for `effect/resolve`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct EffectResolveParams {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub effect_id: EffectId,
    pub outcome: ReconcileOutcome,
}

/// Result returned by `effect/resolve`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct EffectResolveResult {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub effect_id: EffectId,
    pub resulting_state: EffectState,
    pub all_settled: bool,
}

/// Parameters for `turn/resume`, explicitly resuming a turn after reconciliation settles all effects.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TurnResumeParams {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_mode: Option<WireApprovalMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<WireModelOverride>,
}

/// Immediate acknowledgment returned by `turn/resume`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TurnResumeResult {
    pub session_id: SessionId,
    pub turn_id: TurnId,
}
