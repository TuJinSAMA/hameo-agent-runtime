use serde::Deserialize;
use serde::Serialize;

/// Side-effect classification declared by every tool before invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum EffectClass {
    ReadOnly,
    IdempotentWrite,
    NonIdempotentExternal,
}

/// Static side-effect declaration attached to a tool definition.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct EffectDeclaration {
    pub effect_class: EffectClass,
    pub resource_scope: String,
    pub requires_idempotency_key: bool,
}

impl EffectDeclaration {
    /// Returns `true` when invocations of this tool are safe to run concurrently
    /// with other read-only operations.
    #[must_use]
    pub const fn is_concurrency_safe(&self) -> bool {
        matches!(self.effect_class, EffectClass::ReadOnly)
    }
}

/// Durable lifecycle states of an effect ledger record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum EffectState {
    Prepared,
    Dispatched,
    Succeeded,
    Failed,
    Cancelled,
    UnknownOutcome,
}

impl EffectState {
    /// Returns `true` when the effect has settled into a known final state.
    #[must_use]
    pub const fn is_settled(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}

/// Result returned when reconciling an effect after timeout or crash recovery.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReconcileOutcome {
    ConfirmedSucceeded { summary: String },
    ConfirmedNotApplied { reason: String },
    RequiresManualReview { evidence: String },
}
