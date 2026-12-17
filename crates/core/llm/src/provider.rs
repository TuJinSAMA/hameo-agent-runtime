use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_protocol::ErrorCode;
use hameo_protocol::FailureKind;
use hameo_protocol::ProtocolError;
use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

use crate::stream::ModelStream;
use crate::types::ModelCallRequest;
use crate::types::ModelCallSpec;
use crate::types::ModelRequest;

/// Wire protocol families supported through the vendor-neutral LLM seam.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelProtocolFamily {
    OpenAiResponses,
    OpenAiChatCompletions,
    AnthropicMessages,
    Custom(String),
}

/// Module-local error type for model call resolution and provider execution.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum LlmError {
    #[error("invalid model call request: {0}")]
    InvalidRequest(String),

    #[error("unsupported model `{0}`")]
    UnsupportedModel(String),

    #[error("provider authentication failed: {0}")]
    AuthenticationFailed(String),

    #[error("provider HTTP error (status {status}): {message}")]
    HttpStatus {
        status: u16,
        message: String,
        retryable: bool,
        retry_after_ms: Option<u64>,
    },

    #[error("provider transport error: {0}")]
    ProviderTransport(String),

    #[error("provider stream ended before terminal chunk: {0}")]
    IncompleteStream(String),

    #[error("malformed provider stream: {0}")]
    MalformedStream(String),

    #[error("provider rate limited: {message}")]
    RateLimited {
        message: String,
        retry_after_ms: Option<u64>,
    },

    #[error("model call cancelled")]
    Cancelled,
}

impl LlmError {
    /// Constructs a [`LlmError::RateLimited`] without an explicit `Retry-After` hint.
    #[must_use]
    pub fn rate_limited(message: impl Into<String>) -> Self {
        Self::RateLimited {
            message: message.into(),
            retry_after_ms: None,
        }
    }

    /// Constructs a [`LlmError::RateLimited`] carrying an optional server-supplied delay.
    #[must_use]
    pub fn rate_limited_with_retry_after(
        message: impl Into<String>,
        retry_after_ms: Option<u64>,
    ) -> Self {
        Self::RateLimited {
            message: message.into(),
            retry_after_ms,
        }
    }

    /// Returns `true` when retrying the model call is permitted by runtime retry policies.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::RateLimited { .. }
                | Self::HttpStatus {
                    retryable: true,
                    ..
                }
                | Self::ProviderTransport(_)
                | Self::IncompleteStream(_)
        )
    }

    /// Returns the server-requested retry delay in milliseconds if supplied via `Retry-After`.
    #[must_use]
    pub const fn retry_after_ms(&self) -> Option<u64> {
        match self {
            Self::RateLimited { retry_after_ms, .. } | Self::HttpStatus { retry_after_ms, .. } => {
                *retry_after_ms
            }
            _ => None,
        }
    }

    /// Returns the HTTP status code associated with this error, if applicable.
    #[must_use]
    pub const fn status_code(&self) -> Option<u16> {
        match self {
            Self::RateLimited { .. } => Some(429),
            Self::HttpStatus { status, .. } => Some(*status),
            _ => None,
        }
    }
}

impl From<LlmError> for ProtocolError {
    fn from(err: LlmError) -> Self {
        match err {
            LlmError::InvalidRequest(_) | LlmError::UnsupportedModel(_) => Self::Boundary {
                code: ErrorCode::InvalidInput,
                kind: FailureKind::InvalidInput,
                message: err.to_string(),
            },
            LlmError::AuthenticationFailed(_) => Self::Boundary {
                code: ErrorCode::PolicyDenied,
                kind: FailureKind::NonRetryable,
                message: err.to_string(),
            },
            LlmError::HttpStatus { retryable, .. } => Self::Boundary {
                code: ErrorCode::ProviderFailure,
                kind: if retryable {
                    FailureKind::Retryable
                } else {
                    FailureKind::NonRetryable
                },
                message: err.to_string(),
            },
            LlmError::RateLimited { .. }
            | LlmError::ProviderTransport(_)
            | LlmError::IncompleteStream(_) => Self::Boundary {
                code: ErrorCode::ProviderFailure,
                kind: FailureKind::Retryable,
                message: err.to_string(),
            },
            LlmError::Cancelled => Self::Boundary {
                code: ErrorCode::Cancelled,
                kind: FailureKind::Cancelled,
                message: err.to_string(),
            },
            LlmError::MalformedStream(_) => Self::Boundary {
                code: ErrorCode::ProviderFailure,
                kind: FailureKind::NonRetryable,
                message: err.to_string(),
            },
        }
    }
}

/// Capability seam implemented by host LLM adapters.
///
/// Providers explicitly resolve a [`ModelCallRequest`] into a validated
/// [`ModelCallSpec`] before any request leaves the process boundary.
pub trait ModelProvider: Send + Sync {
    /// Stable identifier of this provider instance (e.g., `"openai-responses"`).
    fn provider_id(&self) -> &str;

    /// Protocol family spoken by this adapter.
    fn protocol_family(&self) -> ModelProtocolFamily;

    /// Validates and materializes explicit defaults into a [`ModelCallSpec`].
    ///
    /// # Errors
    /// Returns [`LlmError`] when the requested provider, model, or scalar bounds are invalid.
    fn resolve_call(&self, request: ModelCallRequest) -> Result<ModelCallSpec, LlmError>;

    /// Opens a streaming completion for a validated [`ModelRequest`].
    ///
    /// Implementations must check `cancel` and return [`LlmError::Cancelled`] on abort.
    fn stream_call<'a>(
        &'a self,
        request: &'a ModelRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Box<dyn ModelStream>, LlmError>>;
}

#[cfg(test)]
mod tests {
    use hameo_protocol::ErrorCode;
    use hameo_protocol::FailureKind;
    use hameo_protocol::ProtocolError;

    use super::LlmError;

    #[test]
    fn converts_llm_error_to_protocol_error() {
        let rate_limited = LlmError::rate_limited_with_retry_after("quota exceeded", Some(1500));
        assert!(rate_limited.is_retryable());
        assert_eq!(rate_limited.retry_after_ms(), Some(1500));
        assert_eq!(rate_limited.status_code(), Some(429));
        let converted: ProtocolError = rate_limited.into();
        assert_eq!(converted.code(), ErrorCode::ProviderFailure);
        assert_eq!(converted.kind(), FailureKind::Retryable);
        assert!(converted.to_string().contains("quota exceeded"));

        let cancelled: ProtocolError = LlmError::Cancelled.into();
        assert_eq!(cancelled.code(), ErrorCode::Cancelled);
        assert_eq!(cancelled.kind(), FailureKind::Cancelled);

        let auth_err = LlmError::AuthenticationFailed("bad key".to_owned());
        assert!(!auth_err.is_retryable());
        let auth: ProtocolError = auth_err.into();
        assert_eq!(auth.code(), ErrorCode::PolicyDenied);
        assert_eq!(auth.kind(), FailureKind::NonRetryable);

        let retryable_err = LlmError::HttpStatus {
            status: 503,
            message: "unavailable".to_owned(),
            retryable: true,
            retry_after_ms: Some(2500),
        };
        assert!(retryable_err.is_retryable());
        assert_eq!(retryable_err.retry_after_ms(), Some(2500));
        assert_eq!(retryable_err.status_code(), Some(503));
        let retryable: ProtocolError = retryable_err.into();
        assert_eq!(retryable.code(), ErrorCode::ProviderFailure);
        assert_eq!(retryable.kind(), FailureKind::Retryable);

        let non_retryable_err = LlmError::HttpStatus {
            status: 404,
            message: "not found".to_owned(),
            retryable: false,
            retry_after_ms: None,
        };
        assert!(!non_retryable_err.is_retryable());
        assert_eq!(non_retryable_err.status_code(), Some(404));
        let non_retryable: ProtocolError = non_retryable_err.into();
        assert_eq!(non_retryable.code(), ErrorCode::ProviderFailure);
        assert_eq!(non_retryable.kind(), FailureKind::NonRetryable);

        let transport: ProtocolError = LlmError::ProviderTransport("reset".to_owned()).into();
        assert_eq!(transport.kind(), FailureKind::Retryable);

        let incomplete: ProtocolError = LlmError::IncompleteStream("eof".to_owned()).into();
        assert_eq!(incomplete.kind(), FailureKind::Retryable);
    }
}
