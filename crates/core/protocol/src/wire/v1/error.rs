use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

use crate::ErrorCode;
use crate::FailureKind;
use crate::ProtocolError;
use crate::RpcId;
use crate::RpcResponse;

/// Lower bound (inclusive) of the JSON-RPC 2.0 server/application error code range.
pub const APPLICATION_ERROR_MIN: i64 = -32099;
/// Upper bound (inclusive) of the JSON-RPC 2.0 server/application error code range.
pub const APPLICATION_ERROR_MAX: i64 = -32000;

/// Complete list of all protocol v1 [`ErrorCode`] variants mapped onto `-32000..-32015`.
pub const ALL_ERROR_CODES: [ErrorCode; 16] = [
    ErrorCode::Internal,
    ErrorCode::InvalidInput,
    ErrorCode::NotInitialized,
    ErrorCode::UnsupportedProtocolVersion,
    ErrorCode::NotFound,
    ErrorCode::Conflict,
    ErrorCode::SessionLocked,
    ErrorCode::PolicyDenied,
    ErrorCode::ApprovalRequired,
    ErrorCode::InvalidStateTransition,
    ErrorCode::UnknownEffectOutcome,
    ErrorCode::VerificationFailed,
    ErrorCode::Timeout,
    ErrorCode::Cancelled,
    ErrorCode::StorageFailure,
    ErrorCode::ProviderFailure,
];

/// Machine-readable application error details attached to JSON-RPC `error.data`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WireErrorData {
    pub code: ErrorCode,
    pub kind: FailureKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

/// Maps a domain [`ErrorCode`] deterministically into the JSON-RPC `-32000..-32099` range.
#[must_use]
pub const fn json_rpc_code(code: ErrorCode) -> i64 {
    match code {
        ErrorCode::Internal => -32000,
        ErrorCode::InvalidInput => -32001,
        ErrorCode::NotInitialized => -32002,
        ErrorCode::UnsupportedProtocolVersion => -32003,
        ErrorCode::NotFound => -32004,
        ErrorCode::Conflict => -32005,
        ErrorCode::SessionLocked => -32006,
        ErrorCode::PolicyDenied => -32007,
        ErrorCode::ApprovalRequired => -32008,
        ErrorCode::InvalidStateTransition => -32009,
        ErrorCode::UnknownEffectOutcome => -32010,
        ErrorCode::VerificationFailed => -32011,
        ErrorCode::Timeout => -32012,
        ErrorCode::Cancelled => -32013,
        ErrorCode::StorageFailure => -32014,
        ErrorCode::ProviderFailure => -32015,
    }
}

/// Extracts [`WireErrorData`] from a [`ProtocolError`].
#[must_use]
pub const fn error_data_from_protocol(err: &ProtocolError) -> WireErrorData {
    WireErrorData {
        code: err.code(),
        kind: err.kind(),
        details: None,
    }
}

/// Builds a JSON-RPC 2.0 error [`RpcResponse`] from a [`ProtocolError`].
#[must_use]
pub fn rpc_error_from_protocol(err: &ProtocolError, id: Option<RpcId>) -> RpcResponse {
    let data = serde_json::to_value(error_data_from_protocol(err)).ok();
    RpcResponse::err(id, json_rpc_code(err.code()), err.to_string(), data)
}

/// Builds a JSON-RPC 2.0 error [`RpcResponse`] carrying explicit [`WireErrorData`].
#[must_use]
pub fn rpc_error_with_data(
    id: Option<RpcId>,
    code: ErrorCode,
    kind: FailureKind,
    message: impl Into<String>,
    details: Option<Value>,
) -> RpcResponse {
    let payload = WireErrorData {
        code,
        kind,
        details,
    };
    let data = serde_json::to_value(payload).ok();
    RpcResponse::err(id, json_rpc_code(code), message, data)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::json;

    use super::ALL_ERROR_CODES;
    use super::APPLICATION_ERROR_MAX;
    use super::APPLICATION_ERROR_MIN;
    use super::WireErrorData;
    use super::json_rpc_code;
    use super::rpc_error_from_protocol;
    use crate::ErrorCode;
    use crate::FailureKind;
    use crate::ProtocolError;
    use crate::RpcId;

    #[test]
    fn error_code_mapping_is_bijective_and_in_reserved_range() {
        let mut seen_codes = BTreeSet::new();
        for code in ALL_ERROR_CODES {
            let rpc = json_rpc_code(code);
            assert!(
                (APPLICATION_ERROR_MIN..=APPLICATION_ERROR_MAX).contains(&rpc),
                "code {code:?} mapped out of range: {rpc}"
            );
            assert!(
                seen_codes.insert(rpc),
                "duplicate JSON-RPC code {rpc} for {code:?}"
            );
        }
        assert_eq!(seen_codes.len(), ALL_ERROR_CODES.len());
    }

    #[test]
    fn wire_error_data_and_protocol_error_conversion_round_trip() {
        let data = WireErrorData {
            code: ErrorCode::SessionLocked,
            kind: FailureKind::Retryable,
            details: Some(json!({"session_id": "sess-1"})),
        };
        let encoded = serde_json::to_string(&data).expect("serialize wire error data");
        assert!(encoded.contains("\"code\":\"session_locked\""));
        let decoded: WireErrorData =
            serde_json::from_str(&encoded).expect("deserialize wire error data");
        assert_eq!(decoded, data);

        let err = ProtocolError::Boundary {
            code: ErrorCode::NotInitialized,
            kind: FailureKind::InvalidInput,
            message: "call runtime/initialize first".to_owned(),
        };
        let resp = rpc_error_from_protocol(&err, Some(RpcId::Number(1)));
        let err_obj = resp.error.expect("error object");
        assert_eq!(err_obj.code, -32002);
        let parsed_data: WireErrorData =
            serde_json::from_value(err_obj.data.expect("error data")).expect("parse error data");
        assert_eq!(parsed_data.code, ErrorCode::NotInitialized);
        assert_eq!(parsed_data.kind, FailureKind::InvalidInput);
    }
}
