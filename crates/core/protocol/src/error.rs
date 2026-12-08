use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

/// Stable machine-readable error codes exposed across crate and RPC boundaries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ErrorCode {
    InvalidInput,
    NotInitialized,
    UnsupportedProtocolVersion,
    PolicyDenied,
    ApprovalRequired,
    NotFound,
    Conflict,
    SessionLocked,
    Timeout,
    UnknownEffectOutcome,
    VerificationFailed,
    InvalidStateTransition,
    StorageFailure,
    ProviderFailure,
    Cancelled,
    Internal,
}

/// Recovery and policy classification used by callers and retry policies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum FailureKind {
    InvalidInput,
    PolicyDenied,
    Retryable,
    NonRetryable,
    UnknownOutcome,
    VerificationFailed,
    StateTransitionViolation,
    Cancelled,
}

/// Top-level protocol error produced at public API and RPC serialization boundaries.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ProtocolError {
    #[error("invalid {kind}: {reason}")]
    InvalidIdentifier { kind: &'static str, reason: String },

    #[error("session sequence counter overflowed u64::MAX")]
    SequenceOverflow,

    #[error("invalid request: {message}")]
    InvalidRequest { message: String },

    #[error("boundary failure [{code:?}]: {message}")]
    Boundary {
        code: ErrorCode,
        kind: FailureKind,
        message: String,
    },
}

impl ProtocolError {
    /// Returns the stable machine-readable error code.
    #[must_use]
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::InvalidIdentifier { .. } | Self::InvalidRequest { .. } => ErrorCode::InvalidInput,
            Self::SequenceOverflow => ErrorCode::Conflict,
            Self::Boundary { code, .. } => *code,
        }
    }

    /// Returns the failure classification for recovery decisions.
    #[must_use]
    pub const fn kind(&self) -> FailureKind {
        match self {
            Self::InvalidIdentifier { .. } | Self::InvalidRequest { .. } => {
                FailureKind::InvalidInput
            }
            Self::SequenceOverflow => FailureKind::StateTransitionViolation,
            Self::Boundary { kind, .. } => *kind,
        }
    }
}
