use hameo_protocol::ErrorCode;
use hameo_protocol::FailureKind;
use hameo_protocol::ProtocolError;
use hameo_tools::CapabilityError;
use hameo_tools::ToolError;
use thiserror::Error;

/// Structured errors surfaced by [`crate::WebFetchClient`] and [`crate::WebFetchTool`].
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum WebError {
    #[error("invalid web_fetch configuration: {0}")]
    InvalidConfig(String),

    #[error("invalid URL: {0}")]
    InvalidUrl(String),

    #[error("web fetch denied by policy: {0}")]
    PolicyDenied(String),

    #[error("web fetch blocked SSRF target: {0}")]
    SsrfBlocked(String),

    #[error("web fetch exceeded redirect limit ({max_redirects})")]
    TooManyRedirects { max_redirects: usize },

    #[error("web fetch timed out")]
    Timeout,

    #[error("web fetch cancelled")]
    Cancelled,

    #[error("HTTP error status {status}: {message}")]
    HttpStatus { status: u16, message: String },

    #[error("web transport failed: {0}")]
    Transport(String),
}

impl From<WebError> for ProtocolError {
    fn from(err: WebError) -> Self {
        match err {
            WebError::InvalidConfig(_) | WebError::InvalidUrl(_) => Self::Boundary {
                code: ErrorCode::InvalidInput,
                kind: FailureKind::InvalidInput,
                message: err.to_string(),
            },
            WebError::PolicyDenied(_) | WebError::SsrfBlocked(_) => Self::Boundary {
                code: ErrorCode::PolicyDenied,
                kind: FailureKind::PolicyDenied,
                message: err.to_string(),
            },
            WebError::Timeout => Self::Boundary {
                code: ErrorCode::Timeout,
                kind: FailureKind::Retryable,
                message: err.to_string(),
            },
            WebError::Cancelled => Self::Boundary {
                code: ErrorCode::Cancelled,
                kind: FailureKind::Cancelled,
                message: err.to_string(),
            },
            WebError::TooManyRedirects { .. }
            | WebError::HttpStatus { .. }
            | WebError::Transport(_) => Self::Boundary {
                code: ErrorCode::Internal,
                kind: FailureKind::NonRetryable,
                message: err.to_string(),
            },
        }
    }
}

impl From<WebError> for ToolError {
    fn from(err: WebError) -> Self {
        match err {
            WebError::InvalidUrl(msg) | WebError::InvalidConfig(msg) => Self::InvalidArguments(msg),
            WebError::PolicyDenied(msg) | WebError::SsrfBlocked(msg) => Self::Denied(msg),
            WebError::Timeout => Self::Capability(CapabilityError::Timeout),
            WebError::Cancelled => Self::Cancelled,
            other => Self::Execution(other.to_string()),
        }
    }
}
