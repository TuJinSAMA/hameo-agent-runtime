pub use hameo_protocol::EffectClass;
pub use hameo_protocol::EffectDeclaration;
use hameo_protocol::EffectId;
pub use hameo_protocol::EffectState;
use hameo_protocol::IdempotencyKey;
pub use hameo_protocol::ReconcileOutcome;
use hameo_protocol::ToolCallId;
use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

/// State transition error for an [`EffectRecord`].
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum EffectTransitionError {
    #[error("illegal effect transition from {from:?} to {to:?}")]
    InvalidTransition { from: EffectState, to: EffectState },

    #[error("effect declaration requires a non-empty resource_scope")]
    BlankResourceScope,

    #[error("effect declaration requires an idempotency key")]
    MissingIdempotencyKey,

    #[error("duplicate effect identifier `{0}` in ledger")]
    DuplicateEffectId(EffectId),

    #[error("unknown effect identifier `{0}` in ledger")]
    UnknownEffectId(EffectId),
}

/// Ledger entry tracking one tool call's side-effect execution and recovery status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectRecord {
    effect_id: EffectId,
    call_id: ToolCallId,
    declaration: EffectDeclaration,
    state: EffectState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    idempotency_key: Option<IdempotencyKey>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    evidence_note: Option<String>,
}

impl EffectRecord {
    /// Creates a newly prepared effect ledger record after checking declaration invariants.
    ///
    /// # Errors
    /// Returns [`EffectTransitionError`] if `resource_scope` is blank or a required
    /// `idempotency_key` is missing.
    pub fn prepare(
        effect_id: EffectId,
        call_id: ToolCallId,
        declaration: EffectDeclaration,
        idempotency_key: Option<IdempotencyKey>,
    ) -> Result<Self, EffectTransitionError> {
        if declaration.resource_scope.trim().is_empty() {
            return Err(EffectTransitionError::BlankResourceScope);
        }
        if declaration.requires_idempotency_key && idempotency_key.is_none() {
            return Err(EffectTransitionError::MissingIdempotencyKey);
        }
        Ok(Self {
            effect_id,
            call_id,
            declaration,
            state: EffectState::Prepared,
            idempotency_key,
            evidence_note: None,
        })
    }

    /// Returns the durable effect identifier.
    #[must_use]
    pub const fn effect_id(&self) -> &EffectId {
        &self.effect_id
    }

    /// Returns the model-issued tool call identifier bound to this effect.
    #[must_use]
    pub const fn call_id(&self) -> &ToolCallId {
        &self.call_id
    }

    /// Returns the static side-effect declaration.
    #[must_use]
    pub const fn declaration(&self) -> &EffectDeclaration {
        &self.declaration
    }

    /// Returns the current lifecycle state.
    #[must_use]
    pub const fn state(&self) -> EffectState {
        self.state
    }

    /// Returns the optional idempotency key associated with this effect.
    #[must_use]
    pub const fn idempotency_key(&self) -> Option<&IdempotencyKey> {
        self.idempotency_key.as_ref()
    }

    /// Returns the latest evidence note recorded during transitions, if any.
    #[must_use]
    pub fn evidence_note(&self) -> Option<&str> {
        self.evidence_note.as_deref()
    }

    /// Transitions the effect record along legal lifecycle edges.
    ///
    /// # Errors
    /// Returns [`EffectTransitionError::InvalidTransition`] if the transition is forbidden.
    pub fn transition_to(
        &mut self,
        next: EffectState,
        note: Option<String>,
    ) -> Result<(), EffectTransitionError> {
        let valid = matches!(
            (self.state, next),
            (
                EffectState::Prepared,
                EffectState::Dispatched | EffectState::Cancelled | EffectState::Failed
            ) | (
                EffectState::Dispatched,
                EffectState::Succeeded
                    | EffectState::Failed
                    | EffectState::Cancelled
                    | EffectState::UnknownOutcome
            ) | (
                EffectState::UnknownOutcome,
                EffectState::Succeeded | EffectState::Failed | EffectState::Cancelled
            )
        );
        if !valid {
            return Err(EffectTransitionError::InvalidTransition {
                from: self.state,
                to: next,
            });
        }
        self.state = next;
        if let Some(evidence) = note {
            self.evidence_note = Some(evidence);
        }
        Ok(())
    }

    /// Returns whether automatic retry is permitted without prior reconciliation.
    ///
    /// P0 Invariant: an in-flight [`EffectState::Dispatched`] effect is never
    /// auto-retried, and a [`EffectClass::NonIdempotentExternal`] effect in
    /// [`EffectState::UnknownOutcome`] or [`EffectState::Dispatched`] must NEVER
    /// be automatically retried.
    #[must_use]
    pub const fn allows_automatic_retry(&self) -> bool {
        match self.declaration.effect_class {
            EffectClass::ReadOnly => matches!(
                self.state,
                EffectState::Prepared
                    | EffectState::Failed
                    | EffectState::Cancelled
                    | EffectState::UnknownOutcome
            ),
            EffectClass::IdempotentWrite => {
                matches!(self.state, EffectState::Prepared)
                    || (self.idempotency_key.is_some()
                        && matches!(
                            self.state,
                            EffectState::Failed
                                | EffectState::Cancelled
                                | EffectState::UnknownOutcome
                        ))
            }
            EffectClass::NonIdempotentExternal => matches!(self.state, EffectState::Prepared),
        }
    }
}

#[cfg(test)]
mod tests {
    use hameo_protocol::EffectId;
    use hameo_protocol::IdempotencyKey;
    use hameo_protocol::ToolCallId;

    use super::EffectClass;
    use super::EffectDeclaration;
    use super::EffectRecord;
    use super::EffectState;
    use super::EffectTransitionError;

    #[test]
    fn non_idempotent_unknown_outcome_forbids_automatic_retry() {
        let decl = EffectDeclaration {
            effect_class: EffectClass::NonIdempotentExternal,
            resource_scope: "external:payment".to_owned(),
            requires_idempotency_key: true,
        };
        let key = IdempotencyKey::generate();
        let mut record = EffectRecord::prepare(
            EffectId::generate(),
            ToolCallId::generate(),
            decl,
            Some(key),
        )
        .expect("prepare effect");

        record
            .transition_to(EffectState::Dispatched, None)
            .expect("dispatch");
        assert!(!record.allows_automatic_retry());

        record
            .transition_to(EffectState::UnknownOutcome, Some("timeout".to_owned()))
            .expect("unknown outcome");

        assert!(!record.allows_automatic_retry());
        assert!(!record.state().is_settled());
    }

    #[test]
    fn dispatched_forbids_automatic_retry_across_all_classes() {
        for class in [
            EffectClass::ReadOnly,
            EffectClass::IdempotentWrite,
            EffectClass::NonIdempotentExternal,
        ] {
            let decl = EffectDeclaration {
                effect_class: class,
                resource_scope: "scope".to_owned(),
                requires_idempotency_key: false,
            };
            let mut record = EffectRecord::prepare(
                EffectId::generate(),
                ToolCallId::generate(),
                decl,
                Some(IdempotencyKey::generate()),
            )
            .expect("prepare");
            record
                .transition_to(EffectState::Dispatched, None)
                .expect("dispatch");
            assert!(
                !record.allows_automatic_retry(),
                "dispatched effect must forbid automatic retry for {class:?}"
            );
        }
    }

    #[test]
    fn rejects_invalid_effect_transitions() {
        let decl = EffectDeclaration {
            effect_class: EffectClass::ReadOnly,
            resource_scope: "fs:read".to_owned(),
            requires_idempotency_key: false,
        };
        let mut record =
            EffectRecord::prepare(EffectId::generate(), ToolCallId::generate(), decl, None)
                .expect("prepare");
        assert_eq!(
            record.transition_to(EffectState::Succeeded, None),
            Err(EffectTransitionError::InvalidTransition {
                from: EffectState::Prepared,
                to: EffectState::Succeeded,
            })
        );
    }
}
