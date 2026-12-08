use hameo_core::EngineError;
use hameo_core::RuntimeFacade;
use hameo_protocol::ProtocolError;
use hameo_protocol::RpcRequest;
use hameo_protocol::RpcResponse;
use serde_json::json;
use thiserror::Error;

/// Error surfaced by the host JSON-RPC router and transport layers.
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
}

/// Transport-independent dispatcher mapping JSON-RPC 2.0 requests to [`RuntimeFacade`].
#[derive(Clone, Debug)]
pub struct RpcRouter {
    facade: RuntimeFacade,
}

impl RpcRouter {
    /// Creates a new JSON-RPC router backed by `facade`.
    #[must_use]
    pub const fn new(facade: RuntimeFacade) -> Self {
        Self { facade }
    }

    /// Dispatches one parsed [`RpcRequest`] into an [`RpcResponse`].
    #[must_use]
    pub fn handle_request(&self, request: RpcRequest) -> RpcResponse {
        match request.method.as_str() {
            "runtime/ping" => RpcResponse::ok(
                request.id,
                json!({
                    "status": "ok",
                    "contract_version": self.facade.runtime_contract_version(),
                }),
            ),
            "runtime/capabilities" => RpcResponse::ok(
                request.id,
                json!({
                    "transports": ["stdio"],
                    "protocol_families": [
                        "openai_responses",
                        "openai_chat_completions",
                        "anthropic_messages"
                    ],
                    "max_steps_per_turn": self.facade.config().max_steps_per_turn,
                    "verification_first": true,
                    "effect_first": true,
                    "tool_catalog": true,
                    "multimodal_tool_results": true,
                    "mcp_client": ["stdio", "streamable_http"],
                    "managed_processes": ["pipe", "pty"],
                    "web_fetch": true,
                }),
            ),
            unknown => RpcResponse::err(
                Some(request.id),
                -32601,
                format!("method not found: {unknown}"),
                None,
            ),
        }
    }
}
