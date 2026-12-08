use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

/// Lifecycle state of one agent turn enforcing Verification-First completion.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum TurnState {
    Idle,
    Running,
    AwaitingReconcile,
    Verifying,
    VerifiedComplete,
    VerificationFailed,
    Interrupted,
    Failed,
}

/// Error returned on illegal [`TurnState`] transitions.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("illegal turn state transition from {from:?} to {to:?}")]
pub struct TurnTransitionError {
    pub from: TurnState,
    pub to: TurnState,
}

impl TurnState {
    /// Transitions `self` to `next` if permitted by the runtime state machine.
    ///
    /// P0 Invariant: [`TurnState::Running`] cannot transition directly to
    /// [`TurnState::VerifiedComplete`] without passing through [`TurnState::Verifying`].
    ///
    /// # Errors
    /// Returns [`TurnTransitionError`] if the transition violates the turn state machine.
    pub const fn transition_to(self, next: Self) -> Result<Self, TurnTransitionError> {
        let allowed = matches!(
            (self, next),
            (Self::Idle, Self::Running)
                | (
                    Self::Running,
                    Self::AwaitingReconcile | Self::Verifying | Self::Interrupted | Self::Failed
                )
                | (
                    Self::AwaitingReconcile,
                    Self::Running | Self::Verifying | Self::Interrupted | Self::Failed
                )
                | (
                    Self::Verifying,
                    Self::VerifiedComplete
                        | Self::VerificationFailed
                        | Self::AwaitingReconcile
                        | Self::Interrupted
                        | Self::Failed
                )
                | (Self::VerificationFailed, Self::Running | Self::Failed)
                | (
                    Self::Interrupted,
                    Self::Running | Self::AwaitingReconcile | Self::Failed
                )
        );
        if allowed {
            Ok(next)
        } else {
            Err(TurnTransitionError {
                from: self,
                to: next,
            })
        }
    }
}

/// Authoritative verdict emitted by a verifier or aggregated by a verification gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum VerificationVerdict {
    Passed,
    Failed,
    Inconclusive,
    Blocked,
}

#[cfg(test)]
mod tests {
    use super::TurnState;
    use super::TurnTransitionError;

    #[test]
    fn running_cannot_skip_verification_gate() {
        assert_eq!(
            TurnState::Running.transition_to(TurnState::VerifiedComplete),
            Err(TurnTransitionError {
                from: TurnState::Running,
                to: TurnState::VerifiedComplete,
            })
        );
    }

    #[test]
    fn valid_verification_first_path_succeeds() {
        let state = TurnState::Idle
            .transition_to(TurnState::Running)
            .expect("idle -> running")
            .transition_to(TurnState::Verifying)
            .expect("running -> verifying")
            .transition_to(TurnState::VerifiedComplete)
            .expect("verifying -> verified");
        assert_eq!(state, TurnState::VerifiedComplete);
    }
}
