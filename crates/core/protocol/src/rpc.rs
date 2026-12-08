use std::fmt;

use serde::Deserialize;
use serde::Serialize;
use serde_json::Map;
use serde_json::Value;

/// Standard JSON-RPC 2.0 parse error code (`-32700`).
pub const JSON_RPC_PARSE_ERROR: i64 = -32700;
/// Standard JSON-RPC 2.0 invalid request error code (`-32600`).
pub const JSON_RPC_INVALID_REQUEST: i64 = -32600;
/// Standard JSON-RPC 2.0 method not found error code (`-32601`).
pub const JSON_RPC_METHOD_NOT_FOUND: i64 = -32601;
/// Standard JSON-RPC 2.0 invalid params error code (`-32602`).
pub const JSON_RPC_INVALID_PARAMS: i64 = -32602;
/// Standard JSON-RPC 2.0 internal error code (`-32603`).
pub const JSON_RPC_INTERNAL_ERROR: i64 = -32603;

/// JSON-RPC protocol version marker fixed to `"2.0"`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum JsonRpcVersion {
    #[default]
    #[serde(rename = "2.0")]
    V2_0,
}

/// JSON-RPC request/response correlation identifier.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum RpcId {
    String(String),
    Number(i64),
}

/// Inbound or outbound JSON-RPC 2.0 request frame.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct RpcRequest {
    pub jsonrpc: JsonRpcVersion,
    pub id: RpcId,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

/// Inbound or outbound JSON-RPC 2.0 notification frame (no response expected).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct RpcNotification {
    pub jsonrpc: JsonRpcVersion,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

/// Structured JSON-RPC error payload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct RpcErrorObject {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// Outbound JSON-RPC 2.0 response frame.
///
/// `id` is always serialized (`None` encodes as `"id": null`) so parse errors and
/// invalid requests whose correlation ID cannot be determined stay compliant with
/// JSON-RPC 2.0.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct RpcResponse {
    pub jsonrpc: JsonRpcVersion,
    #[cfg_attr(feature = "schema", schemars(required))]
    pub id: Option<RpcId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcErrorObject>,
}

impl RpcResponse {
    /// Creates a successful JSON-RPC 2.0 response.
    #[must_use]
    pub fn ok(id: RpcId, result: Value) -> Self {
        Self {
            jsonrpc: JsonRpcVersion::V2_0,
            id: Some(id),
            result: Some(result),
            error: None,
        }
    }

    /// Creates an error JSON-RPC 2.0 response with an optional correlation identifier.
    #[must_use]
    pub fn err(
        id: Option<RpcId>,
        code: i64,
        message: impl Into<String>,
        data: Option<Value>,
    ) -> Self {
        Self {
            jsonrpc: JsonRpcVersion::V2_0,
            id,
            result: None,
            error: Some(RpcErrorObject {
                code,
                message: message.into(),
                data,
            }),
        }
    }

    /// Creates an error JSON-RPC 2.0 response with `"id": null`.
    #[must_use]
    pub fn err_null(code: i64, message: impl Into<String>, data: Option<Value>) -> Self {
        Self::err(None, code, message, data)
    }
}

/// Bidirectional JSON-RPC 2.0 frame carried on a single NDJSON line.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum RpcMessage {
    Request(RpcRequest),
    Response(RpcResponse),
    Notification(RpcNotification),
}

/// Error produced when parsing or validating a single NDJSON JSON-RPC 2.0 frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RpcFrameParseError {
    pub id: Option<RpcId>,
    pub code: i64,
    pub message: String,
}

impl RpcFrameParseError {
    /// Converts this parse failure into a JSON-RPC 2.0 error response frame.
    #[must_use]
    pub fn into_response(self) -> RpcResponse {
        RpcResponse::err(self.id, self.code, self.message, None)
    }
}

impl fmt::Display for RpcFrameParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "JSON-RPC frame error ({}): {}", self.code, self.message)
    }
}

impl std::error::Error for RpcFrameParseError {}

/// Parses and validates a single NDJSON line as a bidirectional JSON-RPC 2.0 frame.
///
/// Batch requests (JSON arrays) and requests with `"id": null` are rejected with
/// [`JSON_RPC_INVALID_REQUEST`]. Invalid JSON syntax returns [`JSON_RPC_PARSE_ERROR`]
/// with `id: None`.
///
/// # Errors
/// Returns [`RpcFrameParseError`] carrying the standard JSON-RPC code and extracted
/// correlation ID (or `None` when indeterminate) if the line violates framing rules.
pub fn parse_ndjson_line(line: &str) -> Result<RpcMessage, RpcFrameParseError> {
    let value: Value = serde_json::from_str(line).map_err(|err| RpcFrameParseError {
        id: None,
        code: JSON_RPC_PARSE_ERROR,
        message: format!("parse error: {err}"),
    })?;

    match value {
        Value::Array(_) => Err(RpcFrameParseError {
            id: None,
            code: JSON_RPC_INVALID_REQUEST,
            message: "batch requests are not supported in protocol v1".to_owned(),
        }),
        Value::Object(map) => parse_json_rpc_object(map),
        _ => Err(RpcFrameParseError {
            id: None,
            code: JSON_RPC_INVALID_REQUEST,
            message: "invalid request: frame must be a JSON object".to_owned(),
        }),
    }
}

fn extract_valid_id(map: &Map<String, Value>) -> Option<RpcId> {
    match map.get("id") {
        Some(Value::String(s)) => Some(RpcId::String(s.clone())),
        Some(Value::Number(n)) => n.as_i64().map(RpcId::Number),
        _ => None,
    }
}

fn invalid_request(id: Option<RpcId>, message: impl Into<String>) -> RpcFrameParseError {
    RpcFrameParseError {
        id,
        code: JSON_RPC_INVALID_REQUEST,
        message: message.into(),
    }
}

fn parse_json_rpc_object(map: Map<String, Value>) -> Result<RpcMessage, RpcFrameParseError> {
    let extracted_id = extract_valid_id(&map);

    if map.get("jsonrpc") != Some(&Value::String("2.0".to_owned())) {
        return Err(invalid_request(
            extracted_id,
            "invalid request: `jsonrpc` must be \"2.0\"",
        ));
    }

    if map.contains_key("method") {
        let Some(method) = map.get("method").and_then(Value::as_str) else {
            return Err(invalid_request(
                extracted_id,
                "invalid request: `method` must be a string",
            ));
        };
        if method.trim().is_empty() {
            return Err(invalid_request(
                extracted_id,
                "invalid request: `method` must not be empty",
            ));
        }

        if let Some(params) = map.get("params")
            && !matches!(params, Value::Null | Value::Object(_) | Value::Array(_))
        {
            return Err(invalid_request(
                extracted_id,
                "invalid request: `params` must be an object or array",
            ));
        }

        if map.contains_key("id") {
            if extracted_id.is_none() {
                return Err(invalid_request(
                    None,
                    "invalid request: request `id` must be a string or integer",
                ));
            }
            let req: RpcRequest = serde_json::from_value(Value::Object(map))
                .map_err(|err| invalid_request(extracted_id, format!("invalid request: {err}")))?;
            Ok(RpcMessage::Request(req))
        } else {
            let notif: RpcNotification = serde_json::from_value(Value::Object(map))
                .map_err(|err| invalid_request(None, format!("invalid notification: {err}")))?;
            Ok(RpcMessage::Notification(notif))
        }
    } else {
        let Some(raw_id) = map.get("id") else {
            return Err(invalid_request(
                None,
                "invalid request: frame missing both `method` and `id`",
            ));
        };
        if !raw_id.is_null() && extracted_id.is_none() {
            return Err(invalid_request(
                None,
                "invalid response: `id` must be a string, integer, or null",
            ));
        }

        let has_result = map.contains_key("result");
        let has_error = map.contains_key("error");
        if has_result == has_error {
            return Err(invalid_request(
                extracted_id,
                "invalid response: frame must contain exactly one of `result` or `error`",
            ));
        }
        if has_error && map.get("error").is_some_and(Value::is_null) {
            return Err(invalid_request(
                extracted_id,
                "invalid response: `error` must be an error object",
            ));
        }

        let resp: RpcResponse = serde_json::from_value(Value::Object(map))
            .map_err(|err| invalid_request(extracted_id, format!("invalid response: {err}")))?;
        Ok(RpcMessage::Response(resp))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;
    use serde_json::json;

    use super::JSON_RPC_INVALID_REQUEST;
    use super::JSON_RPC_PARSE_ERROR;
    use super::JsonRpcVersion;
    use super::RpcId;
    use super::RpcMessage;
    use super::RpcNotification;
    use super::RpcRequest;
    use super::RpcResponse;
    use super::parse_ndjson_line;

    #[test]
    fn json_rpc_round_trip() {
        let req = RpcRequest {
            jsonrpc: JsonRpcVersion::V2_0,
            id: RpcId::Number(42),
            method: "runtime/ping".to_owned(),
            params: Some(json!({"client": "cli"})),
        };
        let encoded = serde_json::to_string(&req).expect("serialize rpc request");
        let decoded: RpcRequest = serde_json::from_str(&encoded).expect("deserialize rpc request");
        assert_eq!(req, decoded);

        let resp = RpcResponse::ok(RpcId::Number(42), json!({"ok": true}));
        let val = serde_json::to_value(&resp).expect("serialize rpc response");
        assert_eq!(val["jsonrpc"], "2.0");
        assert_eq!(val["id"], 42);
        assert!(val.get("error").is_none());
    }

    #[test]
    fn response_serializes_none_id_as_explicit_null() {
        let resp = RpcResponse::err_null(JSON_RPC_PARSE_ERROR, "parse error", None);
        let val = serde_json::to_value(&resp).expect("serialize null-id response");
        assert_eq!(val.get("id"), Some(&Value::Null));
        assert_eq!(val["error"]["code"], JSON_RPC_PARSE_ERROR);

        let line = serde_json::to_string(&resp).expect("encode null-id response");
        let parsed = parse_ndjson_line(&line).expect("parse serialized null-id response");
        assert_eq!(parsed, RpcMessage::Response(resp));
    }

    #[test]
    fn parse_ndjson_line_validates_bidirectional_frames_and_rejects_batches() {
        let req_line =
            r#"{"jsonrpc":"2.0","id":"req-1","method":"turn/interrupt","params":{"turn_id":"t1"}}"#;
        assert!(matches!(
            parse_ndjson_line(req_line),
            Ok(RpcMessage::Request(RpcRequest {
                id: RpcId::String(ref id),
                ref method,
                ..
            })) if id == "req-1" && method == "turn/interrupt"
        ));

        let notif_line =
            r#"{"jsonrpc":"2.0","method":"session/event","params":{"kind":"stream_delta"}}"#;
        assert!(matches!(
            parse_ndjson_line(notif_line),
            Ok(RpcMessage::Notification(RpcNotification {
                ref method,
                ..
            })) if method == "session/event"
        ));

        let batch_err = parse_ndjson_line(r#"[{"jsonrpc":"2.0","id":1,"method":"runtime/ping"}]"#)
            .expect_err("batch must be rejected");
        assert_eq!(batch_err.code, JSON_RPC_INVALID_REQUEST);
        assert_eq!(batch_err.id, None);
        let batch_resp = serde_json::to_value(batch_err.into_response()).expect("serialize err");
        assert_eq!(batch_resp.get("id"), Some(&Value::Null));

        let parse_err = parse_ndjson_line("{not valid json").expect_err("bad json rejected");
        assert_eq!(parse_err.code, JSON_RPC_PARSE_ERROR);
        assert_eq!(parse_err.id, None);

        let null_req_id =
            parse_ndjson_line(r#"{"jsonrpc":"2.0","id":null,"method":"runtime/ping"}"#)
                .expect_err("request with id:null must be rejected");
        assert_eq!(null_req_id.code, JSON_RPC_INVALID_REQUEST);
        assert_eq!(null_req_id.id, None);

        let preserved_id_err =
            parse_ndjson_line(r#"{"jsonrpc":"1.0","id":7,"method":"runtime/ping"}"#)
                .expect_err("wrong jsonrpc version must preserve valid id");
        assert_eq!(preserved_id_err.code, JSON_RPC_INVALID_REQUEST);
        assert_eq!(preserved_id_err.id, Some(RpcId::Number(7)));

        let ambiguous_resp = parse_ndjson_line(r#"{"jsonrpc":"2.0","id":9}"#)
            .expect_err("response missing result and error must be rejected");
        assert_eq!(ambiguous_resp.code, JSON_RPC_INVALID_REQUEST);
        assert_eq!(ambiguous_resp.id, Some(RpcId::Number(9)));
    }
}
