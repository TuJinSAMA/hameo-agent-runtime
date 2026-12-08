//! Host MCP (Model Context Protocol) client and `ToolCatalog` adapter for Hameo.
//!
//! Supports Stdio and Streamable HTTP transports, fail-safe effect classification,
//! bounded response parsing, `UnknownOutcome` escalation on indeterminate remote calls,
//! and deferred discovery registration via `hameo-tools::ToolCatalog`.

#![forbid(unsafe_code)]

mod adapter;
mod client;
mod config;
mod error;
mod protocol;
mod transport;

pub use adapter::McpToolAdapter;
pub use adapter::MountedMcpServer;
pub use adapter::format_mcp_wire_name;
pub use adapter::mount_mcp_server_into_catalog;
pub use client::McpClient;
pub use config::DEFAULT_MCP_INITIALIZE_TIMEOUT_MS;
pub use config::DEFAULT_MCP_MAX_RESPONSE_BYTES;
pub use config::DEFAULT_MCP_MAX_TOOLS_PER_SERVER;
pub use config::DEFAULT_MCP_REQUEST_TIMEOUT_MS;
pub use config::MAX_MCP_TOOLS_PER_SERVER;
pub use config::McpEffectPolicy;
pub use config::McpServerRequest;
pub use config::McpServerSpec;
pub use config::McpTransportConfig;
pub use error::McpError;
pub use error::map_mcp_error_to_tool_error;
pub use protocol::CallToolResult;
pub use protocol::InitializeResult;
pub use protocol::MCP_PROTOCOL_VERSION;
pub use protocol::McpContentBlock;
pub use protocol::McpResourceBody;
pub use protocol::McpToolAnnotations;
pub use protocol::McpToolDefinition;
pub use protocol::SUPPORTED_MCP_PROTOCOL_VERSIONS;
pub use protocol::ServerInfo;
pub use transport::McpTransport;
pub use transport::http::HttpMcpTransport;
pub use transport::stdio::StdioMcpTransport;
