use serde::Deserialize;
use serde::Serialize;

use super::approval::WireApprovalMode;
use crate::ErrorCode;
use crate::FailureKind;
use crate::ProtocolError;

/// Canonical protocol v1 version string negotiated during `runtime/initialize`.
pub const PROTOCOL_VERSION_V1: &str = "1.0";
/// Major protocol version number supported by v1 wire DTOs.
pub const PROTOCOL_MAJOR_V1: u32 = 1;
/// Highest minor protocol version number currently supported by v1 wire DTOs.
pub const PROTOCOL_MINOR_V1: u32 = 0;

/// Parsed `<major>.<minor>` protocol version pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ParsedProtocolVersion {
    pub major: u32,
    pub minor: u32,
}

impl ParsedProtocolVersion {
    /// Parses a `<major>.<minor>` protocol version string.
    ///
    /// # Errors
    /// Returns [`ProtocolError::InvalidRequest`] when `raw` does not follow strict
    /// ASCII-digit `<major>.<minor>` syntax.
    pub fn parse(raw: &str) -> Result<Self, ProtocolError> {
        let Some((major_str, minor_str)) = raw.split_once('.') else {
            return Err(ProtocolError::InvalidRequest {
                message: format!("invalid protocol_version `{raw}`: expected `<major>.<minor>`"),
            });
        };
        if major_str.is_empty()
            || minor_str.is_empty()
            || !major_str.bytes().all(|b| b.is_ascii_digit())
            || !minor_str.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(ProtocolError::InvalidRequest {
                message: format!(
                    "invalid protocol_version `{raw}`: major and minor must be unsigned integers"
                ),
            });
        }
        let major = major_str
            .parse::<u32>()
            .map_err(|_| ProtocolError::InvalidRequest {
                message: format!("invalid protocol_version `{raw}`: major overflow"),
            })?;
        let minor = minor_str
            .parse::<u32>()
            .map_err(|_| ProtocolError::InvalidRequest {
                message: format!("invalid protocol_version `{raw}`: minor overflow"),
            })?;
        Ok(Self { major, minor })
    }
}

/// Validates a client `protocol_version` and returns the negotiated v1 version string.
///
/// # Errors
/// Returns [`ErrorCode::InvalidInput`] on malformed strings and
/// [`ErrorCode::UnsupportedProtocolVersion`] when `major != 1`.
pub fn negotiate_v1(client_version: &str) -> Result<String, ProtocolError> {
    let parsed = ParsedProtocolVersion::parse(client_version)?;
    if parsed.major != PROTOCOL_MAJOR_V1 {
        return Err(ProtocolError::Boundary {
            code: ErrorCode::UnsupportedProtocolVersion,
            kind: FailureKind::InvalidInput,
            message: format!(
                "unsupported protocol major version {} (server supports {PROTOCOL_MAJOR_V1}.x)",
                parsed.major
            ),
        });
    }
    // Negotiated minor is bounded by server's supported minor (`PROTOCOL_MINOR_V1`).
    let negotiated_minor = PROTOCOL_MINOR_V1;
    let _ = parsed.minor;
    Ok(format!("{PROTOCOL_MAJOR_V1}.{negotiated_minor}"))
}

/// Identifying metadata supplied by the client during `runtime/initialize`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ClientInfo {
    pub name: String,
    pub version: String,
}

/// Identifying metadata returned by the server during `runtime/initialize`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
}

/// Optional client capability flags declared during handshake.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ClientCapabilities {
    #[serde(default)]
    pub supports_approval_requests: bool,
    #[serde(default)]
    pub supports_input_requests: bool,
    #[serde(default)]
    pub supports_stream_deltas: bool,
}

/// Server capabilities advertised in the `runtime/initialize` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ServerCapabilities {
    pub protocol_families: Vec<String>,
    pub transports: Vec<String>,
    pub supports_approval_modes: Vec<WireApprovalMode>,
    pub supports_steer: bool,
    pub supports_reconcile: bool,
    pub supports_resume: bool,
    pub supports_session_replay: bool,
    pub verification_first: bool,
    pub effect_first: bool,
}

/// Parameters for the mandatory `runtime/initialize` handshake request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct InitializeParams {
    pub client: ClientInfo,
    pub protocol_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<ClientCapabilities>,
}

/// Result returned by `runtime/initialize`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct InitializeResult {
    pub server: ServerInfo,
    pub protocol_version: String,
    pub capabilities: ServerCapabilities,
}

/// Empty parameter object for `runtime/ping`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct PingParams {}

/// Result returned by `runtime/ping`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct PingResult {
    pub status: String,
    pub protocol_version: String,
    pub server_version: String,
}
