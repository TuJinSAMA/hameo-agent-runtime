use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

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
use hameo_llm::ReasoningConfig;
use hameo_llm::Role;
use hameo_llm::StreamChunk;
use hameo_llm::TokenUsage;
use hameo_llm::ToolChoice;
use hameo_llm::render_tool_result_plain_text;
use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_protocol::ToolCallId;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;

use crate::compat::CHAT_REASONING_DETAILS_FORMAT;
use crate::compat::CHAT_REASONING_OPAQUE_FORMAT;
use crate::compat::ChatStructuredOutputMode;
use crate::compat::DeveloperRoleMode;
use crate::compat::EmptyAssistantContentMode;
use crate::compat::MaxTokensField;
use crate::compat::OpenAiChatCompatSpec;
use crate::compat::ReasoningReplayPolicy;
use crate::compat::ThinkingRequestFormat;
use crate::config::ProviderEndpointSpec;
use crate::config::apply_extra_body;
use crate::config::is_reasoning_active;
use crate::config::is_reasoning_disabled;
use crate::config::merge_http_headers;
use crate::config::resolve_call_with_defaults;
use crate::config::validate_strict_tools_support;
use crate::config::validate_tool_choice_against_tools;
use crate::sse::SseEvent;
use crate::sse::SseEventParser;
use crate::transport::HttpStreamRequest;
use crate::transport::HttpTransport;
use crate::transport::ReqwestTransport;
use crate::transport::open_sse_stream;

/// Adapter implementing the OpenAI Chat Completions wire protocol seam.
#[derive(Clone)]
pub struct OpenAiChatCompletionsProvider {
    provider_id: String,
    spec: ProviderEndpointSpec,
    transport: Arc<dyn HttpTransport>,
}

impl fmt::Debug for OpenAiChatCompletionsProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiChatCompletionsProvider")
            .field("provider_id", &self.provider_id)
            .field("spec", &self.spec)
            .finish_non_exhaustive()
    }
}

impl OpenAiChatCompletionsProvider {
    /// Constructs a new OpenAI Chat Completions adapter from a resolved endpoint spec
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

    /// Constructs a new OpenAI Chat Completions adapter with a custom [`HttpTransport`].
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

    /// Resolves the Chat Completions compatibility specification for a specific `model`.
    #[must_use]
    pub fn resolve_compat(&self, model: &str) -> OpenAiChatCompatSpec {
        self.spec.resolve_chat_compat(model)
    }

    /// Translates a vendor-neutral [`ModelRequest`] into a Chat Completions JSON payload.
    #[must_use]
    pub fn build_wire_payload(&self, request: &ModelRequest) -> Value {
        let compat = self.spec.resolve_chat_compat(&request.call_spec.model);
        let mut messages = Vec::new();

        for msg in &request.messages {
            if msg.as_effort_change().is_some() {
                continue;
            }
            match msg.role {
                Role::System | Role::Developer | Role::User => {
                    let role = match msg.role {
                        Role::System => "system",
                        Role::Developer => match compat.developer_role {
                            DeveloperRoleMode::Developer => "developer",
                            DeveloperRoleMode::System => "system",
                        },
                        Role::User => "user",
                        Role::Assistant | Role::Tool => unreachable!(),
                    };
                    let text = collect_text_parts(&msg.parts);
                    messages.push(json!({ "role": role, "content": text }));
                }
                Role::Assistant => {
                    let text = collect_text_parts(&msg.parts);
                    let tool_calls: Vec<Value> = msg
                        .parts
                        .iter()
                        .filter_map(|part| match part {
                            ContentPart::ToolCall {
                                call_id,
                                name,
                                arguments_json,
                            } => Some(json!({
                                "id": call_id,
                                "type": "function",
                                "function": {
                                    "name": name,
                                    "arguments": arguments_json,
                                }
                            })),
                            _ => None,
                        })
                        .collect();

                    let mut entry = Map::new();
                    entry.insert("role".to_owned(), json!("assistant"));
                    write_assistant_reasoning(&mut entry, &msg.parts, &compat);

                    if tool_calls.is_empty() {
                        entry.insert("content".to_owned(), json!(text));
                    } else {
                        if text.is_empty() {
                            let empty_val = match compat.empty_assistant_tool_content {
                                EmptyAssistantContentMode::Null => Value::Null,
                                EmptyAssistantContentMode::EmptyString => json!(""),
                            };
                            entry.insert("content".to_owned(), empty_val);
                        } else {
                            entry.insert("content".to_owned(), json!(text));
                        }
                        entry.insert("tool_calls".to_owned(), Value::Array(tool_calls));
                    }
                    messages.push(Value::Object(entry));
                }
                Role::Tool => {
                    for part in &msg.parts {
                        if let ContentPart::ToolResult {
                            call_id,
                            content,
                            parts,
                            ..
                        } = part
                        {
                            messages.push(json!({
                                "role": "tool",
                                "tool_call_id": call_id,
                                "content": render_tool_result_plain_text(content, parts),
                            }));
                        }
                    }
                }
            }
        }

        let options = &request.call_spec.options;
        let mut body = Map::new();
        body.insert("model".to_owned(), json!(request.call_spec.model));
        let max_tokens_key = match compat.max_tokens_field {
            MaxTokensField::MaxTokens => "max_tokens",
            MaxTokensField::MaxCompletionTokens => "max_completion_tokens",
        };
        body.insert(
            max_tokens_key.to_owned(),
            json!(request.call_spec.max_output_tokens),
        );
        if let Some(temperature) = options.sampling.temperature {
            body.insert("temperature".to_owned(), json!(temperature));
        }
        if let Some(top_p) = options.sampling.top_p {
            body.insert("top_p".to_owned(), json!(top_p));
        }
        if compat.supports_top_k
            && let Some(top_k) = options.sampling.top_k
        {
            body.insert("top_k".to_owned(), json!(top_k));
        }
        if let Some(seed) = options.sampling.seed {
            body.insert("seed".to_owned(), json!(seed));
        }
        if !options.sampling.stop_sequences.is_empty() {
            body.insert("stop".to_owned(), json!(options.sampling.stop_sequences));
        }
        if let Some(presence_penalty) = options.sampling.presence_penalty {
            body.insert("presence_penalty".to_owned(), json!(presence_penalty));
        }
        if let Some(frequency_penalty) = options.sampling.frequency_penalty {
            body.insert("frequency_penalty".to_owned(), json!(frequency_penalty));
        }
        if let Some(reasoning) = &options.reasoning {
            write_chat_reasoning_options(&mut body, reasoning, &compat);
        }
        if compat.supports_prompt_cache_key
            && let Some(cache_key) = &options.hints.prompt_cache_key
        {
            body.insert("prompt_cache_key".to_owned(), json!(cache_key));
        }
        if compat.supports_service_tier
            && let Some(tier) = &options.hints.service_tier
        {
            body.insert("service_tier".to_owned(), json!(tier.as_str()));
        }
        if compat.supports_metadata && !options.hints.metadata.is_empty() {
            body.insert("metadata".to_owned(), json!(options.hints.metadata));
        }
        body.insert("stream".to_owned(), json!(true));
        if compat.include_stream_usage {
            body.insert(
                "stream_options".to_owned(),
                json!({ "include_usage": true }),
            );
        }
        body.insert("messages".to_owned(), Value::Array(messages));
        if !request.tools.is_empty() {
            let tools: Vec<Value> = request
                .tools
                .iter()
                .map(|tool| {
                    let mut function = Map::new();
                    function.insert("name".to_owned(), json!(tool.name));
                    function.insert("description".to_owned(), json!(tool.description));
                    function.insert("parameters".to_owned(), tool.parameters_schema.clone());
                    if compat.supports_strict_tools
                        && let Some(strict) = tool.strict
                    {
                        function.insert("strict".to_owned(), json!(strict));
                    }
                    json!({
                        "type": "function",
                        "function": Value::Object(function),
                    })
                })
                .collect();
            body.insert("tools".to_owned(), Value::Array(tools));
            if let Some(choice) = &options.tools.choice {
                let wire_choice = match choice {
                    ToolChoice::Auto => json!("auto"),
                    ToolChoice::None => json!("none"),
                    ToolChoice::Required => json!("required"),
                    ToolChoice::Named { name } => json!({
                        "type": "function",
                        "function": { "name": name },
                    }),
                };
                body.insert("tool_choice".to_owned(), wire_choice);
            }
            if let Some(parallel) = options.tools.parallel_tool_calls {
                body.insert("parallel_tool_calls".to_owned(), json!(parallel));
            }
        }
        if let Some(output_format) = &options.output_format {
            match output_format {
                OutputFormat::Text => {
                    if compat.structured_output_mode != ChatStructuredOutputMode::Unsupported {
                        body.insert("response_format".to_owned(), json!({ "type": "text" }));
                    }
                }
                OutputFormat::JsonObject => {
                    if compat.structured_output_mode != ChatStructuredOutputMode::Unsupported {
                        body.insert(
                            "response_format".to_owned(),
                            json!({ "type": "json_object" }),
                        );
                    }
                }
                OutputFormat::JsonSchema(spec) => {
                    if compat.structured_output_mode == ChatStructuredOutputMode::JsonSchema {
                        let mut js = Map::new();
                        js.insert("name".to_owned(), json!(spec.name));
                        if let Some(desc) = &spec.description {
                            js.insert("description".to_owned(), json!(desc));
                        }
                        js.insert("schema".to_owned(), spec.schema.clone());
                        if let Some(strict) = spec.strict {
                            js.insert("strict".to_owned(), json!(strict));
                        }
                        body.insert(
                            "response_format".to_owned(),
                            json!({
                                "type": "json_schema",
                                "json_schema": Value::Object(js),
                            }),
                        );
                    }
                }
            }
        }
        apply_extra_body(&mut body, &options.extensions.extra_body);
        Value::Object(body)
    }
}

fn write_chat_reasoning_options(
    body: &mut Map<String, Value>,
    reasoning: &ReasoningConfig,
    compat: &OpenAiChatCompatSpec,
) {
    let active = is_reasoning_active(Some(reasoning));
    let disabled = is_reasoning_disabled(Some(reasoning));

    match compat.thinking_format {
        ThinkingRequestFormat::None => {}
        ThinkingRequestFormat::OpenAiReasoningEffort => {
            if let Some(effort) = &reasoning.effort {
                body.insert("reasoning_effort".to_owned(), json!(effort.as_str()));
            } else if disabled {
                body.insert("reasoning_effort".to_owned(), json!("none"));
            } else if reasoning.enabled == Some(true) {
                body.insert("reasoning_effort".to_owned(), json!("medium"));
            }
        }
        ThinkingRequestFormat::ThinkingObject => {
            if active {
                body.insert("thinking".to_owned(), json!({ "type": "enabled" }));
            } else if disabled {
                body.insert("thinking".to_owned(), json!({ "type": "disabled" }));
            }
        }
        ThinkingRequestFormat::ThinkingWithBudgetObject => {
            if active {
                let mut thinking = Map::new();
                thinking.insert("type".to_owned(), json!("enabled"));
                if let Some(budget) = reasoning.budget_tokens {
                    thinking.insert("budget_tokens".to_owned(), json!(budget));
                }
                body.insert("thinking".to_owned(), Value::Object(thinking));
            } else if disabled {
                body.insert("thinking".to_owned(), json!({ "type": "disabled" }));
            }
        }
        ThinkingRequestFormat::EnableThinkingFlag => {
            if active {
                body.insert("enable_thinking".to_owned(), json!(true));
            } else if disabled {
                body.insert("enable_thinking".to_owned(), json!(false));
            }
        }
        ThinkingRequestFormat::ChatTemplateEnableThinking => {
            if active {
                body.insert(
                    "chat_template_kwargs".to_owned(),
                    json!({ "enable_thinking": true }),
                );
            } else if disabled {
                body.insert(
                    "chat_template_kwargs".to_owned(),
                    json!({ "enable_thinking": false }),
                );
            }
        }
        ThinkingRequestFormat::OpenRouterReasoning => {
            let mut obj = Map::new();
            if disabled {
                obj.insert("enabled".to_owned(), json!(false));
            } else {
                if let Some(effort) = &reasoning.effort {
                    obj.insert("effort".to_owned(), json!(effort.as_str()));
                }
                if let Some(budget) = reasoning.budget_tokens {
                    obj.insert("max_tokens".to_owned(), json!(budget));
                }
                if obj.is_empty() && reasoning.enabled == Some(true) {
                    obj.insert("enabled".to_owned(), json!(true));
                }
            }
            if !obj.is_empty() {
                body.insert("reasoning".to_owned(), Value::Object(obj));
            }
        }
    }

    if let Some(budget_field) = compat.thinking_budget_field.as_deref()
        && let Some(budget) = reasoning.budget_tokens
    {
        body.insert(budget_field.to_owned(), json!(budget));
    }
}

fn write_assistant_reasoning(
    entry: &mut Map<String, Value>,
    parts: &[ContentPart],
    compat: &OpenAiChatCompatSpec,
) {
    if compat.reasoning_replay == ReasoningReplayPolicy::Disabled {
        return;
    }

    let mut reasoning_segments: Vec<&str> = Vec::new();
    let mut observed_field: Option<&str> = None;
    let mut details_items: Vec<Value> = Vec::new();
    let mut opaque_value: Option<Value> = None;

    for part in parts {
        if let ContentPart::Reasoning { text, meta } = part {
            if !text.is_empty() {
                reasoning_segments.push(text.as_str());
            }
            if let Some(meta) = meta {
                if observed_field.is_none() {
                    observed_field = meta.wire_field.as_deref().filter(|s| !s.trim().is_empty());
                }
                if compat.replay_structured_reasoning {
                    for item in &meta.opaque {
                        if item.format == CHAT_REASONING_DETAILS_FORMAT {
                            if let Ok(val) = serde_json::from_str::<Value>(&item.payload_json) {
                                match val {
                                    Value::Array(arr) => details_items.extend(arr),
                                    other @ Value::Object(_) => details_items.push(other),
                                    _ => {}
                                }
                            }
                        } else if item.format == CHAT_REASONING_OPAQUE_FORMAT
                            && let Ok(val) = serde_json::from_str::<Value>(&item.payload_json)
                        {
                            opaque_value = Some(val);
                        }
                    }
                }
            }
        }
    }

    let reasoning = reasoning_segments.concat();
    let emit_textual =
        compat.reasoning_replay == ReasoningReplayPolicy::RequireField || !reasoning.is_empty();
    if emit_textual {
        let field = compat.outbound_reasoning_field(observed_field);
        entry.insert(field.to_owned(), json!(reasoning));
    }
    if !details_items.is_empty() {
        entry.insert("reasoning_details".to_owned(), Value::Array(details_items));
    }
    if let Some(opaque) = opaque_value {
        entry.insert("reasoning_opaque".to_owned(), opaque);
    }
}

fn collect_text_parts(parts: &[ContentPart]) -> String {
    parts
        .iter()
        .filter_map(|part| match part {
            ContentPart::Text { text } => Some(text.clone()),
            ContentPart::Evidence(ev) => Some(ev.to_placeholder_text()),
            ContentPart::Reasoning { .. }
            | ContentPart::ToolCall { .. }
            | ContentPart::ToolResult { .. }
            | ContentPart::EffortChange { .. } => None,
        })
        .collect::<Vec<String>>()
        .join("\n")
}

impl ModelProvider for OpenAiChatCompletionsProvider {
    fn provider_id(&self) -> &str {
        &self.provider_id
    }

    fn protocol_family(&self) -> ModelProtocolFamily {
        ModelProtocolFamily::OpenAiChatCompletions
    }

    fn resolve_call(&self, request: ModelCallRequest) -> Result<ModelCallSpec, LlmError> {
        resolve_call_with_defaults(
            &self.provider_id,
            ModelProtocolFamily::OpenAiChatCompletions,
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
            let compat = self.spec.resolve_chat_compat(&request.call_spec.model);
            validate_strict_tools_support(
                self.spec.unsupported_option_policy,
                compat.supports_strict_tools,
                &request.tools,
                "OpenAI Chat Completions",
            )?;
            let mut headers = vec![
                (
                    "Authorization".to_owned(),
                    format!("Bearer {}", self.spec.api_key.expose()),
                ),
                ("Content-Type".to_owned(), "application/json".to_owned()),
                ("Accept".to_owned(), "text/event-stream".to_owned()),
            ];
            headers.extend(merge_http_headers(
                &self.spec.default_headers,
                &request.call_spec.options.extensions.extra_headers,
            ));
            let http_req = HttpStreamRequest {
                url: format!("{}/chat/completions", self.spec.base_url),
                headers,
                body: self.build_wire_payload(request),
            };
            open_sse_stream(
                self.transport.as_ref(),
                http_req,
                cancel,
                Duration::from_millis(self.spec.stream_idle_timeout_ms),
                ChatCompletionsSseParser::new(compat),
            )
            .await
        })
    }
}

struct ChatCompletionsSseParser {
    compat: OpenAiChatCompatSpec,
    response_id_emitted: bool,
    observed_reasoning_field: Option<String>,
    reasoning_opaque: Option<String>,
    reasoning_details: Vec<Value>,
    tool_calls_by_index: BTreeMap<usize, ToolCallId>,
    saw_tool_calls: bool,
    pending_finish_reason: Option<FinishReason>,
    done_emitted: bool,
}

impl ChatCompletionsSseParser {
    fn new(compat: OpenAiChatCompatSpec) -> Self {
        Self {
            compat,
            response_id_emitted: false,
            observed_reasoning_field: None,
            reasoning_opaque: None,
            reasoning_details: Vec::new(),
            tool_calls_by_index: BTreeMap::new(),
            saw_tool_calls: false,
            pending_finish_reason: None,
            done_emitted: false,
        }
    }

    fn finalize_done(&mut self, chunks: &mut Vec<StreamChunk>) -> Result<(), LlmError> {
        if self.done_emitted {
            return Ok(());
        }
        self.done_emitted = true;
        if let Some(opaque) = self.reasoning_opaque.take().filter(|s| !s.is_empty()) {
            let payload_json = serde_json::to_string(&Value::String(opaque)).map_err(|err| {
                LlmError::MalformedStream(format!("failed to serialize reasoning_opaque: {err}"))
            })?;
            chunks.push(StreamChunk::ReasoningMetadata {
                wire_field: None,
                opaque: Some(OpaqueReasoning {
                    format: CHAT_REASONING_OPAQUE_FORMAT.to_owned(),
                    payload_json,
                }),
            });
        }
        if !self.reasoning_details.is_empty() {
            let details = std::mem::take(&mut self.reasoning_details);
            let payload_json = serde_json::to_string(&Value::Array(details)).map_err(|err| {
                LlmError::MalformedStream(format!("failed to serialize reasoning_details: {err}"))
            })?;
            chunks.push(StreamChunk::ReasoningMetadata {
                wire_field: None,
                opaque: Some(OpaqueReasoning {
                    format: CHAT_REASONING_DETAILS_FORMAT.to_owned(),
                    payload_json,
                }),
            });
        }
        let finish_reason = self
            .pending_finish_reason
            .unwrap_or(if self.saw_tool_calls {
                FinishReason::ToolCalls
            } else {
                FinishReason::Stop
            });
        chunks.push(StreamChunk::Done { finish_reason });
        Ok(())
    }

    fn extract_reasoning_delta(&mut self, delta: &Value, chunks: &mut Vec<StreamChunk>) {
        let mut textual_matched_in_delta = false;
        if let Some(locked_field) = self.observed_reasoning_field.as_deref() {
            if let Some(reasoning) = delta
                .get(locked_field)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                textual_matched_in_delta = true;
                chunks.push(StreamChunk::ReasoningDelta {
                    delta: reasoning.to_owned(),
                });
            }
        } else {
            for candidate in self.compat.inbound_reasoning_fields() {
                if let Some(reasoning) = delta
                    .get(candidate)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let locked = candidate.to_owned();
                    self.observed_reasoning_field = Some(locked.clone());
                    textual_matched_in_delta = true;
                    chunks.push(StreamChunk::ReasoningMetadata {
                        wire_field: Some(locked),
                        opaque: None,
                    });
                    chunks.push(StreamChunk::ReasoningDelta {
                        delta: reasoning.to_owned(),
                    });
                    break;
                }
            }
        }

        if let Some(opaque) = delta
            .get("reasoning_opaque")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            self.reasoning_opaque
                .get_or_insert_with(String::new)
                .push_str(opaque);
        }

        if let Some(details) = delta.get("reasoning_details").and_then(Value::as_array) {
            let mut detail_text = String::new();
            for item in details {
                merge_reasoning_detail(&mut self.reasoning_details, item);
                if !textual_matched_in_delta
                    && item.get("type").and_then(Value::as_str) == Some("reasoning.text")
                    && let Some(text) = item
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                {
                    detail_text.push_str(text);
                }
            }
            if !detail_text.is_empty() {
                chunks.push(StreamChunk::ReasoningDelta { delta: detail_text });
            }
        }
    }
}

fn merge_reasoning_detail(acc: &mut Vec<Value>, incoming: &Value) {
    if let (Some(Value::Object(prev)), Some(in_obj)) = (acc.last_mut(), incoming.as_object()) {
        let same_block = prev.get("type") == in_obj.get("type")
            && prev.get("index") == in_obj.get("index")
            && prev.get("id") == in_obj.get("id");
        if same_block {
            for key in ["text", "summary", "data"] {
                if let Some(addition) = in_obj.get(key).and_then(Value::as_str) {
                    match prev.get_mut(key) {
                        Some(Value::String(existing)) => existing.push_str(addition),
                        _ => {
                            prev.insert(key.to_owned(), Value::String(addition.to_owned()));
                        }
                    }
                }
            }
            for (key, val) in in_obj {
                if matches!(key.as_str(), "text" | "summary" | "data") || val.is_null() {
                    continue;
                }
                if key == "signature" {
                    if val.as_str().is_some_and(|s| !s.is_empty()) {
                        prev.insert(key.clone(), val.clone());
                    }
                } else if !prev.contains_key(key) {
                    prev.insert(key.clone(), val.clone());
                }
            }
            return;
        }
    }
    acc.push(incoming.clone());
}

impl SseEventParser for ChatCompletionsSseParser {
    fn parse_event(&mut self, event: SseEvent) -> Result<Vec<StreamChunk>, LlmError> {
        let trimmed = event.data.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        if trimmed == "[DONE]" {
            let mut chunks = Vec::new();
            self.finalize_done(&mut chunks)?;
            return Ok(chunks);
        }

        let value: Value = serde_json::from_str(trimmed).map_err(|err| {
            LlmError::MalformedStream(format!("invalid JSON in Chat Completions SSE: {err}"))
        })?;

        if let Some(error) = value.get("error")
            && !error.is_null()
        {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Chat Completions stream reported error")
                .to_owned();
            let code = error.get("code").and_then(Value::as_str);
            let err_type = error.get("type").and_then(Value::as_str);
            return Err(crate::transport::classify_stream_error_event(
                &[code, err_type],
                message,
            ));
        }

        let mut chunks = Vec::new();

        if !self.response_id_emitted
            && let Some(id) = value
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        {
            self.response_id_emitted = true;
            chunks.push(StreamChunk::ResponseMetadata {
                response_id: Some(id.to_owned()),
            });
        }

        if let Some(choice) = value
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
        {
            if let Some(delta) = choice.get("delta") {
                self.extract_reasoning_delta(delta, &mut chunks);

                if let Some(content) = delta
                    .get("content")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    chunks.push(StreamChunk::TextDelta {
                        delta: content.to_owned(),
                    });
                }

                if let Some(refusal) = delta
                    .get("refusal")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    chunks.push(StreamChunk::RefusalDelta {
                        delta: refusal.to_owned(),
                    });
                }

                if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
                    for tc in tool_calls {
                        let index_u64 = tc.get("index").and_then(Value::as_u64).unwrap_or(0);
                        let index = usize::try_from(index_u64).map_err(|_| {
                            LlmError::MalformedStream("tool_call index overflow".to_owned())
                        })?;

                        if let Some(raw_id) = tc
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            let parsed_id = ToolCallId::new(raw_id).map_err(|err| {
                                LlmError::MalformedStream(format!("invalid tool_call id: {err}"))
                            })?;
                            self.tool_calls_by_index.insert(index, parsed_id);
                        }

                        let call_id = self
                            .tool_calls_by_index
                            .get(&index)
                            .cloned()
                            .ok_or_else(|| {
                                LlmError::MalformedStream(format!(
                                    "Chat Completions tool_call delta at index {index} arrived before id"
                                ))
                            })?;

                        let function = tc.get("function");
                        let name = function
                            .and_then(|f| f.get("name"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        let arguments_delta = function
                            .and_then(|f| f.get("arguments"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();

                        if name.is_some() || !arguments_delta.is_empty() {
                            self.saw_tool_calls = true;
                            chunks.push(StreamChunk::ToolCallDelta {
                                call_id,
                                name,
                                arguments_delta,
                            });
                        }
                    }
                }
            }

            if let Some(reason_str) = choice.get("finish_reason").and_then(Value::as_str) {
                // Defer emitting `Done` until trailing `usage` / `[DONE]` arrives.
                self.pending_finish_reason = Some(map_chat_finish_reason(reason_str));
            }
        }

        if let Some(usage) = value.get("usage").filter(|u| !u.is_null())
            && let Some(parsed) = parse_chat_usage(usage)
        {
            chunks.push(StreamChunk::Usage(parsed));
        }

        Ok(chunks)
    }

    fn finish(&mut self) -> Result<Vec<StreamChunk>, LlmError> {
        let mut chunks = Vec::new();
        if self.pending_finish_reason.is_some() && !self.done_emitted {
            self.finalize_done(&mut chunks)?;
        }
        Ok(chunks)
    }
}

fn map_chat_finish_reason(reason: &str) -> FinishReason {
    match reason {
        "tool_calls" | "function_call" => FinishReason::ToolCalls,
        "length" => FinishReason::Length,
        "content_filter" => FinishReason::ContentFilter,
        _ => FinishReason::Stop,
    }
}

fn parse_chat_usage(usage: &Value) -> Option<TokenUsage> {
    let input_tokens = usage.get("prompt_tokens").and_then(Value::as_u64)?;
    let output_tokens = usage.get("completion_tokens").and_then(Value::as_u64)?;
    let cached_input_tokens = usage
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64);
    Some(TokenUsage {
        input_tokens,
        output_tokens,
        cached_input_tokens,
    })
}
