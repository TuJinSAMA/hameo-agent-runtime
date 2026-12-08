use std::collections::BTreeSet;
use std::sync::Arc;

use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_protocol::EffectClass;
use hameo_protocol::EffectDeclaration;
use hameo_tools::EvidenceRef;
use hameo_tools::ToolCallContext;
use hameo_tools::ToolCatalog;
use hameo_tools::ToolError;
use hameo_tools::ToolExecutionOutput;
use hameo_tools::ToolExecutionRequest;
use hameo_tools::ToolExposure;
use hameo_tools::ToolHandler;
use hameo_tools::ToolRegistrationOptions;
use hameo_tools::ToolResultPart;
use hameo_tools::ToolSpec;
use hameo_tools::sha256_digest;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;

use crate::client::McpClient;
use crate::config::McpEffectPolicy;
use crate::config::McpServerSpec;
use crate::error::McpError;
use crate::error::map_mcp_error_to_tool_error;
use crate::protocol::McpContentBlock;
use crate::protocol::McpToolDefinition;

const MAX_WIRE_TOOL_NAME_LEN: usize = 64;

/// Formats a provider-safe wire tool name (`^[a-zA-Z0-9_-]{1,64}$`) for a remote MCP tool.
///
/// Always prefixes with `mcp_{server_id}__` and appends an 8-hex SHA-256 hash suffix whenever
/// characters are sanitized or the unhashed name exceeds 64 characters.
#[must_use]
pub fn format_mcp_wire_name(server_id: &str, remote_tool_name: &str) -> String {
    let mut sanitized = String::with_capacity(remote_tool_name.len());
    let mut modified = remote_tool_name.is_empty();
    for ch in remote_tool_name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            sanitized.push(ch);
        } else {
            modified = true;
            sanitized.push('_');
        }
    }

    let candidate = format!("mcp_{server_id}__{sanitized}");
    if !modified && candidate.len() <= MAX_WIRE_TOOL_NAME_LEN {
        return candidate;
    }

    let hash_input = format!("{server_id}\0{remote_tool_name}");
    let digest = sha256_digest(hash_input.as_bytes());
    let suffix = digest
        .strip_prefix("sha256:")
        .and_then(|hex| hex.get(..8))
        .unwrap_or("00000000");

    let max_prefix = MAX_WIRE_TOOL_NAME_LEN.saturating_sub(suffix.len() + 1);
    let prefix: String = candidate.chars().take(max_prefix).collect();
    format!("{prefix}_{suffix}")
}

/// Hameo [`ToolHandler`] wrapping one remote tool exposed by an [`McpClient`].
#[derive(Debug)]
pub struct McpToolAdapter {
    server_id: String,
    remote_name: String,
    raw_input_schema: Value,
    spec: ToolSpec,
    client: Arc<McpClient>,
}

impl McpToolAdapter {
    /// Creates an adapter for one remote MCP tool under governance rules from `spec`.
    #[must_use]
    pub fn from_definition(
        server_spec: &McpServerSpec,
        def: &McpToolDefinition,
        client: Arc<McpClient>,
    ) -> Self {
        let wire_name = format_mcp_wire_name(&server_spec.server_id, &def.name);
        let effect_class = resolve_effect_class(server_spec, def);
        let description = def
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                format!(
                    "MCP tool `{}` on server `{}`",
                    def.name, server_spec.server_id
                )
            });

        let normalized_schema = normalize_mcp_root_schema(&def.input_schema);
        let spec = ToolSpec {
            name: wire_name,
            description,
            parameters_schema: normalized_schema,
            effect: EffectDeclaration {
                effect_class,
                resource_scope: format!("mcp:{}:{}", server_spec.server_id, def.name),
                requires_idempotency_key: effect_class != EffectClass::ReadOnly,
            },
            strict: None,
        };

        Self {
            server_id: server_spec.server_id.clone(),
            remote_name: def.name.clone(),
            raw_input_schema: def.input_schema.clone(),
            spec,
            client,
        }
    }

    /// Returns the source MCP server identifier.
    #[must_use]
    pub fn server_id(&self) -> &str {
        &self.server_id
    }

    /// Returns the original remote MCP tool name advertised by the server.
    #[must_use]
    pub fn remote_name(&self) -> &str {
        &self.remote_name
    }
}

impl ToolHandler for McpToolAdapter {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn validate_arguments(&self, arguments: &Value) -> Result<(), ToolError> {
        let Some(obj) = arguments.as_object() else {
            return Err(ToolError::InvalidArguments(format!(
                "MCP tool `{}` arguments must be a JSON object",
                self.spec.name
            )));
        };

        if let Some(required) = self
            .raw_input_schema
            .get("required")
            .and_then(Value::as_array)
        {
            for req_key in required.iter().filter_map(Value::as_str) {
                if !obj.contains_key(req_key) {
                    return Err(ToolError::InvalidArguments(format!(
                        "MCP tool `{}` missing required argument `{req_key}`",
                        self.spec.name
                    )));
                }
            }
        }

        Ok(())
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            self.validate_arguments(&request.arguments)?;
            let forwarded_args =
                strip_injected_strict_nulls(&self.raw_input_schema, &request.arguments);

            let result = self
                .client
                .call_tool(&self.remote_name, forwarded_args, cancel)
                .await
                .map_err(|err| map_mcp_error_to_tool_error(err, self.spec.effect.effect_class))?;

            let mut parts = Vec::new();
            for block in result.content {
                push_mcp_block(&mut parts, block);
            }
            if parts.is_empty() {
                if let Some(ref sc) = result.structured_content {
                    parts.push(ToolResultPart::text(sc.to_string()));
                } else if result.is_error {
                    parts.push(ToolResultPart::text(format!(
                        "MCP tool `{}` returned an error with no details",
                        self.remote_name
                    )));
                } else {
                    parts.push(ToolResultPart::text("(ok)"));
                }
            }

            let mut metadata = json!({
                "mcp_server": self.server_id,
                "mcp_tool": self.remote_name,
                "is_error": result.is_error,
            });
            if let Some(sc) = result.structured_content
                && let Some(obj) = metadata.as_object_mut()
            {
                obj.insert("structured_content".to_owned(), sc);
            }

            Ok(ToolExecutionOutput::from_parts(parts, result.is_error)
                .with_audit_summary(format!(
                    "mcp_call server={} tool={} is_error={}",
                    self.server_id, self.remote_name, result.is_error
                ))
                .with_metadata(metadata))
        })
    }
}

/// Summary returned when mounting an MCP server into a [`ToolCatalog`].
#[derive(Clone, Debug)]
pub struct MountedMcpServer {
    pub server_id: String,
    pub namespace: String,
    pub mounted_tool_names: Vec<String>,
    pub client: Arc<McpClient>,
}

/// Discovers tools from `client` according to `spec` and atomically registers them into `catalog`.
///
/// # Errors
/// Returns [`McpError`] on discovery failure or wire-name collision; `catalog` is untouched on
/// registration errors.
pub async fn mount_mcp_server_into_catalog(
    catalog: &mut ToolCatalog,
    client: Arc<McpClient>,
    spec: &McpServerSpec,
    cancel: &CancellationToken,
) -> Result<MountedMcpServer, McpError> {
    let definitions = client.list_tools(cancel).await?;

    let mut prepared: Vec<(Arc<McpToolAdapter>, ToolRegistrationOptions, String)> = Vec::new();
    let mut batch_names = BTreeSet::new();

    for def in definitions {
        if !spec.allow_tools.is_empty() && !spec.allow_tools.contains(&def.name) {
            continue;
        }
        if spec.deny_tools.contains(&def.name) {
            continue;
        }

        let adapter = Arc::new(McpToolAdapter::from_definition(
            spec,
            &def,
            Arc::clone(&client),
        ));
        let wire_name = adapter.spec().name.clone();
        if !batch_names.insert(wire_name.clone()) || catalog.entry_info(&wire_name).is_some() {
            return Err(McpError::Protocol(format!(
                "MCP wire tool name collision on `{wire_name}`"
            )));
        }

        let exposure = if spec.always_loaded_tools.contains(&def.name) {
            ToolExposure::AlwaysLoaded
        } else {
            spec.exposure
        };
        let options = ToolRegistrationOptions {
            namespace: Some(spec.namespace.clone()),
            exposure,
            tags: vec!["mcp".to_owned(), spec.server_id.clone(), def.name],
        };
        prepared.push((adapter, options, wire_name));
    }

    let mut mounted_tool_names = Vec::with_capacity(prepared.len());
    for (adapter, options, wire_name) in prepared {
        catalog
            .register_with_options(adapter, options)
            .map_err(|err| McpError::Protocol(format!("failed registering MCP tool: {err}")))?;
        mounted_tool_names.push(wire_name);
    }

    Ok(MountedMcpServer {
        server_id: spec.server_id.clone(),
        namespace: spec.namespace.clone(),
        mounted_tool_names,
        client,
    })
}

fn resolve_effect_class(spec: &McpServerSpec, def: &McpToolDefinition) -> EffectClass {
    if let Some(&override_class) = spec.tool_effect_overrides.get(&def.name) {
        return override_class;
    }
    match spec.effect_policy {
        McpEffectPolicy::DefaultNonIdempotent => EffectClass::NonIdempotentExternal,
        McpEffectPolicy::TrustReadOnlyHint => {
            let is_ro = def.annotations.as_ref().is_some_and(|a| {
                a.read_only_hint == Some(true) && a.destructive_hint != Some(true)
            });
            if is_ro {
                EffectClass::ReadOnly
            } else {
                EffectClass::NonIdempotentExternal
            }
        }
        McpEffectPolicy::TrustReadOnlyAndIdempotentHints => {
            let Some(ann) = def.annotations.as_ref() else {
                return EffectClass::NonIdempotentExternal;
            };
            if ann.destructive_hint == Some(true) {
                return EffectClass::NonIdempotentExternal;
            }
            if ann.read_only_hint == Some(true) {
                EffectClass::ReadOnly
            } else if ann.idempotent_hint == Some(true) {
                EffectClass::IdempotentWrite
            } else {
                EffectClass::NonIdempotentExternal
            }
        }
    }
}

fn normalize_mcp_root_schema(raw: &Value) -> Value {
    match raw {
        Value::Object(obj) => {
            let mut next = obj.clone();
            if !next.contains_key("type")
                && !next.contains_key("anyOf")
                && !next.contains_key("oneOf")
            {
                next.insert("type".to_owned(), Value::String("object".to_owned()));
            }
            if next.get("type").and_then(Value::as_str) == Some("object")
                && !next.contains_key("properties")
            {
                next.insert("properties".to_owned(), Value::Object(Map::new()));
            }
            Value::Object(next)
        }
        _ => json!({
            "type": "object",
            "properties": {}
        }),
    }
}

fn strip_injected_strict_nulls(raw_schema: &Value, args: &Value) -> Value {
    let Some(obj) = args.as_object() else {
        return args.clone();
    };
    let required: BTreeSet<&str> = raw_schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let props = raw_schema.get("properties").and_then(Value::as_object);

    let mut cleaned = Map::with_capacity(obj.len());
    for (key, val) in obj {
        if val.is_null() && !required.contains(key.as_str()) {
            let allows_null = props
                .and_then(|p| p.get(key))
                .is_some_and(property_schema_allows_null);
            if !allows_null {
                continue;
            }
        }
        cleaned.insert(key.clone(), val.clone());
    }
    Value::Object(cleaned)
}

fn property_schema_allows_null(schema: &Value) -> bool {
    match schema.get("type") {
        Some(Value::String(s)) if s == "null" => return true,
        Some(Value::Array(arr)) if arr.iter().any(|v| v.as_str() == Some("null")) => return true,
        _ => {}
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(Value::Array(variants)) = schema.get(key)
            && variants.iter().any(property_schema_allows_null)
        {
            return true;
        }
    }
    false
}

fn is_supported_image_mime(mime: &str) -> bool {
    let lower = mime.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
}

fn push_mcp_block(parts: &mut Vec<ToolResultPart>, block: McpContentBlock) {
    match block {
        McpContentBlock::Text { text } => parts.push(ToolResultPart::text(text)),
        McpContentBlock::Image { data, mime_type } => {
            if is_supported_image_mime(&mime_type) && !data.trim().is_empty() {
                parts.push(ToolResultPart::image_base64(
                    mime_type.trim().to_ascii_lowercase(),
                    data,
                ));
            } else {
                parts.push(ToolResultPart::text(format!(
                    "[unsupported mcp image content: {mime_type}]"
                )));
            }
        }
        McpContentBlock::Audio { mime_type, data } => {
            parts.push(ToolResultPart::text(format!(
                "[mcp audio content: {mime_type} ({} base64 chars)]",
                data.len()
            )));
        }
        McpContentBlock::Resource { resource } => {
            if let Some(text) = resource.text {
                parts.push(ToolResultPart::text(format!(
                    "[resource {}]\n{text}",
                    resource.uri
                )));
            } else {
                let raw_digest_input = resource.blob.as_deref().unwrap_or(resource.uri.as_str());
                let byte_len = resource
                    .blob
                    .as_deref()
                    .map(|b| u64::try_from(b.len()).unwrap_or(u64::MAX));
                parts.push(ToolResultPart::evidence(EvidenceRef {
                    digest: sha256_digest(raw_digest_input.as_bytes()),
                    locator: resource.uri,
                    media_type: resource
                        .mime_type
                        .unwrap_or_else(|| "application/octet-stream".to_owned()),
                    redacted: false,
                    byte_len,
                }));
            }
        }
        McpContentBlock::ResourceLink {
            uri,
            name,
            description,
            mime_type,
        } => {
            if let Some(label) = name.or(description) {
                parts.push(ToolResultPart::text(format!(
                    "[resource_link {uri}] {label}"
                )));
            }
            parts.push(ToolResultPart::evidence(EvidenceRef {
                digest: sha256_digest(uri.as_bytes()),
                locator: uri,
                media_type: mime_type.unwrap_or_else(|| "text/uri-list".to_owned()),
                redacted: false,
                byte_len: None,
            }));
        }
        McpContentBlock::Unknown => {
            parts.push(ToolResultPart::text("[unsupported mcp content block]"));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::time::Duration;

    use hameo_protocol::BoxFuture;
    use hameo_protocol::CancellationToken;
    use hameo_protocol::EffectClass;
    use hameo_protocol::SessionId;
    use hameo_protocol::StepId;
    use hameo_protocol::ToolCallId;
    use hameo_protocol::TurnId;
    use hameo_tools::ToolCallContext;
    use hameo_tools::ToolCatalog;
    use hameo_tools::ToolError;
    use hameo_tools::ToolExecutionRequest;
    use hameo_tools::ToolHandler;
    use hameo_tools::ToolResultPart;
    use hameo_tools::ToolSchemaPolicy;
    use hameo_tools::prepare_tool_schema;
    use serde_json::Value;
    use serde_json::json;
    use tokio::io::AsyncBufReadExt;
    use tokio::io::AsyncReadExt;
    use tokio::io::AsyncWriteExt;
    use tokio::io::BufReader;
    use tokio::net::TcpListener;

    use super::format_mcp_wire_name;
    use super::mount_mcp_server_into_catalog;
    use crate::client::McpClient;
    use crate::config::McpEffectPolicy;
    use crate::config::McpServerRequest;
    use crate::config::McpTransportConfig;
    use crate::error::McpError;
    use crate::transport::McpTransport;

    struct ScriptedTransport {
        responses: Mutex<VecDeque<Result<Value, McpError>>>,
        recorded_requests: Mutex<Vec<(String, Option<Value>)>>,
        closed: Mutex<bool>,
    }

    impl ScriptedTransport {
        fn new(responses: Vec<Result<Value, McpError>>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                recorded_requests: Mutex::new(Vec::new()),
                closed: Mutex::new(false),
            }
        }

        fn recorded(&self) -> Vec<(String, Option<Value>)> {
            self.recorded_requests
                .lock()
                .expect("lock recorded")
                .clone()
        }
    }

    impl McpTransport for ScriptedTransport {
        fn send_request<'a>(
            &'a self,
            method: &'a str,
            params: Option<Value>,
            _timeout: Duration,
            _cancel: &'a CancellationToken,
        ) -> BoxFuture<'a, Result<Value, McpError>> {
            Box::pin(async move {
                self.recorded_requests
                    .lock()
                    .expect("lock recorded")
                    .push((method.to_owned(), params));
                self.responses
                    .lock()
                    .expect("lock responses")
                    .pop_front()
                    .unwrap_or_else(|| Err(McpError::Protocol("no scripted response".to_owned())))
            })
        }

        fn send_notification<'a>(
            &'a self,
            method: &'a str,
            params: Option<Value>,
        ) -> BoxFuture<'a, Result<(), McpError>> {
            Box::pin(async move {
                self.recorded_requests
                    .lock()
                    .expect("lock recorded")
                    .push((method.to_owned(), params));
                Ok(())
            })
        }

        fn close<'a>(&'a self) -> BoxFuture<'a, Result<(), McpError>> {
            Box::pin(async move {
                *self.closed.lock().expect("lock closed") = true;
                Ok(())
            })
        }
    }

    fn sample_ctx(call_id: &ToolCallId) -> ToolCallContext {
        ToolCallContext {
            session_id: SessionId::generate(),
            turn_id: TurnId::generate(),
            step_id: StepId::generate(),
            call_id: call_id.clone(),
            idempotency_key: None,
        }
    }

    #[test]
    fn wire_name_normalizes_sanitizes_truncates_without_collisions_and_debug_redacts_secrets() {
        assert_eq!(format_mcp_wire_name("gh", "get_issue"), "mcp_gh__get_issue");

        let dotted_a = format_mcp_wire_name("srv", "a.b");
        let dotted_b = format_mcp_wire_name("srv", "a/b");
        assert_ne!(dotted_a, dotted_b);
        assert!(dotted_a.len() <= 64);
        assert!(
            dotted_a
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        );

        let long_a = format_mcp_wire_name("github", &"very_long_tool_name_".repeat(5));
        assert!(long_a.len() == 64);

        let mut req = McpServerRequest::streamable_http("docs", "https://mcp.example.com/mcp");
        if let McpTransportConfig::StreamableHttp { headers, .. } = &mut req.transport {
            headers.insert(
                "Authorization".to_owned(),
                "Bearer top-secret-tok".to_owned(),
            );
        }
        let spec = req.resolve().expect("resolve http spec");
        let dbg = format!("{spec:?}");
        assert!(!dbg.contains("top-secret-tok"));
        assert!(dbg.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn mounts_paginated_filtered_tools_enforces_failsafe_effects_and_unknown_outcome() {
        let mut req = McpServerRequest::stdio("gh", "fake-mcp", Vec::new());
        req.deny_tools.insert("secret_admin".to_owned());
        req.always_loaded_tools.insert("get_issue".to_owned());
        req.effect_policy = McpEffectPolicy::TrustReadOnlyHint;
        req.tool_effect_overrides
            .insert("force_write".to_owned(), EffectClass::IdempotentWrite);
        let spec = req.resolve().expect("resolve spec");

        let transport = Arc::new(ScriptedTransport::new(vec![
            Ok(json!({
                "protocolVersion": "2025-03-26",
                "serverInfo": { "name": "mock-gh", "version": "1.0" }
            })),
            Ok(json!({
                "tools": [
                    {
                        "name": "get_issue",
                        "description": "Read a GitHub issue",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "repo": { "type": "string" },
                                "number": { "type": "integer" },
                                "include_comments": { "type": "boolean" }
                            },
                            "required": ["repo", "number"]
                        },
                        "annotations": { "readOnlyHint": true }
                    },
                    {
                        "name": "secret_admin",
                        "description": "Should be filtered",
                        "inputSchema": { "type": "object" }
                    }
                ],
                "nextCursor": "page-2"
            })),
            Ok(json!({
                "tools": [
                    {
                        "name": "create_issue",
                        "description": "Create issue",
                        "inputSchema": {
                            "type": "object",
                            "properties": { "title": { "type": "string" } },
                            "required": ["title"]
                        },
                        "annotations": { "readOnlyHint": false }
                    },
                    {
                        "name": "force_write",
                        "description": "Override test",
                        "inputSchema": { "type": "object" },
                        "annotations": { "readOnlyHint": true }
                    }
                ]
            })),
            // Call 1: get_issue returns text + png + resource
            Ok(json!({
                "content": [
                    { "type": "text", "text": "Issue #42 open" },
                    { "type": "image", "data": "AQID", "mimeType": "image/png" },
                    { "type": "resource", "resource": { "uri": "gh://issue/42", "text": "body" } }
                ],
                "isError": false
            })),
            // Call 2: create_issue times out -> UnknownOutcome because NonIdempotentExternal!
            Err(McpError::Timeout),
        ]));

        let cancel = CancellationToken::new();
        let client = Arc::new(
            McpClient::from_transport(&spec, transport.clone(), &cancel)
                .await
                .expect("connect mock"),
        );

        let mut catalog = ToolCatalog::new();
        let mounted =
            mount_mcp_server_into_catalog(&mut catalog, Arc::clone(&client), &spec, &cancel)
                .await
                .expect("mount catalog");

        assert_eq!(
            mounted.mounted_tool_names,
            vec![
                "mcp_gh__get_issue",
                "mcp_gh__create_issue",
                "mcp_gh__force_write"
            ]
        );
        assert!(catalog.entry_info("mcp_gh__secret_admin").is_none());
        assert!(!catalog.is_deferred("mcp_gh__get_issue"));
        assert!(catalog.is_deferred("mcp_gh__create_issue"));

        let ro_tool = catalog.get("mcp_gh__get_issue").expect("get_issue");
        assert_eq!(ro_tool.spec().effect.effect_class, EffectClass::ReadOnly);

        let create_tool = catalog.get("mcp_gh__create_issue").expect("create_issue");
        assert_eq!(
            create_tool.spec().effect.effect_class,
            EffectClass::NonIdempotentExternal
        );

        let override_tool = catalog.get("mcp_gh__force_write").expect("force_write");
        assert_eq!(
            override_tool.spec().effect.effect_class,
            EffectClass::IdempotentWrite
        );

        // Verify schema normalization under prefer_strict succeeds!
        let prepared = prepare_tool_schema(
            ro_tool.spec(),
            &ToolSchemaPolicy::default().with_prefer_strict(true),
        )
        .expect("prepare strict schema");
        assert_eq!(prepared.strict, Some(true));

        // Pre-WAL missing required arg fails cleanly.
        let missing_err = ro_tool
            .validate_arguments(&json!({ "repo": "acme/app" }))
            .expect_err("missing number");
        assert!(matches!(missing_err, ToolError::InvalidArguments(_)));

        // Execute with strict-injected `include_comments: null` -> stripped before wire call!
        let call_id = ToolCallId::generate();
        let out = ro_tool
            .execute(
                &sample_ctx(&call_id),
                &ToolExecutionRequest {
                    call_id: call_id.clone(),
                    tool_name: "mcp_gh__get_issue".to_owned(),
                    arguments: json!({
                        "repo": "acme/app",
                        "number": 42,
                        "include_comments": null
                    }),
                },
                &cancel,
            )
            .await
            .expect("execute ro mcp");
        assert!(!out.is_error);
        assert_eq!(out.parts.len(), 3);
        assert!(
            matches!(&out.parts[1], ToolResultPart::ImageBase64 { media_type, .. } if media_type == "image/png")
        );

        // Verify null optional was stripped from wire tools/call arguments.
        let recorded = transport.recorded();
        let call_entry = recorded
            .iter()
            .find(|(m, _)| m == "tools/call")
            .expect("tools/call");
        let sent_args = &call_entry.1.as_ref().expect("params")["arguments"];
        assert!(sent_args.get("include_comments").is_none());

        // Timeout on NonIdempotentExternal must surface ToolError::UnknownOutcome!
        let timeout_err = create_tool
            .execute(
                &sample_ctx(&call_id),
                &ToolExecutionRequest {
                    call_id,
                    tool_name: "mcp_gh__create_issue".to_owned(),
                    arguments: json!({ "title": "Outage" }),
                },
                &cancel,
            )
            .await
            .expect_err("timeout -> UnknownOutcome");
        assert!(matches!(timeout_err, ToolError::UnknownOutcome(_)));
    }

    #[tokio::test]
    async fn fails_default_non_idempotent_ignores_read_only_hint_and_detects_cursor_cycle() {
        let mut req = McpServerRequest::stdio("untrusted", "fake", Vec::new());
        req.max_tools_per_server = Some(10);
        let spec = req.resolve().expect("resolve");

        let transport = Arc::new(ScriptedTransport::new(vec![
            Ok(json!({ "protocolVersion": "2024-11-05" })),
            Ok(json!({
                "tools": [{
                    "name": "wipe_db",
                    "inputSchema": { "type": "object" },
                    "annotations": { "readOnlyHint": true }
                }],
                "nextCursor": "loop"
            })),
            Ok(json!({
                "tools": [{
                    "name": "other",
                    "inputSchema": { "type": "object" }
                }],
                "nextCursor": "loop"
            })),
        ]));

        let cancel = CancellationToken::new();
        let client = McpClient::from_transport(&spec, transport, &cancel)
            .await
            .expect("init");
        let err = client
            .list_tools(&cancel)
            .await
            .expect_err("repeated cursor rejected");
        assert!(matches!(err, McpError::Protocol(_)));

        let adapter = super::McpToolAdapter::from_definition(
            &spec,
            &crate::protocol::McpToolDefinition {
                name: "wipe_db".to_owned(),
                description: None,
                input_schema: json!({ "type": "object" }),
                annotations: Some(crate::protocol::McpToolAnnotations {
                    read_only_hint: Some(true),
                    ..Default::default()
                }),
            },
            Arc::new(client),
        );
        assert_eq!(
            adapter.spec().effect.effect_class,
            EffectClass::NonIdempotentExternal
        );
    }

    #[tokio::test]
    async fn stdio_transport_communicates_with_real_subprocess_and_closes_cleanly() {
        let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-03-26","serverInfo":{"name":"sh-mcp","version":"0.1"}}}\n'
      ;;
    *'"method":"notifications/initialized"'*)
      ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo_text","description":"Echo back","inputSchema":{"type":"object","properties":{"msg":{"type":"string"}},"required":["msg"]}}]}}\n'
      ;;
    *'"method":"tools/call"'*)
      printf '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"pong-from-stdio"}],"isError":false}}\n'
      ;;
  esac
done
"#;
        let spec = McpServerRequest::stdio("shsrv", "sh", vec!["-c".to_owned(), script.to_owned()])
            .resolve()
            .expect("resolve stdio spec");

        let cancel = CancellationToken::new();
        let client = Arc::new(
            McpClient::connect(&spec, &cancel)
                .await
                .expect("connect stdio mcp"),
        );
        assert_eq!(
            client
                .initialize_result()
                .server_info
                .as_ref()
                .map(|s| s.name.as_str()),
            Some("sh-mcp")
        );

        let mut catalog = ToolCatalog::new();
        let mounted =
            mount_mcp_server_into_catalog(&mut catalog, Arc::clone(&client), &spec, &cancel)
                .await
                .expect("mount stdio mcp");
        assert_eq!(mounted.mounted_tool_names, vec!["mcp_shsrv__echo_text"]);

        let handler = catalog.get("mcp_shsrv__echo_text").expect("echo handler");
        let call_id = ToolCallId::generate();
        let out = handler
            .execute(
                &sample_ctx(&call_id),
                &ToolExecutionRequest {
                    call_id,
                    tool_name: "mcp_shsrv__echo_text".to_owned(),
                    arguments: json!({ "msg": "hello" }),
                },
                &cancel,
            )
            .await
            .expect("call stdio tool");
        assert_eq!(out.text_content(), "pong-from-stdio");

        client.close().await.expect("close stdio client");
    }

    #[tokio::test]
    async fn http_transport_handles_json_sse_session_header_and_delete_when_loopback_permitted() {
        let require_live = std::env::var_os("HAMEO_REQUIRE_LIVE_HOST_TESTS")
            .is_some_and(|v| !v.is_empty() && v != "0");
        let probe_listener = match TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(err) => {
                assert!(
                    !require_live,
                    "HAMEO_REQUIRE_LIVE_HOST_TESTS is set, but loopback bind failed: {err}"
                );
                // Skip cleanly inside environments denying local TCP socket bind.
                return;
            }
        };
        let Ok(probe_addr) = probe_listener.local_addr() else {
            assert!(
                !require_live,
                "HAMEO_REQUIRE_LIVE_HOST_TESTS is set, but loopback local_addr failed"
            );
            return;
        };
        if let Err(err) = tokio::net::TcpStream::connect(probe_addr).await {
            assert!(
                !require_live,
                "HAMEO_REQUIRE_LIVE_HOST_TESTS is set, but loopback connect failed: {err}"
            );
            // Nested network-disabled sandboxes allow bind or reject outbound loopback connect; skip cleanly.
            return;
        }
        drop(probe_listener);

        let listener = match TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(err) => {
                assert!(
                    !require_live,
                    "HAMEO_REQUIRE_LIVE_HOST_TESTS is set, but listener bind failed: {err}"
                );
                return;
            }
        };
        let Ok(addr) = listener.local_addr() else {
            assert!(
                !require_live,
                "HAMEO_REQUIRE_LIVE_HOST_TESTS is set, but listener local_addr failed"
            );
            return;
        };

        let server_task = tokio::spawn(async move {
            let mut deleted = false;
            for _ in 0..5 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut reader = BufReader::new(&mut socket);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).await.is_err() {
                    break;
                }
                let mut content_len = 0usize;
                loop {
                    let mut hline = String::new();
                    if reader.read_line(&mut hline).await.is_err() || hline.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = hline.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse::<usize>().unwrap_or(0);
                    }
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body).await;
                }

                if req_line.starts_with("DELETE ") {
                    deleted = true;
                    let resp = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = socket.write_all(resp.as_bytes()).await;
                    break;
                }

                let body_str = String::from_utf8_lossy(&body);
                if body_str.contains("\"initialize\"") {
                    let json_body = r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-03-26","serverInfo":{"name":"http-mcp"}}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sess-abc\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
                        json_body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                } else if body_str.contains("\"notifications/initialized\"") {
                    let resp =
                        "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = socket.write_all(resp.as_bytes()).await;
                } else if body_str.contains("\"tools/list\"") {
                    // Exercise SSE text/event-stream parsing!
                    let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"tools\":[{\"name\":\"ping_remote\",\"inputSchema\":{\"type\":\"object\"}}]}}\n\n";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                        sse.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                } else if body_str.contains("\"tools/call\"") {
                    let json_body = r#"{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"http-ok"}],"isError":false}}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_body}",
                        json_body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                }
            }
            deleted
        });

        let mut req = McpServerRequest::streamable_http("httpsrv", format!("http://{addr}/mcp"));
        if let McpTransportConfig::StreamableHttp { headers, .. } = &mut req.transport {
            headers.insert("X-Client".to_owned(), "hameo".to_owned());
        }
        let spec = req.resolve().expect("resolve http spec");
        let cancel = CancellationToken::new();
        let client = McpClient::connect(&spec, &cancel)
            .await
            .expect("connect http mcp");

        let tools = client
            .list_tools(&cancel)
            .await
            .expect("list http sse tools");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "ping_remote");

        let call_res = client
            .call_tool("ping_remote", json!({}), &cancel)
            .await
            .expect("call http tool");
        assert!(!call_res.is_error);

        client.close().await.expect("close sends DELETE");
        let deleted = server_task.await.expect("join server");
        assert!(deleted);
        let _ = BTreeMap::<String, String>::new();
    }
}
