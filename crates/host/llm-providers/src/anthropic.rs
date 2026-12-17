use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use hameo_llm::CacheRetention;
use hameo_llm::ContentPart;
use hameo_llm::FinishReason;
use hameo_llm::LlmError;
use hameo_llm::ModelCallRequest;
use hameo_llm::ModelCallSpec;
use hameo_llm::ModelProtocolFamily;
use hameo_llm::ModelProvider;
use hameo_llm::ModelRequest;
use hameo_llm::ModelStream;
use hameo_llm::OpaqueReasoning;
use hameo_llm::OutputFormat;
use hameo_llm::ReasoningEffort;
use hameo_llm::Role;
use hameo_llm::ServiceTier;
use hameo_llm::StreamChunk;
use hameo_llm::TokenUsage;
use hameo_llm::ToolChoice;
use hameo_llm::ToolResultPart;
use hameo_llm::render_tool_result_plain_text;
use hameo_llm::resolve_tool_result_parts;
use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_protocol::ToolCallId;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;

use crate::compat::ANTHROPIC_REDACTED_THINKING_FORMAT;
use crate::compat::ANTHROPIC_THINKING_BLOCK_FORMAT;
use crate::compat::ResolvedAnthropicThinkingMode;
use crate::config::ANTHROPIC_MID_CONVERSATION_EFFORT_BETA;
use crate::config::ProviderEndpointSpec;
use crate::config::apply_extra_body;
use crate::config::is_reasoning_active;
use crate::config::is_reasoning_disabled;
use crate::config::merge_anthropic_beta_header;
use crate::config::merge_http_headers;
use crate::config::resolve_anthropic_budget_tokens;
use crate::config::resolve_call_with_defaults;
use crate::config::resolve_effort_markers;
use crate::config::validate_strict_tools_support;
use crate::config::validate_tool_choice_against_tools;
use crate::sse::SseEvent;
use crate::sse::SseEventParser;
use crate::transport::HttpStreamRequest;
use crate::transport::HttpTransport;
use crate::transport::ReqwestTransport;
use crate::transport::open_sse_stream;

/// Adapter implementing the Anthropic Messages wire protocol seam.
#[derive(Clone)]
pub struct AnthropicMessagesProvider {
    provider_id: String,
    spec: ProviderEndpointSpec,
    transport: Arc<dyn HttpTransport>,
}

impl fmt::Debug for AnthropicMessagesProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicMessagesProvider")
            .field("provider_id", &self.provider_id)
            .field("spec", &self.spec)
            .finish_non_exhaustive()
    }
}

impl AnthropicMessagesProvider {
    /// Constructs a new Anthropic Messages adapter from a resolved endpoint spec
    /// backed by the production `reqwest` HTTP transport.
    #[must_use]
    pub fn new(provider_id: impl Into<String>, spec: ProviderEndpointSpec) -> Self {
        let transport = Arc::new(ReqwestTransport::lazy(Duration::from_millis(
            spec.connect_timeout_ms,
        )));
        Self {
            provider_id: provider_id.into(),
            spec,
            transport,
        }
    }

    /// Constructs a new Anthropic Messages adapter with a custom [`HttpTransport`].
    #[must_use]
    pub fn with_transport(
        provider_id: impl Into<String>,
        spec: ProviderEndpointSpec,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        Self {
            provider_id: provider_id.into(),
            spec,
            transport,
        }
    }

    /// Returns the resolved endpoint specification.
    #[must_use]
    pub const fn endpoint(&self) -> &ProviderEndpointSpec {
        &self.spec
    }

    /// Translates a vendor-neutral [`ModelRequest`] into an Anthropic Messages JSON payload.
    #[must_use]
    pub fn build_wire_payload(&self, request: &ModelRequest) -> Value {
        self.build_wire_payload_with_betas(request).0
    }

    pub(crate) fn build_wire_payload_with_betas(
        &self,
        request: &ModelRequest,
    ) -> (Value, Vec<&'static str>) {
        let options = &request.call_spec.options;
        let thinking_active = is_reasoning_active(options.reasoning.as_ref());
        let thinking_disabled = is_reasoning_disabled(options.reasoning.as_ref());
        let thinking_mode = self
            .spec
            .anthropic_compat
            .resolve_thinking_mode(&request.call_spec.model);
        let supports_inline_effort = thinking_active
            && thinking_mode == ResolvedAnthropicThinkingMode::Adaptive
            && self
                .spec
                .anthropic_compat
                .supports_mid_conversation_effort(&request.call_spec.model);
        let current_effort = options.reasoning.as_ref().and_then(|r| r.effort.as_ref());
        let effort_plan =
            resolve_effort_markers(&request.messages, current_effort, supports_inline_effort);

        let mut system_blocks = Vec::new();
        let mut items: Vec<EncodedAnthropicMessage> = Vec::new();
        let mut emitted_inline_effort = false;

        for msg in &request.messages {
            if let Some((_, next_effort)) = msg.as_effort_change() {
                if effort_plan.keep_inline_markers
                    && let Some(eff) = next_effort
                {
                    let mapped = map_anthropic_effort(eff).to_owned();
                    emitted_inline_effort = true;
                    if let Some(EncodedAnthropicMessage::EffortUpdate { effort: prev }) =
                        items.last_mut()
                    {
                        *prev = mapped;
                    } else {
                        items.push(EncodedAnthropicMessage::EffortUpdate { effort: mapped });
                    }
                }
                continue;
            }

            if matches!(msg.role, Role::System | Role::Developer) {
                for part in &msg.parts {
                    if let ContentPart::Text { text } = part {
                        system_blocks.push(json!({ "type": "text", "text": text }));
                    }
                }
                continue;
            }

            let role = match msg.role {
                Role::User | Role::Tool => "user",
                Role::Assistant => "assistant",
                Role::System | Role::Developer => unreachable!(),
            };
            let mut content: Vec<Value> = Vec::new();
            for part in &msg.parts {
                match part {
                    ContentPart::Text { text } => {
                        content.push(json!({ "type": "text", "text": text }));
                    }
                    ContentPart::Reasoning {
                        meta: Some(meta), ..
                    } if self.spec.anthropic_compat.replay_signed_thinking => {
                        for item in &meta.opaque {
                            if item.format == ANTHROPIC_THINKING_BLOCK_FORMAT {
                                if let Ok(val) = serde_json::from_str::<Value>(&item.payload_json)
                                    && let (Some(thinking), Some(signature)) = (
                                        val.get("thinking").and_then(Value::as_str),
                                        val.get("signature")
                                            .and_then(Value::as_str)
                                            .filter(|s| !s.is_empty()),
                                    )
                                {
                                    content.push(json!({
                                        "type": "thinking",
                                        "thinking": thinking,
                                        "signature": signature,
                                    }));
                                }
                            } else if item.format == ANTHROPIC_REDACTED_THINKING_FORMAT
                                && let Ok(val) = serde_json::from_str::<Value>(&item.payload_json)
                                && let Some(data) = val
                                    .get("data")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                            {
                                content.push(json!({
                                    "type": "redacted_thinking",
                                    "data": data,
                                }));
                            }
                        }
                    }
                    ContentPart::Reasoning { .. } | ContentPart::EffortChange { .. } => {}
                    ContentPart::ToolCall {
                        call_id,
                        name,
                        arguments_json,
                    } => {
                        let input: Value =
                            serde_json::from_str(arguments_json).unwrap_or_else(|_| json!({}));
                        content.push(json!({
                            "type": "tool_use",
                            "id": call_id,
                            "name": name,
                            "input": input,
                        }));
                    }
                    ContentPart::ToolResult {
                        call_id,
                        content: tool_content,
                        parts: tool_parts,
                        is_error,
                    } => {
                        let resolved = resolve_tool_result_parts(tool_content, tool_parts);
                        let content_val = if resolved.iter().any(ToolResultPart::is_image)
                            || resolved.len() > 1
                        {
                            let blocks: Vec<Value> = resolved
                                .iter()
                                .map(|item| match item {
                                    ToolResultPart::Text { text } => json!({
                                        "type": "text",
                                        "text": text,
                                    }),
                                    ToolResultPart::Evidence(ev) => json!({
                                        "type": "text",
                                        "text": ev.to_placeholder_text(),
                                    }),
                                    ToolResultPart::ImageBase64 { media_type, data } => json!({
                                        "type": "image",
                                        "source": {
                                            "type": "base64",
                                            "media_type": media_type,
                                            "data": data,
                                        },
                                    }),
                                    ToolResultPart::ImageUrl { url } => json!({
                                        "type": "image",
                                        "source": {
                                            "type": "url",
                                            "url": url,
                                        },
                                    }),
                                })
                                .collect();
                            Value::Array(blocks)
                        } else {
                            json!(render_tool_result_plain_text(tool_content, tool_parts))
                        };
                        content.push(json!({
                            "type": "tool_result",
                            "tool_use_id": call_id,
                            "content": content_val,
                            "is_error": is_error,
                        }));
                    }
                    ContentPart::Evidence(ev) => {
                        content.push(json!({
                            "type": "text",
                            "text": ev.to_placeholder_text(),
                        }));
                    }
                }
            }

            if content.is_empty() {
                continue;
            }

            // Anthropic requires alternating user/assistant turns; merge adjacent same-role blocks
            // unless separated by an inline control item.
            if let Some(EncodedAnthropicMessage::Turn {
                role: prev_role,
                content: prev_blocks,
            }) = items.last_mut()
                && *prev_role == role
            {
                prev_blocks.extend(content);
                continue;
            }
            items.push(EncodedAnthropicMessage::Turn { role, content });
        }

        if self.spec.anthropic_compat.enable_prompt_cache_markers
            && let Some(cc) = cache_control_marker(options.hints.cache_retention.as_ref())
        {
            attach_cache_control(&mut system_blocks, &cc);
            if let Some(EncodedAnthropicMessage::Turn { content, .. }) = items
                .iter_mut()
                .rev()
                .find(|entry| matches!(entry, EncodedAnthropicMessage::Turn { .. }))
            {
                attach_cache_control(content, &cc);
            }
        }

        let encoded_messages: Vec<Value> = items
            .into_iter()
            .map(|item| match item {
                EncodedAnthropicMessage::Turn { role, content } => {
                    json!({ "role": role, "content": content })
                }
                EncodedAnthropicMessage::EffortUpdate { effort } => json!({
                    "role": "system",
                    "content": [],
                    "output_config": { "effort": effort }
                }),
            })
            .collect();

        let mut body = Map::new();
        body.insert("model".to_owned(), json!(request.call_spec.model));
        body.insert(
            "max_tokens".to_owned(),
            json!(request.call_spec.max_output_tokens),
        );
        if !thinking_active {
            if let Some(temperature) = options.sampling.temperature {
                body.insert("temperature".to_owned(), json!(temperature));
            }
            if let Some(top_p) = options.sampling.top_p {
                body.insert("top_p".to_owned(), json!(top_p));
            }
        }
        if let Some(top_k) = options.sampling.top_k {
            body.insert("top_k".to_owned(), json!(top_k));
        }
        if !options.sampling.stop_sequences.is_empty() {
            body.insert(
                "stop_sequences".to_owned(),
                json!(options.sampling.stop_sequences),
            );
        }

        let mut output_config = Map::new();
        if let Some(reasoning) = &options.reasoning {
            if thinking_active {
                match thinking_mode {
                    ResolvedAnthropicThinkingMode::Budget => {
                        if let Ok(budget) = resolve_anthropic_budget_tokens(
                            reasoning,
                            request.call_spec.max_output_tokens,
                        ) {
                            body.insert(
                                "thinking".to_owned(),
                                json!({ "type": "enabled", "budget_tokens": budget }),
                            );
                        }
                    }
                    ResolvedAnthropicThinkingMode::Adaptive => {
                        body.insert("thinking".to_owned(), json!({ "type": "adaptive" }));
                        if let Some(effort) = &effort_plan.top_level_effort {
                            output_config
                                .insert("effort".to_owned(), json!(map_anthropic_effort(effort)));
                        }
                    }
                }
            } else if thinking_disabled {
                body.insert("thinking".to_owned(), json!({ "type": "disabled" }));
            }
        }
        if let Some(OutputFormat::JsonSchema(spec)) = &options.output_format
            && self.spec.anthropic_compat.supports_structured_output
        {
            output_config.insert(
                "format".to_owned(),
                json!({
                    "type": "json_schema",
                    "schema": spec.schema,
                }),
            );
        }
        if !output_config.is_empty() {
            body.insert("output_config".to_owned(), Value::Object(output_config));
        }
        if let Some(tier) = &options.hints.service_tier {
            match tier {
                ServiceTier::Auto => {
                    body.insert("service_tier".to_owned(), json!("auto"));
                }
                ServiceTier::Custom(raw) if raw == "standard_only" => {
                    body.insert("service_tier".to_owned(), json!("standard_only"));
                }
                _ => {}
            }
        }
        if let Some(user_id) = options.hints.metadata.get("user_id") {
            body.insert("metadata".to_owned(), json!({ "user_id": user_id }));
        }
        body.insert("stream".to_owned(), json!(true));
        if !system_blocks.is_empty() {
            body.insert("system".to_owned(), Value::Array(system_blocks));
        }
        body.insert("messages".to_owned(), Value::Array(encoded_messages));
        if !request.tools.is_empty() {
            let tools: Vec<Value> = request
                .tools
                .iter()
                .map(|tool| {
                    let mut entry = Map::new();
                    entry.insert("name".to_owned(), json!(tool.name));
                    entry.insert("description".to_owned(), json!(tool.description));
                    entry.insert("input_schema".to_owned(), tool.parameters_schema.clone());
                    if self.spec.anthropic_compat.supports_strict_tools
                        && let Some(strict) = tool.strict
                    {
                        entry.insert("strict".to_owned(), json!(strict));
                    }
                    Value::Object(entry)
                })
                .collect();
            body.insert("tools".to_owned(), Value::Array(tools));

            let disable_parallel = options.tools.parallel_tool_calls.map(|parallel| !parallel);
            match (&options.tools.choice, disable_parallel) {
                (Some(ToolChoice::None), _) => {
                    body.insert("tool_choice".to_owned(), json!({ "type": "none" }));
                }
                (Some(choice), dp) => {
                    let mut tc = Map::new();
                    match choice {
                        ToolChoice::Auto => {
                            tc.insert("type".to_owned(), json!("auto"));
                        }
                        ToolChoice::Required => {
                            tc.insert("type".to_owned(), json!("any"));
                        }
                        ToolChoice::Named { name } => {
                            tc.insert("type".to_owned(), json!("tool"));
                            tc.insert("name".to_owned(), json!(name));
                        }
                        ToolChoice::None => unreachable!(),
                    }
                    if let Some(disable) = dp {
                        tc.insert("disable_parallel_tool_use".to_owned(), json!(disable));
                    }
                    body.insert("tool_choice".to_owned(), Value::Object(tc));
                }
                (None, Some(disable)) => {
                    body.insert(
                        "tool_choice".to_owned(),
                        json!({
                            "type": "auto",
                            "disable_parallel_tool_use": disable,
                        }),
                    );
                }
                (None, None) => {}
            }
        }
        apply_extra_body(&mut body, &options.extensions.extra_body);
        let mut betas = Vec::new();
        if emitted_inline_effort {
            betas.push(ANTHROPIC_MID_CONVERSATION_EFFORT_BETA);
        }
        (Value::Object(body), betas)
    }
}

enum EncodedAnthropicMessage {
    Turn {
        role: &'static str,
        content: Vec<Value>,
    },
    EffortUpdate {
        effort: String,
    },
}

fn map_anthropic_effort(effort: &ReasoningEffort) -> &str {
    match effort {
        ReasoningEffort::Minimal | ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High | ReasoningEffort::XHigh => "high",
        ReasoningEffort::Max => "max",
        ReasoningEffort::Custom(raw) => raw.as_str(),
        ReasoningEffort::None => "low",
    }
}

fn cache_control_marker(retention: Option<&CacheRetention>) -> Option<Value> {
    match retention? {
        CacheRetention::None => None,
        CacheRetention::Short | CacheRetention::Custom(_) => Some(json!({ "type": "ephemeral" })),
        CacheRetention::Long => Some(json!({ "type": "ephemeral", "ttl": "1h" })),
    }
}

fn attach_cache_control(blocks: &mut [Value], cache_control: &Value) {
    if let Some(Value::Object(obj)) = blocks.last_mut() {
        obj.insert("cache_control".to_owned(), cache_control.clone());
    }
}

impl ModelProvider for AnthropicMessagesProvider {
    fn provider_id(&self) -> &str {
        &self.provider_id
    }

    fn protocol_family(&self) -> ModelProtocolFamily {
        ModelProtocolFamily::AnthropicMessages
    }

    fn resolve_call(&self, request: ModelCallRequest) -> Result<ModelCallSpec, LlmError> {
        resolve_call_with_defaults(
            &self.provider_id,
            ModelProtocolFamily::AnthropicMessages,
            &self.spec,
            request,
        )
    }

    fn stream_call<'a>(
        &'a self,
        request: &'a ModelRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Box<dyn ModelStream>, LlmError>> {
        Box::pin(async move {
            validate_tool_choice_against_tools(&request.call_spec.options, &request.tools)?;
            validate_strict_tools_support(
                self.spec.unsupported_option_policy,
                self.spec.anthropic_compat.supports_strict_tools,
                &request.tools,
                "Anthropic Messages",
            )?;
            let mut headers = vec![
                (
                    "x-api-key".to_owned(),
                    self.spec.api_key.expose().to_owned(),
                ),
                (
                    "anthropic-version".to_owned(),
                    self.spec.anthropic_compat.anthropic_version.clone(),
                ),
                ("Content-Type".to_owned(), "application/json".to_owned()),
                ("Accept".to_owned(), "text/event-stream".to_owned()),
            ];
            headers.extend(merge_http_headers(
                &self.spec.default_headers,
                &request.call_spec.options.extensions.extra_headers,
            ));
            let (body, betas) = self.build_wire_payload_with_betas(request);
            for beta in betas {
                merge_anthropic_beta_header(&mut headers, beta);
            }
            let http_req = HttpStreamRequest {
                url: format!("{}/messages", self.spec.base_url),
                headers,
                body,
            };
            open_sse_stream(
                self.transport.as_ref(),
                http_req,
                cancel,
                Duration::from_millis(self.spec.stream_idle_timeout_ms),
                AnthropicSseParser::default(),
            )
            .await
        })
    }
}

#[derive(Default)]
struct PendingThinkingBlock {
    thinking: String,
    signature: String,
}

#[derive(Default)]
struct AnthropicSseParser {
    tool_blocks: BTreeMap<usize, ToolCallId>,
    thinking_blocks: BTreeMap<usize, PendingThinkingBlock>,
    input_tokens: u64,
    cached_input_tokens: Option<u64>,
    output_tokens: u64,
    usage_seen: bool,
    pending_finish_reason: Option<FinishReason>,
    saw_tool_calls: bool,
    done_emitted: bool,
}

fn flush_thinking_block(
    block: PendingThinkingBlock,
    chunks: &mut Vec<StreamChunk>,
) -> Result<(), LlmError> {
    if block.signature.is_empty() {
        return Ok(());
    }
    let payload_json = serde_json::to_string(&json!({
        "thinking": block.thinking,
        "signature": block.signature,
    }))
    .map_err(|err| {
        LlmError::MalformedStream(format!(
            "failed to serialize Anthropic thinking block: {err}"
        ))
    })?;
    chunks.push(StreamChunk::ReasoningMetadata {
        wire_field: None,
        opaque: Some(OpaqueReasoning {
            format: ANTHROPIC_THINKING_BLOCK_FORMAT.to_owned(),
            payload_json,
        }),
    });
    Ok(())
}

impl SseEventParser for AnthropicSseParser {
    fn parse_event(&mut self, event: SseEvent) -> Result<Vec<StreamChunk>, LlmError> {
        let trimmed = event.data.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }

        let value: Value = serde_json::from_str(trimmed).map_err(|err| {
            LlmError::MalformedStream(format!("invalid JSON in Anthropic SSE: {err}"))
        })?;

        let event_type = value
            .get("type")
            .and_then(Value::as_str)
            .or(event.event.as_deref())
            .unwrap_or("");

        let mut chunks = Vec::new();
        match event_type {
            "ping" => {}
            "content_block_stop" => {
                let index_u64 = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                let index = usize::try_from(index_u64).map_err(|_| {
                    LlmError::MalformedStream(
                        "Anthropic content_block_stop index overflow".to_owned(),
                    )
                })?;
                if let Some(block) = self.thinking_blocks.remove(&index) {
                    flush_thinking_block(block, &mut chunks)?;
                }
            }
            "message_start" => {
                if let Some(id) = value
                    .get("message")
                    .and_then(|m| m.get("id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    chunks.push(StreamChunk::ResponseMetadata {
                        response_id: Some(id.to_owned()),
                    });
                }
                if let Some(usage) = value.get("message").and_then(|m| m.get("usage")) {
                    if let Some(inp) = usage.get("input_tokens").and_then(Value::as_u64) {
                        self.input_tokens = inp;
                        self.usage_seen = true;
                    }
                    if let Some(out) = usage.get("output_tokens").and_then(Value::as_u64) {
                        self.output_tokens = out;
                        self.usage_seen = true;
                    }
                    if let Some(cached) =
                        usage.get("cache_read_input_tokens").and_then(Value::as_u64)
                    {
                        self.cached_input_tokens = Some(cached);
                    }
                }
            }
            "content_block_start" => {
                let index_u64 = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                let index = usize::try_from(index_u64).map_err(|_| {
                    LlmError::MalformedStream("Anthropic content_block index overflow".to_owned())
                })?;
                if let Some(block) = value.get("content_block") {
                    match block.get("type").and_then(Value::as_str) {
                        Some("tool_use") => {
                            let raw_id =
                                block.get("id").and_then(Value::as_str).ok_or_else(|| {
                                    LlmError::MalformedStream(
                                        "Anthropic tool_use block missing id".to_owned(),
                                    )
                                })?;
                            let call_id = ToolCallId::new(raw_id).map_err(|err| {
                                LlmError::MalformedStream(format!(
                                    "invalid Anthropic tool_use id: {err}"
                                ))
                            })?;
                            let name = block.get("name").and_then(Value::as_str).map(str::to_owned);
                            self.tool_blocks.insert(index, call_id.clone());
                            self.saw_tool_calls = true;
                            chunks.push(StreamChunk::ToolCallDelta {
                                call_id,
                                name,
                                arguments_delta: String::new(),
                            });
                        }
                        Some("thinking") => {
                            let initial_thinking =
                                block.get("thinking").and_then(Value::as_str).unwrap_or("");
                            let initial_signature =
                                block.get("signature").and_then(Value::as_str).unwrap_or("");
                            self.thinking_blocks.insert(
                                index,
                                PendingThinkingBlock {
                                    thinking: initial_thinking.to_owned(),
                                    signature: initial_signature.to_owned(),
                                },
                            );
                            if !initial_thinking.is_empty() {
                                chunks.push(StreamChunk::ReasoningDelta {
                                    delta: initial_thinking.to_owned(),
                                });
                            }
                        }
                        Some("redacted_thinking") => {
                            if let Some(data) = block
                                .get("data")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                let payload_json = serde_json::to_string(&json!({ "data": data }))
                                    .map_err(|err| {
                                        LlmError::MalformedStream(format!(
                                            "failed to serialize redacted_thinking: {err}"
                                        ))
                                    })?;
                                chunks.push(StreamChunk::ReasoningMetadata {
                                    wire_field: None,
                                    opaque: Some(OpaqueReasoning {
                                        format: ANTHROPIC_REDACTED_THINKING_FORMAT.to_owned(),
                                        payload_json,
                                    }),
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
            "content_block_delta" => {
                let index_u64 = value.get("index").and_then(Value::as_u64).unwrap_or(0);
                let index = usize::try_from(index_u64).map_err(|_| {
                    LlmError::MalformedStream("Anthropic delta index overflow".to_owned())
                })?;
                if let Some(delta) = value.get("delta") {
                    let delta_type = delta.get("type").and_then(Value::as_str).unwrap_or("");
                    match delta_type {
                        "text_delta" => {
                            if let Some(text) = delta
                                .get("text")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                chunks.push(StreamChunk::TextDelta {
                                    delta: text.to_owned(),
                                });
                            }
                        }
                        "thinking_delta" => {
                            if let Some(thinking) = delta
                                .get("thinking")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                self.thinking_blocks
                                    .entry(index)
                                    .or_default()
                                    .thinking
                                    .push_str(thinking);
                                chunks.push(StreamChunk::ReasoningDelta {
                                    delta: thinking.to_owned(),
                                });
                            }
                        }
                        "signature_delta" => {
                            if let Some(signature) = delta
                                .get("signature")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                self.thinking_blocks
                                    .entry(index)
                                    .or_default()
                                    .signature
                                    .push_str(signature);
                            }
                        }
                        "input_json_delta" => {
                            let call_id = self.tool_blocks.get(&index).cloned().ok_or_else(|| {
                                LlmError::MalformedStream(format!(
                                    "Anthropic input_json_delta at index {index} before content_block_start"
                                ))
                            })?;
                            if let Some(partial) = delta
                                .get("partial_json")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                self.saw_tool_calls = true;
                                chunks.push(StreamChunk::ToolCallDelta {
                                    call_id,
                                    name: None,
                                    arguments_delta: partial.to_owned(),
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
            "message_delta" => {
                if let Some(reason) = value
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    self.pending_finish_reason = Some(map_anthropic_stop_reason(reason));
                }
                if let Some(out) = value
                    .get("usage")
                    .and_then(|u| u.get("output_tokens"))
                    .and_then(Value::as_u64)
                {
                    self.output_tokens = out;
                    self.usage_seen = true;
                }
            }
            "message_stop" => {
                let remaining = std::mem::take(&mut self.thinking_blocks);
                for (_, block) in remaining {
                    flush_thinking_block(block, &mut chunks)?;
                }
                if self.usage_seen {
                    chunks.push(StreamChunk::Usage(TokenUsage {
                        input_tokens: self.input_tokens,
                        output_tokens: self.output_tokens,
                        cached_input_tokens: self.cached_input_tokens,
                    }));
                }
                if !self.done_emitted {
                    self.done_emitted = true;
                    let finish_reason =
                        self.pending_finish_reason
                            .unwrap_or(if self.saw_tool_calls {
                                FinishReason::ToolCalls
                            } else {
                                FinishReason::Stop
                            });
                    chunks.push(StreamChunk::Done { finish_reason });
                }
            }
            "error" => {
                let error = value.get("error");
                let err_type = error.and_then(|e| e.get("type")).and_then(Value::as_str);
                let message = error
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("Anthropic SSE stream reported error")
                    .to_owned();
                return Err(crate::transport::classify_stream_error_event(
                    &[err_type],
                    message,
                ));
            }
            _ => {}
        }

        Ok(chunks)
    }
}

fn map_anthropic_stop_reason(reason: &str) -> FinishReason {
    match reason {
        "tool_use" => FinishReason::ToolCalls,
        "max_tokens" => FinishReason::Length,
        "refusal" => FinishReason::ContentFilter,
        _ => FinishReason::Stop,
    }
}

#[cfg(test)]
mod tests {
    use hameo_llm::ContentPart;
    use hameo_llm::Message;
    use hameo_llm::ModelCallRequest;
    use hameo_llm::ModelProtocolFamily;
    use hameo_llm::ModelProvider;
    use hameo_llm::ModelRequest;
    use hameo_llm::Role;
    use hameo_protocol::ToolCallId;

    use super::AnthropicMessagesProvider;
    use crate::config::ProviderEndpointRequest;
    use crate::openai_chat::OpenAiChatCompletionsProvider;
    use crate::openai_responses::OpenAiResponsesProvider;

    #[test]
    fn all_three_provider_families_resolve_and_format() {
        let mut req_cfg =
            ProviderEndpointRequest::new("https://api.example.com/v1", "test-model", "sk-test");
        req_cfg.default_max_output_tokens = Some(2048);
        let spec = req_cfg.resolve().expect("resolve spec");

        let responses = OpenAiResponsesProvider::new("openai-responses", spec.clone());
        let chat = OpenAiChatCompletionsProvider::new("openai-chat", spec.clone());
        let anthropic = AnthropicMessagesProvider::new("anthropic", spec);

        assert_eq!(
            responses.protocol_family(),
            ModelProtocolFamily::OpenAiResponses
        );
        assert_eq!(
            chat.protocol_family(),
            ModelProtocolFamily::OpenAiChatCompletions
        );
        assert_eq!(
            anthropic.protocol_family(),
            ModelProtocolFamily::AnthropicMessages
        );

        let call_spec = anthropic
            .resolve_call(ModelCallRequest::for_provider("anthropic", "").with_temperature(0.2))
            .expect("resolve anthropic call");
        assert_eq!(call_spec.model, "test-model");
        assert_eq!(call_spec.max_output_tokens, 2048);

        let call_1 = ToolCallId::new("call-1").expect("c1");
        let call_2 = ToolCallId::new("call-2").expect("c2");
        let req = ModelRequest {
            call_spec,
            messages: vec![
                Message::text(Role::System, "be concise"),
                Message::text(Role::User, "hi"),
                Message {
                    role: Role::Assistant,
                    parts: vec![
                        ContentPart::ToolCall {
                            call_id: call_1.clone(),
                            name: "t1".to_owned(),
                            arguments_json: "{\"a\":1}".to_owned(),
                        },
                        ContentPart::ToolCall {
                            call_id: call_2.clone(),
                            name: "t2".to_owned(),
                            arguments_json: "{\"b\":2}".to_owned(),
                        },
                    ],
                },
                Message {
                    role: Role::Tool,
                    parts: vec![ContentPart::ToolResult {
                        call_id: call_1,
                        content: "r1".to_owned(),
                        parts: Vec::new(),
                        is_error: false,
                    }],
                },
                Message {
                    role: Role::Tool,
                    parts: vec![ContentPart::ToolResult {
                        call_id: call_2,
                        content: "r2".to_owned(),
                        parts: Vec::new(),
                        is_error: true,
                    }],
                },
            ],
            tools: Vec::new(),
        };

        let ant_payload = anthropic.build_wire_payload(&req);
        assert_eq!(ant_payload["stream"], true);
        // Adjacent Role::Tool messages are merged into a single Anthropic user message.
        assert_eq!(ant_payload["messages"].as_array().map(Vec::len), Some(3));
        assert_eq!(
            ant_payload["messages"][2]["content"]
                .as_array()
                .map(Vec::len),
            Some(2)
        );
        assert!(ant_payload.get("tools").is_none());

        let resp_payload = responses.build_wire_payload(&req);
        assert_eq!(resp_payload["stream"], true);
        assert_eq!(resp_payload["input"][1]["role"], "user");
        assert_eq!(resp_payload["input"][2]["type"], "function_call");
        assert_eq!(resp_payload["input"][4]["type"], "function_call_output");

        let chat_payload = chat.build_wire_payload(&req);
        assert_eq!(chat_payload["stream"], true);
        assert_eq!(chat_payload["stream_options"]["include_usage"], true);
        assert_eq!(
            chat_payload["messages"][2]["tool_calls"]
                .as_array()
                .map(Vec::len),
            Some(2)
        );
        assert_eq!(chat_payload["messages"][3]["role"], "tool");
    }
}
