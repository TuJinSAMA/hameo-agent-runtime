pub use hameo_protocol::ApprovalDecision;
pub use hameo_protocol::ApprovalDecisionSource;
pub use hameo_protocol::ApprovalMode;
pub use hameo_protocol::ApprovalScope;
use hameo_protocol::BoxFuture;
use hameo_protocol::ErrorCode;
use hameo_protocol::FailureKind;
use hameo_protocol::ProtocolError;
use hameo_protocol::SessionId;
use hameo_protocol::StepId;
use hameo_protocol::ToolCallId;
use hameo_protocol::TurnId;
use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

use crate::effect::EffectDeclaration;

/// Error returned by environment-abstracted capability providers.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum CapabilityError {
    #[error("permission denied: {0}")]
    PermissionDenied(String),

    #[error("resource not found: {0}")]
    NotFound(String),

    #[error("invalid path: {0}")]
    InvalidPath(String),

    #[error("execution timed out")]
    Timeout,

    #[error("capability peer disconnected: {0}")]
    Disconnected(String),

    #[error("capability execution failed: {0}")]
    ExecutionFailed(String),
}

impl From<CapabilityError> for ProtocolError {
    fn from(err: CapabilityError) -> Self {
        match err {
            CapabilityError::PermissionDenied(_) => Self::Boundary {
                code: ErrorCode::PolicyDenied,
                kind: FailureKind::PolicyDenied,
                message: err.to_string(),
            },
            CapabilityError::NotFound(_) => Self::Boundary {
                code: ErrorCode::NotFound,
                kind: FailureKind::InvalidInput,
                message: err.to_string(),
            },
            CapabilityError::InvalidPath(_) => Self::Boundary {
                code: ErrorCode::InvalidInput,
                kind: FailureKind::InvalidInput,
                message: err.to_string(),
            },
            CapabilityError::Timeout => Self::Boundary {
                code: ErrorCode::Timeout,
                kind: FailureKind::UnknownOutcome,
                message: err.to_string(),
            },
            CapabilityError::Disconnected(_) => Self::Boundary {
                code: ErrorCode::Cancelled,
                kind: FailureKind::Cancelled,
                message: err.to_string(),
            },
            CapabilityError::ExecutionFailed(_) => Self::Boundary {
                code: ErrorCode::Internal,
                kind: FailureKind::NonRetryable,
                message: err.to_string(),
            },
        }
    }
}

/// Process launch specification submitted to a host process executor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessSpec {
    pub program: String,
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub timeout_ms: u64,
}

/// Operating confinement mode enforced by a [`SandboxPolicy`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    ReadOnly,
    WorkspaceWrite,
    RestrictedNetwork,
    Unrestricted,
}

/// Environment-agnostic sandbox enforcement seam.
pub trait SandboxPolicy: Send + Sync {
    /// Returns the active confinement mode.
    fn mode(&self) -> SandboxMode;

    /// Verifies whether `path` may be accessed for read (`write = false`) or write (`write = true`).
    ///
    /// # Errors
    /// Returns [`CapabilityError::PermissionDenied`] when access violates sandbox boundaries.
    fn permits_path(&self, path: &str, write: bool) -> Result<(), CapabilityError>;
}

/// Human or host approval prompt generated during tool pipeline evaluation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub step_id: StepId,
    pub call_id: ToolCallId,
    pub tool_name: String,
    pub summary: String,
    pub effect: EffectDeclaration,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_scope: Option<ApprovalScope>,
}

/// Host-implemented approval checkpoint seam.
pub trait ApprovalProvider: Send + Sync {
    /// Requests a decision for a pending tool invocation.
    ///
    /// # Errors
    /// Returns [`CapabilityError`] when no approver is reachable, times out, or disconnects;
    /// callers must fail closed.
    fn request_approval<'a>(
        &'a self,
        req: &'a ApprovalRequest,
    ) -> BoxFuture<'a, Result<ApprovalDecision, CapabilityError>>;
}
