use hameo_protocol::EffectClass;
use hameo_protocol::ErrorCode;
use hameo_protocol::FailureKind;
use hameo_protocol::ProtocolError;
use hameo_tools::CapabilityError;
use hameo_tools::ToolError;
use serde_json::Value;
use thiserror::Error;

/// Structured errors returned by the host MCP client and adapter layer.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum McpError {
    #[error("invalid MCP configuration: {0}")]
    InvalidConfig(String),

    #[error("MCP protocol violation: {0}")]
    Protocol(String),

    #[error("MCP JSON-RPC error ({code}): {message}")]
    Rpc {
        code: i64,
        message: String,
        data: Option<Value>,
    },

    #[error("MCP transport error: {0}")]
    Transport(String),

    #[error("MCP transport closed after request dispatch: {0}")]
    TransportClosedAfterSend(String),

    #[error("MCP request timed out")]
    Timeout,

    #[error("MCP request cancelled")]
    Cancelled,

    #[error("MCP server exposed more than the configured limit of {limit} tools")]
    TooManyTools { limit: usize },

    #[error("MCP response exceeded maximum size of {max_bytes} bytes")]
    ResponseTooLarge { max_bytes: usize },

    #[error(transparent)]
    Capability(#[from] CapabilityError),
}

impl From<McpError> for ProtocolError {
    fn from(err: McpError) -> Self {
        match err {
            McpError::InvalidConfig(_) => Self::Boundary {
                code: ErrorCode::InvalidInput,
                kind: FailureKind::InvalidInput,
                message: err.to_string(),
            },
            McpError::Timeout | McpError::TransportClosedAfterSend(_) => Self::Boundary {
                code: ErrorCode::UnknownEffectOutcome,
                kind: FailureKind::UnknownOutcome,
                message: err.to_string(),
            },
            McpError::Cancelled => Self::Boundary {
                code: ErrorCode::Cancelled,
                kind: FailureKind::Cancelled,
                message: err.to_string(),
            },
            McpError::Capability(cap) => cap.into(),
            McpError::Protocol(_)
            | McpError::Rpc { .. }
            | McpError::Transport(_)
            | McpError::TooManyTools { .. }
            | McpError::ResponseTooLarge { .. } => Self::Boundary {
                code: ErrorCode::Internal,
                kind: FailureKind::NonRetryable,
                message: err.to_string(),
            },
        }
    }
}

/// Maps an [`McpError`] produced while invoking a remote tool to [`ToolError`].
///
/// Indeterminate transport failures (`Timeout` or `TransportClosedAfterSend`) on
/// [`EffectClass::NonIdempotentExternal`] tools escalate strictly to [`ToolError::UnknownOutcome`]
/// so `VerificationGate` blocks completion until reconciled.
#[must_use]
pub fn map_mcp_error_to_tool_error(err: McpError, effect_class: EffectClass) -> ToolError {
    match err {
        McpError::Cancelled => ToolError::Cancelled,
        McpError::Timeout => {
            if effect_class == EffectClass::NonIdempotentExternal {
                ToolError::UnknownOutcome(
                    "MCP non-idempotent external tool timed out after dispatch".to_owned(),
                )
            } else {
                ToolError::Capability(CapabilityError::Timeout)
            }
        }
        McpError::TransportClosedAfterSend(detail) => {
            if effect_class == EffectClass::NonIdempotentExternal {
                ToolError::UnknownOutcome(format!(
                    "MCP non-idempotent external tool lost connection after dispatch: {detail}"
                ))
            } else {
                ToolError::Execution(format!("MCP transport closed after send: {detail}"))
            }
        }
        McpError::Capability(cap) => ToolError::Capability(cap),
        other => ToolError::Execution(other.to_string()),
    }
}
