use std::path::PathBuf;

use hameo_core::EngineError;
use hameo_host_local::LocalToolBuildError;
use hameo_host_web::WebError;
use hameo_llm_providers::ProviderConfigError;
use hameo_mcp::McpError;
use hameo_protocol::ErrorCode;
use hameo_protocol::FailureKind;
use hameo_protocol::ProtocolError;
use hameo_session::SessionError;
use hameo_storage::StorageError;
use hameo_tools::CapabilityError;
use hameo_tools::ToolError;
use thiserror::Error;

/// Error surfaced by the host configuration, assembly, JSON-RPC router, and transport layers.
#[derive(Debug, Error)]
pub enum ServerError {
    #[error("transport IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error(transparent)]
    Protocol(#[from] ProtocolError),

    #[error(transparent)]
    Engine(#[from] EngineError),

    #[error("failed reading configuration file `{}`: {reason}", path.display())]
    ConfigFileIo { path: PathBuf, reason: String },

    #[error("unsupported configuration file format for `{}` (`{extension}`); expected `.toml` or `.json`", path.display())]
    UnsupportedConfigFormat { path: PathBuf, extension: String },

    #[error("invalid TOML configuration: {0}")]
    TomlParse(String),

    #[error("invalid JSON configuration: {0}")]
    JsonParse(String),

    #[error("invalid CLI arguments: {0}")]
    InvalidCliArgs(String),

    #[error(
        "inline secret literal forbidden for `{field}`; reference an environment variable or file instead"
    )]
    InlineSecretForbidden { field: String },

    #[error(
        "secret reference `{field}` must specify either an environment variable or a file path"
    )]
    MissingSecretSource { field: String },

    #[error(
        "secret reference `{field}` must not specify both an environment variable and a file path"
    )]
    AmbiguousSecretSource { field: String },

    #[error("invalid environment variable name `{name}` for secret `{field}`")]
    InvalidSecretEnvName { field: String, name: String },

    #[error("missing or empty environment variable `{var_name}` for secret `{field}`")]
    MissingSecretEnvVar { field: String, var_name: String },

    #[error("failed loading secret `{field}` from file `{}`: {reason}", path.display())]
    SecretFileError {
        field: String,
        path: PathBuf,
        reason: String,
    },

    #[error("invalid server configuration `{field}`: {reason}")]
    InvalidConfig { field: String, reason: String },

    #[error(transparent)]
    ProviderConfig(#[from] ProviderConfigError),

    #[error(transparent)]
    LocalEnv(#[from] CapabilityError),

    #[error(transparent)]
    LocalToolBuild(#[from] LocalToolBuildError),

    #[error(transparent)]
    Storage(#[from] StorageError),

    #[error(transparent)]
    Web(#[from] WebError),

    #[error(transparent)]
    Mcp(#[from] McpError),

    #[error(transparent)]
    Tool(#[from] ToolError),

    #[error(transparent)]
    Session(#[from] SessionError),
}

impl ServerError {
    /// Returns the stable machine-readable [`ErrorCode`] corresponding to this error.
    #[must_use]
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::Io(_) => ErrorCode::Internal,
            Self::Json(_)
            | Self::ConfigFileIo { .. }
            | Self::UnsupportedConfigFormat { .. }
            | Self::TomlParse(_)
            | Self::JsonParse(_)
            | Self::InvalidCliArgs(_)
            | Self::InlineSecretForbidden { .. }
            | Self::MissingSecretSource { .. }
            | Self::AmbiguousSecretSource { .. }
            | Self::InvalidSecretEnvName { .. }
            | Self::MissingSecretEnvVar { .. }
            | Self::SecretFileError { .. }
            | Self::InvalidConfig { .. }
            | Self::ProviderConfig(_) => ErrorCode::InvalidInput,
            Self::Protocol(err) => err.code(),
            Self::Engine(err) => ProtocolError::from(err.clone()).code(),
            Self::LocalEnv(err) => ProtocolError::from(err.clone()).code(),
            Self::LocalToolBuild(LocalToolBuildError::Capability(err)) => {
                ProtocolError::from(err.clone()).code()
            }
            Self::LocalToolBuild(LocalToolBuildError::Tool(err)) => {
                ProtocolError::from(err.clone()).code()
            }
            Self::Storage(err) => match err {
                StorageError::InvalidConfig(_) | StorageError::Json(_) => ErrorCode::InvalidInput,
                StorageError::CorruptHeader(_) | StorageError::Io(_) => ErrorCode::StorageFailure,
                StorageError::Session(session_err) => {
                    ProtocolError::from(session_err.clone()).code()
                }
            },
            Self::Web(err) => ProtocolError::from(err.clone()).code(),
            Self::Mcp(err) => ProtocolError::from(err.clone()).code(),
            Self::Tool(err) => ProtocolError::from(err.clone()).code(),
            Self::Session(err) => ProtocolError::from(err.clone()).code(),
        }
    }

    /// Returns the recovery and policy classification [`FailureKind`] for this error.
    #[must_use]
    pub fn kind(&self) -> FailureKind {
        match self {
            Self::Io(_) => FailureKind::NonRetryable,
            Self::Json(_)
            | Self::ConfigFileIo { .. }
            | Self::UnsupportedConfigFormat { .. }
            | Self::TomlParse(_)
            | Self::JsonParse(_)
            | Self::InvalidCliArgs(_)
            | Self::InlineSecretForbidden { .. }
            | Self::MissingSecretSource { .. }
            | Self::AmbiguousSecretSource { .. }
            | Self::InvalidSecretEnvName { .. }
            | Self::MissingSecretEnvVar { .. }
            | Self::SecretFileError { .. }
            | Self::InvalidConfig { .. }
            | Self::ProviderConfig(_) => FailureKind::InvalidInput,
            Self::Protocol(err) => err.kind(),
            Self::Engine(err) => ProtocolError::from(err.clone()).kind(),
            Self::LocalEnv(err) => ProtocolError::from(err.clone()).kind(),
            Self::LocalToolBuild(LocalToolBuildError::Capability(err)) => {
                ProtocolError::from(err.clone()).kind()
            }
            Self::LocalToolBuild(LocalToolBuildError::Tool(err)) => {
                ProtocolError::from(err.clone()).kind()
            }
            Self::Storage(err) => match err {
                StorageError::InvalidConfig(_) | StorageError::Json(_) => FailureKind::InvalidInput,
                StorageError::CorruptHeader(_) | StorageError::Io(_) => FailureKind::NonRetryable,
                StorageError::Session(session_err) => {
                    ProtocolError::from(session_err.clone()).kind()
                }
            },
            Self::Web(err) => ProtocolError::from(err.clone()).kind(),
            Self::Mcp(err) => ProtocolError::from(err.clone()).kind(),
            Self::Tool(err) => ProtocolError::from(err.clone()).kind(),
            Self::Session(err) => ProtocolError::from(err.clone()).kind(),
        }
    }
}

impl From<ServerError> for ProtocolError {
    fn from(err: ServerError) -> Self {
        match err {
            ServerError::Protocol(proto) => proto,
            ServerError::Engine(engine) => engine.into(),
            ServerError::LocalEnv(cap) => cap.into(),
            ServerError::LocalToolBuild(LocalToolBuildError::Capability(cap)) => cap.into(),
            ServerError::LocalToolBuild(LocalToolBuildError::Tool(tool)) => tool.into(),
            ServerError::Storage(StorageError::Session(session)) => session.into(),
            ServerError::Web(web) => web.into(),
            ServerError::Mcp(mcp) => mcp.into(),
            ServerError::Tool(tool) => tool.into(),
            ServerError::Session(session) => session.into(),
            other => Self::Boundary {
                code: other.code(),
                kind: other.kind(),
                message: other.to_string(),
            },
        }
    }
}
