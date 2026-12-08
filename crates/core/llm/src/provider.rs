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
    },

    #[error("provider transport error: {0}")]
    ProviderTransport(String),

    #[error("provider stream ended before terminal chunk: {0}")]
    IncompleteStream(String),

    #[error("malformed provider stream: {0}")]
    MalformedStream(String),

    #[error("provider rate limited: {0}")]
    RateLimited(String),

    #[error("model call cancelled")]
    Cancelled,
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
            LlmError::RateLimited(_) => Self::Boundary {
                code: ErrorCode::ProviderFailure,
                kind: FailureKind::Retryable,
                message: err.to_string(),
            },
            LlmError::Cancelled => Self::Boundary {
                code: ErrorCode::Cancelled,
                kind: FailureKind::Cancelled,
                message: err.to_string(),
            },
            LlmError::ProviderTransport(_)
            | LlmError::IncompleteStream(_)
            | LlmError::MalformedStream(_) => Self::Boundary {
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
        let converted: ProtocolError = LlmError::RateLimited("quota exceeded".to_owned()).into();
        assert_eq!(converted.code(), ErrorCode::ProviderFailure);
        assert_eq!(converted.kind(), FailureKind::Retryable);
        assert!(converted.to_string().contains("quota exceeded"));

        let cancelled: ProtocolError = LlmError::Cancelled.into();
        assert_eq!(cancelled.code(), ErrorCode::Cancelled);
        assert_eq!(cancelled.kind(), FailureKind::Cancelled);

        let auth: ProtocolError = LlmError::AuthenticationFailed("bad key".to_owned()).into();
        assert_eq!(auth.code(), ErrorCode::PolicyDenied);
        assert_eq!(auth.kind(), FailureKind::NonRetryable);

        let retryable: ProtocolError = LlmError::HttpStatus {
            status: 503,
            message: "unavailable".to_owned(),
            retryable: true,
        }
        .into();
        assert_eq!(retryable.code(), ErrorCode::ProviderFailure);
        assert_eq!(retryable.kind(), FailureKind::Retryable);

        let non_retryable: ProtocolError = LlmError::HttpStatus {
            status: 404,
            message: "not found".to_owned(),
            retryable: false,
        }
        .into();
        assert_eq!(non_retryable.code(), ErrorCode::ProviderFailure);
        assert_eq!(non_retryable.kind(), FailureKind::NonRetryable);
    }
}
