use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;
use std::path::PathBuf;

use hameo_host_local::OsSandboxSpec;
use hameo_host_local::RedactedSecrets;
use hameo_tools::EffectClass;
use hameo_tools::ToolExposure;
use url::Url;

use crate::error::McpError;

/// Default timeout for MCP `initialize` handshake (milliseconds).
pub const DEFAULT_MCP_INITIALIZE_TIMEOUT_MS: u64 = 15_000;

/// Default timeout for MCP `tools/list` and `tools/call` requests (milliseconds).
pub const DEFAULT_MCP_REQUEST_TIMEOUT_MS: u64 = 30_000;

/// Default cap on number of tools imported from a single MCP server.
pub const DEFAULT_MCP_MAX_TOOLS_PER_SERVER: usize = 256;

/// Hard upper bound on number of tools imported from a single MCP server.
pub const MAX_MCP_TOOLS_PER_SERVER: usize = 2048;

/// Default maximum serialized response payload bytes per MCP message/stream (2 MiB).
pub const DEFAULT_MCP_MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// Policy controlling how MCP remote tools map to Hameo [`EffectClass`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum McpEffectPolicy {
    /// Fail-safe default: every external MCP tool is classified as [`EffectClass::NonIdempotentExternal`],
    /// ignoring unverified remote annotation hints.
    #[default]
    DefaultNonIdempotent,
    /// Maps tools with `annotations.readOnlyHint == Some(true)` (and `destructiveHint != Some(true)`)
    /// to [`EffectClass::ReadOnly`]; all other tools stay [`EffectClass::NonIdempotentExternal`].
    TrustReadOnlyHint,
    /// Honors both `readOnlyHint` (-> `ReadOnly`) and `idempotentHint` when not `destructiveHint`
    /// (-> `IdempotentWrite`), defaulting unspecified/destructive tools to `NonIdempotentExternal`.
    TrustReadOnlyAndIdempotentHints,
}

/// Transport definition for connecting to an MCP server.
#[derive(Clone)]
pub enum McpTransportConfig {
    /// Local child process speaking newline-delimited JSON-RPC over stdin/stdout.
    Stdio {
        command: String,
        args: Vec<String>,
        cwd: Option<PathBuf>,
        env: BTreeMap<String, String>,
        inherit_scrubbed_env: bool,
        scrubbed_secrets: RedactedSecrets,
        os_sandbox: Option<OsSandboxSpec>,
    },
    /// Remote MCP server speaking Streamable HTTP (JSON and/or SSE responses).
    StreamableHttp {
        endpoint_url: String,
        headers: BTreeMap<String, String>,
    },
}

impl fmt::Debug for McpTransportConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stdio {
                command,
                args,
                cwd,
                env,
                inherit_scrubbed_env,
                scrubbed_secrets,
                os_sandbox,
            } => {
                let redacted_env: BTreeMap<&str, &str> =
                    env.keys().map(|k| (k.as_str(), "[REDACTED]")).collect();
                f.debug_struct("Stdio")
                    .field("command", command)
                    .field("args", args)
                    .field("cwd", cwd)
                    .field("env", &redacted_env)
                    .field("inherit_scrubbed_env", inherit_scrubbed_env)
                    .field("scrubbed_secrets", scrubbed_secrets)
                    .field("os_sandbox", &os_sandbox.is_some())
                    .finish()
            }
            Self::StreamableHttp {
                endpoint_url,
                headers,
            } => {
                let redacted_headers: BTreeMap<&str, &str> =
                    headers.keys().map(|k| (k.as_str(), "[REDACTED]")).collect();
                f.debug_struct("StreamableHttp")
                    .field("endpoint_url", endpoint_url)
                    .field("headers", &redacted_headers)
                    .finish()
            }
        }
    }
}

/// Unvalidated MCP server configuration proposal materialized via [`McpServerRequest::resolve`].
#[derive(Clone, Debug)]
pub struct McpServerRequest {
    pub server_id: String,
    pub namespace: Option<String>,
    pub transport: McpTransportConfig,
    pub exposure: ToolExposure,
    pub always_loaded_tools: BTreeSet<String>,
    pub allow_tools: BTreeSet<String>,
    pub deny_tools: BTreeSet<String>,
    pub effect_policy: McpEffectPolicy,
    pub tool_effect_overrides: BTreeMap<String, EffectClass>,
    pub initialize_timeout_ms: Option<u64>,
    pub request_timeout_ms: Option<u64>,
    pub max_tools_per_server: Option<usize>,
    pub max_response_bytes: Option<usize>,
}

impl McpServerRequest {
    /// Creates a deferred Stdio MCP server request with fail-safe defaults.
    #[must_use]
    pub fn stdio(
        server_id: impl Into<String>,
        command: impl Into<String>,
        args: Vec<String>,
    ) -> Self {
        Self {
            server_id: server_id.into(),
            namespace: None,
            transport: McpTransportConfig::Stdio {
                command: command.into(),
                args,
                cwd: None,
                env: BTreeMap::new(),
                inherit_scrubbed_env: true,
                scrubbed_secrets: RedactedSecrets::empty(),
                os_sandbox: None,
            },
            exposure: ToolExposure::Deferred,
            always_loaded_tools: BTreeSet::new(),
            allow_tools: BTreeSet::new(),
            deny_tools: BTreeSet::new(),
            effect_policy: McpEffectPolicy::DefaultNonIdempotent,
            tool_effect_overrides: BTreeMap::new(),
            initialize_timeout_ms: None,
            request_timeout_ms: None,
            max_tools_per_server: None,
            max_response_bytes: None,
        }
    }

    /// Creates a deferred Streamable HTTP MCP server request with fail-safe defaults.
    #[must_use]
    pub fn streamable_http(server_id: impl Into<String>, endpoint_url: impl Into<String>) -> Self {
        Self {
            server_id: server_id.into(),
            namespace: None,
            transport: McpTransportConfig::StreamableHttp {
                endpoint_url: endpoint_url.into(),
                headers: BTreeMap::new(),
            },
            exposure: ToolExposure::Deferred,
            always_loaded_tools: BTreeSet::new(),
            allow_tools: BTreeSet::new(),
            deny_tools: BTreeSet::new(),
            effect_policy: McpEffectPolicy::DefaultNonIdempotent,
            tool_effect_overrides: BTreeMap::new(),
            initialize_timeout_ms: None,
            request_timeout_ms: None,
            max_tools_per_server: None,
            max_response_bytes: None,
        }
    }

    /// Validates identifiers, transport endpoints, timeouts, and limits into a [`McpServerSpec`].
    ///
    /// # Errors
    /// Returns [`McpError::InvalidConfig`] when any identifier, URL, command, or bound is invalid.
    pub fn resolve(self) -> Result<McpServerSpec, McpError> {
        validate_server_id(&self.server_id)?;

        let namespace = match self.namespace {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(McpError::InvalidConfig(
                        "namespace must not be blank".to_owned(),
                    ));
                }
                if trimmed != raw {
                    return Err(McpError::InvalidConfig(format!(
                        "namespace `{raw}` must not have surrounding whitespace"
                    )));
                }
                raw
            }
            None => format!("mcp:{}", self.server_id),
        };

        let transport = validate_transport(self.transport)?;

        let initialize_timeout_ms = self
            .initialize_timeout_ms
            .unwrap_or(DEFAULT_MCP_INITIALIZE_TIMEOUT_MS);
        if initialize_timeout_ms == 0 {
            return Err(McpError::InvalidConfig(
                "initialize_timeout_ms must be greater than zero".to_owned(),
            ));
        }

        let request_timeout_ms = self
            .request_timeout_ms
            .unwrap_or(DEFAULT_MCP_REQUEST_TIMEOUT_MS);
        if request_timeout_ms == 0 {
            return Err(McpError::InvalidConfig(
                "request_timeout_ms must be greater than zero".to_owned(),
            ));
        }

        let max_tools_per_server = self
            .max_tools_per_server
            .unwrap_or(DEFAULT_MCP_MAX_TOOLS_PER_SERVER);
        if max_tools_per_server == 0 || max_tools_per_server > MAX_MCP_TOOLS_PER_SERVER {
            return Err(McpError::InvalidConfig(format!(
                "max_tools_per_server ({max_tools_per_server}) must be within 1..={MAX_MCP_TOOLS_PER_SERVER}"
            )));
        }

        let max_response_bytes = self
            .max_response_bytes
            .unwrap_or(DEFAULT_MCP_MAX_RESPONSE_BYTES);
        if max_response_bytes == 0 {
            return Err(McpError::InvalidConfig(
                "max_response_bytes must be greater than zero".to_owned(),
            ));
        }

        Ok(McpServerSpec {
            server_id: self.server_id,
            namespace,
            transport,
            exposure: self.exposure,
            always_loaded_tools: self.always_loaded_tools,
            allow_tools: self.allow_tools,
            deny_tools: self.deny_tools,
            effect_policy: self.effect_policy,
            tool_effect_overrides: self.tool_effect_overrides,
            initialize_timeout_ms,
            request_timeout_ms,
            max_tools_per_server,
            max_response_bytes,
        })
    }
}

/// Validated, materialized MCP server connection and governance specification.
#[derive(Clone, Debug)]
pub struct McpServerSpec {
    pub server_id: String,
    pub namespace: String,
    pub transport: McpTransportConfig,
    pub exposure: ToolExposure,
    pub always_loaded_tools: BTreeSet<String>,
    pub allow_tools: BTreeSet<String>,
    pub deny_tools: BTreeSet<String>,
    pub effect_policy: McpEffectPolicy,
    pub tool_effect_overrides: BTreeMap<String, EffectClass>,
    pub initialize_timeout_ms: u64,
    pub request_timeout_ms: u64,
    pub max_tools_per_server: usize,
    pub max_response_bytes: usize,
}

fn validate_server_id(server_id: &str) -> Result<(), McpError> {
    if server_id.is_empty() || server_id.len() > 32 {
        return Err(McpError::InvalidConfig(format!(
            "server_id `{server_id}` must be 1..=32 characters"
        )));
    }
    if !server_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(McpError::InvalidConfig(format!(
            "server_id `{server_id}` must match ^[a-zA-Z0-9_-]{{1,32}}$"
        )));
    }
    Ok(())
}

fn validate_transport(config: McpTransportConfig) -> Result<McpTransportConfig, McpError> {
    match config {
        McpTransportConfig::Stdio {
            command,
            args,
            cwd,
            env,
            inherit_scrubbed_env,
            scrubbed_secrets,
            os_sandbox,
        } => {
            if command.trim().is_empty() || command.contains('\0') {
                return Err(McpError::InvalidConfig(
                    "stdio command must be non-empty without NUL bytes".to_owned(),
                ));
            }
            for arg in &args {
                if arg.contains('\0') {
                    return Err(McpError::InvalidConfig(
                        "stdio args must not contain NUL bytes".to_owned(),
                    ));
                }
            }
            if let Some(ref dir) = cwd
                && !dir.is_dir()
            {
                return Err(McpError::InvalidConfig(format!(
                    "stdio cwd `{}` is not an existing directory",
                    dir.display()
                )));
            }
            Ok(McpTransportConfig::Stdio {
                command,
                args,
                cwd,
                env,
                inherit_scrubbed_env,
                scrubbed_secrets,
                os_sandbox,
            })
        }
        McpTransportConfig::StreamableHttp {
            endpoint_url,
            headers,
        } => {
            let parsed = Url::parse(&endpoint_url).map_err(|err| {
                McpError::InvalidConfig(format!("invalid MCP endpoint URL `{endpoint_url}`: {err}"))
            })?;
            if parsed.scheme() != "http" && parsed.scheme() != "https" {
                return Err(McpError::InvalidConfig(format!(
                    "MCP HTTP endpoint `{endpoint_url}` must use http or https scheme"
                )));
            }
            if parsed.host_str().is_none() {
                return Err(McpError::InvalidConfig(format!(
                    "MCP HTTP endpoint `{endpoint_url}` must include a host"
                )));
            }
            Ok(McpTransportConfig::StreamableHttp {
                endpoint_url,
                headers,
            })
        }
    }
}
