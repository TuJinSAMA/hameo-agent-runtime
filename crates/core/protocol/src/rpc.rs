use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

/// JSON-RPC protocol version marker fixed to `"2.0"`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum JsonRpcVersion {
    #[default]
    #[serde(rename = "2.0")]
    V2_0,
}

/// JSON-RPC request/response correlation identifier.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RpcId {
    String(String),
    Number(i64),
}

/// Inbound or outbound JSON-RPC 2.0 request frame.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RpcRequest {
    pub jsonrpc: JsonRpcVersion,
    pub id: RpcId,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

/// Inbound or outbound JSON-RPC 2.0 notification frame (no response expected).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RpcNotification {
    pub jsonrpc: JsonRpcVersion,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

/// Structured JSON-RPC error payload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RpcErrorObject {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// Outbound JSON-RPC 2.0 response frame.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RpcResponse {
    pub jsonrpc: JsonRpcVersion,
    pub id: RpcId,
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
            id,
            result: Some(result),
            error: None,
        }
    }

    /// Creates an error JSON-RPC 2.0 response.
    #[must_use]
    pub fn err(id: RpcId, code: i64, message: impl Into<String>, data: Option<Value>) -> Self {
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
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::JsonRpcVersion;
    use super::RpcId;
    use super::RpcRequest;
    use super::RpcResponse;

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
        assert!(val.get("error").is_none());
    }
}
