pub(crate) mod http;
pub(crate) mod stdio;

use std::time::Duration;

use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use serde_json::Value;

use crate::error::McpError;

/// Abstract JSON-RPC 2.0 transport backing [`crate::McpClient`].
pub trait McpTransport: Send + Sync {
    /// Dispatches a JSON-RPC request and awaits the matching `result` payload within `timeout`.
    fn send_request<'a>(
        &'a self,
        method: &'a str,
        params: Option<Value>,
        timeout: Duration,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Value, McpError>>;

    /// Dispatches a JSON-RPC notification without expecting a server response.
    fn send_notification<'a>(
        &'a self,
        method: &'a str,
        params: Option<Value>,
    ) -> BoxFuture<'a, Result<(), McpError>>;

    /// Closes the underlying transport and cleans up resources.
    fn close<'a>(&'a self) -> BoxFuture<'a, Result<(), McpError>>;
}
