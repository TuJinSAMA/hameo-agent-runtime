//! Error types and the 8-exit-code contract for `hameo-cli`.

use std::path::PathBuf;
use std::process::ExitCode;

use hameo_protocol::ErrorCode;
use hameo_protocol::SessionId;
use hameo_protocol::TurnState;
use hameo_protocol::wire::v1::WireErrorData;
use hameo_protocol::wire::v1::WireTurnTerminal;
use hameo_protocol::wire::v1::json_rpc_code;
use thiserror::Error;

/// Process exit codes mandated by Gate C3 of the v0.1.0 release standard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum CliExitCode {
    Success = 0,
    Failed = 1,
    UsageOrConfig = 2,
    VerificationFailed = 3,
    AwaitingReconcile = 4,
    MaxStepsReached = 5,
    ServerConnection = 6,
    Interrupted = 130,
}

impl CliExitCode {
    /// Returns the numeric POSIX exit status code.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Maps a protocol v1 [`WireTurnTerminal`] classification to its C3 exit code.
    #[must_use]
    pub const fn from_wire_terminal(terminal: &WireTurnTerminal) -> Self {
        match terminal {
            WireTurnTerminal::VerifiedComplete { .. } => Self::Success,
            WireTurnTerminal::Failed { .. } => Self::Failed,
            WireTurnTerminal::VerificationFailed { .. } => Self::VerificationFailed,
            WireTurnTerminal::AwaitingReconcile { .. } => Self::AwaitingReconcile,
            WireTurnTerminal::MaxStepsReached { .. } => Self::MaxStepsReached,
            WireTurnTerminal::Interrupted { .. } => Self::Interrupted,
        }
    }

    /// Maps a fallback [`TurnState`] (when `terminal` is absent) to a C3 exit code.
    #[must_use]
    pub const fn from_turn_state(state: TurnState) -> Self {
        match state {
            TurnState::VerifiedComplete => Self::Success,
            TurnState::VerificationFailed => Self::VerificationFailed,
            TurnState::AwaitingReconcile => Self::AwaitingReconcile,
            TurnState::Interrupted => Self::Interrupted,
            TurnState::Idle | TurnState::Running | TurnState::Verifying | TurnState::Failed => {
                Self::Failed
            }
        }
    }
}

impl From<CliExitCode> for ExitCode {
    fn from(code: CliExitCode) -> Self {
        Self::from(code.as_u8())
    }
}

/// Structured error surfaced by `hameo-cli` across parsing, discovery, transport, and RPC layers.
#[derive(Debug, Error)]
pub enum CliError {
    #[error("invalid CLI arguments: {0}")]
    InvalidCliArgs(String),

    #[error("inline plaintext secret is forbidden for `{field}`; use env or file references")]
    InlineSecretForbidden { field: String },

    #[error("ambiguous secret source for `{field}`; specify only one of env or file")]
    AmbiguousSecretSource { field: String },

    #[error("invalid configuration for `{field}`: {reason}")]
    InvalidConfig { field: String, reason: String },

    #[error("server configuration error: {detail}")]
    ServerConfigError { detail: String },

    #[error("failed to locate `hameo-server` binary (checked: {})", searched.join(", "))]
    ServerNotFound { searched: Vec<String> },

    #[error("failed to spawn `{}`: {reason}", path.display())]
    ServerSpawnFailed { path: PathBuf, reason: String },

    #[error("server handshake failed: {reason}")]
    HandshakeFailed { reason: String },

    #[error("server protocol violation: {detail}")]
    ProtocolViolation { detail: String },

    #[error("server connection closed unexpectedly: {detail}")]
    ServerDisconnected { detail: String },

    #[error("RPC error ({code}): {message}")]
    RpcError {
        code: i64,
        message: String,
        data: Option<WireErrorData>,
    },

    #[error(
        "session `{session_id}` has {unsettled_count} unsettled effect(s) awaiting reconciliation"
    )]
    AwaitingReconcile {
        session_id: SessionId,
        unsettled_count: usize,
    },

    #[error("turn interrupted")]
    Interrupted,

    #[error("serialization error: {0}")]
    Serialization(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

impl CliError {
    /// Maps this error to its Gate C3 [`CliExitCode`].
    #[must_use]
    pub fn exit_code(&self) -> CliExitCode {
        match self {
            Self::InvalidCliArgs(_)
            | Self::InlineSecretForbidden { .. }
            | Self::AmbiguousSecretSource { .. }
            | Self::InvalidConfig { .. }
            | Self::ServerConfigError { .. } => CliExitCode::UsageOrConfig,
            Self::ServerNotFound { .. }
            | Self::ServerSpawnFailed { .. }
            | Self::HandshakeFailed { .. }
            | Self::ProtocolViolation { .. }
            | Self::ServerDisconnected { .. } => CliExitCode::ServerConnection,
            Self::RpcError { code, data, .. } => exit_code_for_rpc(*code, data.as_ref()),
            Self::AwaitingReconcile { .. } => CliExitCode::AwaitingReconcile,
            Self::Interrupted => CliExitCode::Interrupted,
            Self::Serialization(_) | Self::Io(_) => CliExitCode::Failed,
        }
    }
}

fn exit_code_for_rpc(code: i64, data: Option<&WireErrorData>) -> CliExitCode {
    if let Some(err_data) = data {
        match err_data.code {
            ErrorCode::NotInitialized | ErrorCode::UnsupportedProtocolVersion => {
                return CliExitCode::ServerConnection;
            }
            ErrorCode::UnknownEffectOutcome => return CliExitCode::AwaitingReconcile,
            ErrorCode::VerificationFailed => return CliExitCode::VerificationFailed,
            ErrorCode::Cancelled => return CliExitCode::Interrupted,
            _ => {}
        }
    }

    if code == json_rpc_code(ErrorCode::NotInitialized)
        || code == json_rpc_code(ErrorCode::UnsupportedProtocolVersion)
    {
        CliExitCode::ServerConnection
    } else if code == json_rpc_code(ErrorCode::UnknownEffectOutcome) {
        CliExitCode::AwaitingReconcile
    } else if code == json_rpc_code(ErrorCode::VerificationFailed) {
        CliExitCode::VerificationFailed
    } else if code == json_rpc_code(ErrorCode::Cancelled) {
        CliExitCode::Interrupted
    } else {
        CliExitCode::Failed
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use hameo_protocol::ErrorCode;
    use hameo_protocol::FailureKind;
    use hameo_protocol::SessionId;
    use hameo_protocol::TurnState;
    use hameo_protocol::wire::v1::WireErrorData;
    use hameo_protocol::wire::v1::WireTurnTerminal;
    use hameo_protocol::wire::v1::json_rpc_code;

    use super::CliError;
    use super::CliExitCode;

    #[test]
    fn maps_all_wire_terminals_to_c3_exit_codes() {
        assert_eq!(
            CliExitCode::from_wire_terminal(&WireTurnTerminal::VerifiedComplete { message: None })
                .as_u8(),
            0
        );
        assert_eq!(
            CliExitCode::from_wire_terminal(&WireTurnTerminal::Failed {
                reason: "boom".to_owned(),
                error: None,
            })
            .as_u8(),
            1
        );
        assert_eq!(
            CliExitCode::from_wire_terminal(&WireTurnTerminal::VerificationFailed {
                summary: "failed".to_owned(),
                findings: Vec::new(),
            })
            .as_u8(),
            3
        );
        assert_eq!(
            CliExitCode::from_wire_terminal(&WireTurnTerminal::AwaitingReconcile {
                unsettled_effect_ids: Vec::new(),
            })
            .as_u8(),
            4
        );
        assert_eq!(
            CliExitCode::from_wire_terminal(&WireTurnTerminal::MaxStepsReached {
                steps_executed: 8,
            })
            .as_u8(),
            5
        );
        assert_eq!(
            CliExitCode::from_wire_terminal(&WireTurnTerminal::Interrupted {
                reason: "sigint".to_owned(),
            })
            .as_u8(),
            130
        );
    }

    #[test]
    fn maps_turn_states_and_cli_errors_to_expected_exit_codes() {
        assert_eq!(
            CliExitCode::from_turn_state(TurnState::VerifiedComplete),
            CliExitCode::Success
        );
        assert_eq!(
            CliExitCode::from_turn_state(TurnState::VerificationFailed),
            CliExitCode::VerificationFailed
        );
        assert_eq!(
            CliExitCode::from_turn_state(TurnState::AwaitingReconcile),
            CliExitCode::AwaitingReconcile
        );
        assert_eq!(
            CliExitCode::from_turn_state(TurnState::Interrupted),
            CliExitCode::Interrupted
        );
        assert_eq!(
            CliExitCode::from_turn_state(TurnState::Failed),
            CliExitCode::Failed
        );

        assert_eq!(
            CliError::InvalidCliArgs("bad".to_owned()).exit_code(),
            CliExitCode::UsageOrConfig
        );
        assert_eq!(
            CliError::ServerConfigError {
                detail: "bad".to_owned()
            }
            .exit_code(),
            CliExitCode::UsageOrConfig
        );
        assert_eq!(
            CliError::ServerNotFound {
                searched: vec!["PATH".to_owned()]
            }
            .exit_code(),
            CliExitCode::ServerConnection
        );
        assert_eq!(
            CliError::ServerSpawnFailed {
                path: PathBuf::from("hameo-server"),
                reason: "missing".to_owned(),
            }
            .exit_code(),
            CliExitCode::ServerConnection
        );
        assert_eq!(
            CliError::HandshakeFailed {
                reason: "bad version".to_owned()
            }
            .exit_code(),
            CliExitCode::ServerConnection
        );
        assert_eq!(
            CliError::ProtocolViolation {
                detail: "non-json".to_owned()
            }
            .exit_code(),
            CliExitCode::ServerConnection
        );
        assert_eq!(
            CliError::ServerDisconnected {
                detail: "eof".to_owned()
            }
            .exit_code(),
            CliExitCode::ServerConnection
        );
        assert_eq!(
            CliError::AwaitingReconcile {
                session_id: SessionId::generate(),
                unsettled_count: 1,
            }
            .exit_code(),
            CliExitCode::AwaitingReconcile
        );
        assert_eq!(CliError::Interrupted.exit_code(), CliExitCode::Interrupted);
    }

    #[test]
    fn maps_rpc_error_codes_consistently() {
        let cases = [
            (
                ErrorCode::UnsupportedProtocolVersion,
                CliExitCode::ServerConnection,
            ),
            (ErrorCode::NotInitialized, CliExitCode::ServerConnection),
            (
                ErrorCode::UnknownEffectOutcome,
                CliExitCode::AwaitingReconcile,
            ),
            (
                ErrorCode::VerificationFailed,
                CliExitCode::VerificationFailed,
            ),
            (ErrorCode::Cancelled, CliExitCode::Interrupted),
            (ErrorCode::ProviderFailure, CliExitCode::Failed),
            (ErrorCode::NotFound, CliExitCode::Failed),
        ];

        for (code, expected) in cases {
            let err = CliError::RpcError {
                code: json_rpc_code(code),
                message: "msg".to_owned(),
                data: Some(WireErrorData {
                    code,
                    kind: FailureKind::NonRetryable,
                    details: None,
                }),
            };
            assert_eq!(err.exit_code(), expected, "code={code:?}");

            let without_data = CliError::RpcError {
                code: json_rpc_code(code),
                message: "msg".to_owned(),
                data: None,
            };
            assert_eq!(without_data.exit_code(), expected, "code={code:?}");
        }
    }
}
