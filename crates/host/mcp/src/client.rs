use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use hameo_protocol::CancellationToken;
use serde_json::Value;

use crate::config::McpServerSpec;
use crate::config::McpTransportConfig;
use crate::error::McpError;
use crate::protocol::CallToolParams;
use crate::protocol::CallToolResult;
use crate::protocol::ClientCapabilities;
use crate::protocol::ClientInfo;
use crate::protocol::InitializeParams;
use crate::protocol::InitializeResult;
use crate::protocol::ListToolsParams;
use crate::protocol::ListToolsResult;
use crate::protocol::MCP_PROTOCOL_VERSION;
use crate::protocol::McpToolDefinition;
use crate::protocol::SUPPORTED_MCP_PROTOCOL_VERSIONS;
use crate::transport::McpTransport;
use crate::transport::http::HttpMcpTransport;
use crate::transport::stdio::StdioMcpTransport;

/// Active MCP client bound to a single validated [`McpServerSpec`].
pub struct McpClient {
    server_id: String,
    transport: Arc<dyn McpTransport>,
    init_result: InitializeResult,
    request_timeout: Duration,
    max_tools_per_server: usize,
}

impl std::fmt::Debug for McpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpClient")
            .field("server_id", &self.server_id)
            .field("protocol_version", &self.init_result.protocol_version)
            .field("server_info", &self.init_result.server_info)
            .finish_non_exhaustive()
    }
}

impl McpClient {
    /// Connects to an MCP server described by `spec` and completes the `initialize` handshake.
    ///
    /// # Errors
    /// Returns [`McpError`] on transport startup failure, handshake timeout, or protocol violation.
    pub async fn connect(
        spec: &McpServerSpec,
        cancel: &CancellationToken,
    ) -> Result<Self, McpError> {
        let transport: Arc<dyn McpTransport> = match &spec.transport {
            McpTransportConfig::Stdio {
                command,
                args,
                cwd,
                env,
                inherit_scrubbed_env,
                scrubbed_secrets,
                os_sandbox,
            } => Arc::new(StdioMcpTransport::spawn(
                command,
                args,
                cwd.as_ref(),
                env,
                *inherit_scrubbed_env,
                scrubbed_secrets,
                os_sandbox.as_ref(),
                spec.max_response_bytes,
            )?),
            McpTransportConfig::StreamableHttp {
                endpoint_url,
                headers,
            } => Arc::new(HttpMcpTransport::new(
                endpoint_url,
                headers.clone(),
                Duration::from_millis(spec.initialize_timeout_ms),
                spec.max_response_bytes,
            )?),
        };

        Self::from_transport(spec, transport, cancel).await
    }

    /// Initializes an [`McpClient`] over an explicit [`McpTransport`] implementation.
    ///
    /// # Errors
    /// Returns [`McpError`] when `initialize` or `notifications/initialized` fails or returns an
    /// unsupported protocol revision.
    pub async fn from_transport(
        spec: &McpServerSpec,
        transport: Arc<dyn McpTransport>,
        cancel: &CancellationToken,
    ) -> Result<Self, McpError> {
        let init_params = InitializeParams {
            protocol_version: MCP_PROTOCOL_VERSION.to_owned(),
            capabilities: ClientCapabilities::default(),
            client_info: ClientInfo {
                name: "hameo-agent-runtime".to_owned(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
            },
        };
        let params_val = serde_json::to_value(&init_params)
            .map_err(|err| McpError::Protocol(format!("serialize initialize params: {err}")))?;

        let init_timeout = Duration::from_millis(spec.initialize_timeout_ms);
        let raw_result = transport
            .send_request("initialize", Some(params_val), init_timeout, cancel)
            .await?;

        let init_result: InitializeResult = serde_json::from_value(raw_result)
            .map_err(|err| McpError::Protocol(format!("invalid MCP initialize result: {err}")))?;

        if !SUPPORTED_MCP_PROTOCOL_VERSIONS.contains(&init_result.protocol_version.as_str()) {
            return Err(McpError::Protocol(format!(
                "unsupported MCP protocolVersion `{}` from server `{}`",
                init_result.protocol_version, spec.server_id
            )));
        }

        transport
            .send_notification("notifications/initialized", None)
            .await?;

        Ok(Self {
            server_id: spec.server_id.clone(),
            transport,
            init_result,
            request_timeout: Duration::from_millis(spec.request_timeout_ms),
            max_tools_per_server: spec.max_tools_per_server,
        })
    }

    /// Returns the `initialize` metadata reported by the MCP server.
    #[must_use]
    pub const fn initialize_result(&self) -> &InitializeResult {
        &self.init_result
    }

    /// Lists all tools advertised by the server across paginated `tools/list` responses.
    ///
    /// Enforces `max_tools_per_server` and aborts if the server repeats a pagination cursor.
    ///
    /// # Errors
    /// Returns [`McpError`] on transport/RPC error, cursor cycle, or tool-count limit overflow.
    pub async fn list_tools(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Vec<McpToolDefinition>, McpError> {
        let mut all_tools = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = BTreeSet::new();

        loop {
            let params = cursor
                .as_ref()
                .map(|c| {
                    serde_json::to_value(ListToolsParams {
                        cursor: Some(c.clone()),
                    })
                })
                .transpose()
                .map_err(|err| McpError::Protocol(format!("serialize tools/list params: {err}")))?;

            let raw = self
                .transport
                .send_request("tools/list", params, self.request_timeout, cancel)
                .await?;
            let page: ListToolsResult = serde_json::from_value(raw).map_err(|err| {
                McpError::Protocol(format!("invalid MCP tools/list result: {err}"))
            })?;

            if all_tools.len() + page.tools.len() > self.max_tools_per_server {
                return Err(McpError::TooManyTools {
                    limit: self.max_tools_per_server,
                });
            }
            all_tools.extend(page.tools);

            match page.next_cursor {
                Some(next) if !next.is_empty() => {
                    if !seen_cursors.insert(next.clone()) {
                        return Err(McpError::Protocol(format!(
                            "MCP tools/list pagination repeated cursor `{next}`"
                        )));
                    }
                    cursor = Some(next);
                }
                _ => break,
            }
        }

        Ok(all_tools)
    }

    /// Invokes remote MCP tool `remote_name` with JSON `arguments`.
    ///
    /// # Errors
    /// Returns [`McpError`] on transport failure, timeout, cancellation, or malformed result.
    pub async fn call_tool(
        &self,
        remote_name: &str,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> Result<CallToolResult, McpError> {
        let params = serde_json::to_value(CallToolParams {
            name: remote_name.to_owned(),
            arguments,
        })
        .map_err(|err| McpError::Protocol(format!("serialize tools/call params: {err}")))?;

        let raw = self
            .transport
            .send_request("tools/call", Some(params), self.request_timeout, cancel)
            .await?;

        serde_json::from_value(raw)
            .map_err(|err| McpError::Protocol(format!("invalid MCP tools/call result: {err}")))
    }

    /// Sends a JSON-RPC `ping` health check to the MCP server.
    ///
    /// # Errors
    /// Returns [`McpError`] if the transport or server fails the ping check.
    pub async fn ping(&self, cancel: &CancellationToken) -> Result<(), McpError> {
        let _ = self
            .transport
            .send_request("ping", None, self.request_timeout, cancel)
            .await?;
        Ok(())
    }

    /// Closes the underlying MCP transport cleanly.
    ///
    /// # Errors
    /// Returns [`McpError`] if transport teardown fails.
    pub async fn close(&self) -> Result<(), McpError> {
        self.transport.close().await
    }
}
