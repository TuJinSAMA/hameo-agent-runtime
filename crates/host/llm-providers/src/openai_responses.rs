use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use hameo_llm::CacheRetention;
use hameo_llm::ContentPart;
use hameo_llm::ContinuationMode;
use hameo_llm::FinishReason;
use hameo_llm::LlmError;
use hameo_llm::ModelCallRequest;
use hameo_llm::ModelCallSpec;
use hameo_llm::ModelProtocolFamily;
use hameo_llm::ModelProvider;
use hameo_llm::ModelRequest;
use hameo_llm::ModelStream;
use hameo_llm::OutputFormat;
use hameo_llm::ReasoningSummaryMode;
use hameo_llm::Role;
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

use crate::config::ProviderEndpointSpec;
use crate::config::apply_extra_body;
use crate::config::is_reasoning_disabled;
use crate::config::merge_http_headers;
use crate::config::resolve_call_with_defaults;
use crate::config::resolve_effort_markers;
use crate::config::validate_tool_choice_against_tools;
use crate::continuation::ContinuationKey;
use crate::continuation::ContinuationPlan;
use crate::continuation::ResponsesContinuationStore;
use crate::continuation::canonical_invariant_fingerprint;
use crate::sse::SseEvent;
use crate::sse::SseEventParser;
use crate::transport::HttpStreamRequest;
use crate::transport::HttpTransport;
use crate::transport::ReqwestTransport;
use crate::transport::open_sse_stream;

/// Adapter implementing the OpenAI Responses wire protocol seam.
#[derive(Clone)]
pub struct OpenAiResponsesProvider {
    provider_id: String,
    spec: ProviderEndpointSpec,
    transport: Arc<dyn HttpTransport>,
    continuations: Arc<ResponsesContinuationStore>,
}

impl fmt::Debug for OpenAiResponsesProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiResponsesProvider")
            .field("provider_id", &self.provider_id)
            .field("spec", &self.spec)
            .finish_non_exhaustive()
    }
}

impl OpenAiResponsesProvider {
    /// Constructs a new OpenAI Responses adapter from a resolved endpoint configuration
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
            continuations: Arc::new(ResponsesContinuationStore::new()),
        }
    }

    /// Constructs a new OpenAI Responses adapter with a custom [`HttpTransport`].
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
            continuations: Arc::new(ResponsesContinuationStore::new()),
        }
    }

    /// Returns the resolved endpoint specification.
    #[must_use]
    pub const fn endpoint(&self) -> &ProviderEndpointSpec {
        &self.spec
    }

    /// Translates a vendor-neutral [`ModelRequest`] into an OpenAI Responses JSON payload.
    #[must_use]
    pub fn build_wire_payload(&self, request: &ModelRequest) -> Value {
        let options = &request.call_spec.options;
        let supports_inline_effort = self
            .spec
            .responses_compat
            .supports_mid_conversation_effort(&request.call_spec.model)
            && !is_reasoning_disabled(options.reasoning.as_ref());
        let current_effort = options.reasoning.as_ref().and_then(|r| r.effort.as_ref());
        let effort_plan =
            resolve_effort_markers(&request.messages, current_effort, supports_inline_effort);

        let mut input = Vec::new();

        for msg in &request.messages {
            if let Some((_, next_effort)) = msg.as_effort_change() {
                if effort_plan.keep_inline_markers
                    && let Some(eff) = next_effort
                {
                    let update_item = json!({
                        "type": "configuration_update",
                        "reasoning": { "effort": eff.as_str() },
                    });
                    let replace_last = input
                        .last()
                        .and_then(|v: &Value| v.get("type"))
                        .and_then(Value::as_str)
                        == Some("configuration_update");
                    if replace_last {
                        if let Some(last) = input.last_mut() {
                            *last = update_item;
                        }
                    } else {
                        input.push(update_item);
                    }
                }
                continue;
            }
            match msg.role {
                Role::System | Role::Developer | Role::User => {
                    let role = match msg.role {
                        Role::System => "system",
                        Role::Developer => "developer",
                        Role::User => "user",
                        Role::Assistant | Role::Tool => unreachable!(),
                    };
                    let content: Vec<Value> = msg
                        .parts
                        .iter()
                        .filter_map(|part| match part {
                            ContentPart::Text { text } => {
                                Some(json!({ "type": "input_text", "text": text }))
                            }
                            ContentPart::Evidence(ev) => Some(json!({
                                "type": "input_text",
                                "text": ev.to_placeholder_text(),
                            })),
                            ContentPart::Reasoning { .. }
                            | ContentPart::ToolCall { .. }
                            | ContentPart::ToolResult { .. }
                            | ContentPart::EffortChange { .. } => None,
                        })
                        .collect();
                    if !content.is_empty() {
                        input.push(json!({
                            "type": "message",
                            "role": role,
                            "content": content,
                        }));
                    }
                }
                Role::Assistant => {
                    let text_parts: Vec<Value> = msg
                        .parts
                        .iter()
                        .filter_map(|part| match part {
                            ContentPart::Text { text } => {
                                Some(json!({ "type": "output_text", "text": text }))
                            }
                            ContentPart::Evidence(ev) => Some(json!({
                                "type": "output_text",
                                "text": ev.to_placeholder_text(),
                            })),
                            ContentPart::Reasoning { .. }
                            | ContentPart::ToolCall { .. }
                            | ContentPart::ToolResult { .. }
                            | ContentPart::EffortChange { .. } => None,
                        })
                        .collect();
                    if !text_parts.is_empty() {
                        input.push(json!({
                            "type": "message",
                            "role": "assistant",
                            "content": text_parts,
                        }));
                    }
                    for part in &msg.parts {
                        if let ContentPart::ToolCall {
                            call_id,
                            name,
                            arguments_json,
                        } = part
                        {
                            input.push(json!({
                                "type": "function_call",
                                "call_id": call_id,
                                "name": name,
                                "arguments": arguments_json,
                            }));
                        }
                    }
                }
                Role::Tool => {
                    for part in &msg.parts {
                        if let ContentPart::ToolResult {
                            call_id,
                            content,
                            parts,
                            is_error,
                        } = part
                        {
                            let resolved = resolve_tool_result_parts(content, parts);
                            let output = if resolved.iter().any(ToolResultPart::is_image) {
                                let mut items =
                                    Vec::with_capacity(resolved.len() + usize::from(*is_error));
                                if *is_error {
                                    items.push(json!({
                                        "type": "input_text",
                                        "text": "[tool_error]",
                                    }));
                                }
                                for item in &resolved {
                                    match item {
                                        ToolResultPart::Text { text } => items.push(json!({
                                            "type": "input_text",
                                            "text": text,
                                        })),
                                        ToolResultPart::Evidence(ev) => items.push(json!({
                                            "type": "input_text",
                                            "text": ev.to_placeholder_text(),
                                        })),
                                        ToolResultPart::ImageBase64 { media_type, data } => items
                                            .push(json!({
                                                "type": "input_image",
                                                "image_url": format!("data:{media_type};base64,{data}"),
                                            })),
                                        ToolResultPart::ImageUrl { url } => items.push(json!({
                                            "type": "input_image",
                                            "image_url": url,
                                        })),
                                    }
                                }
                                Value::Array(items)
                            } else {
                                let plain = render_tool_result_plain_text(content, parts);
                                let formatted = if *is_error {
                                    format!("[tool_error] {plain}")
                                } else {
                                    plain
                                };
                                json!(formatted)
                            };
                            input.push(json!({
                                "type": "function_call_output",
                                "call_id": call_id,
                                "output": output,
                            }));
                        }
                    }
                }
            }
        }

        let mut body = Map::new();
        body.insert("model".to_owned(), json!(request.call_spec.model));
        body.insert(
            "max_output_tokens".to_owned(),
            json!(request.call_spec.max_output_tokens),
        );
        if let Some(temperature) = options.sampling.temperature {
            body.insert("temperature".to_owned(), json!(temperature));
        }
        if let Some(top_p) = options.sampling.top_p {
            body.insert("top_p".to_owned(), json!(top_p));
        }
        if let Some(reasoning) = &options.reasoning {
            let mut reasoning_obj = Map::new();
            if is_reasoning_disabled(Some(reasoning)) {
                reasoning_obj.insert("effort".to_owned(), json!("none"));
            } else {
                if let Some(effort) = &effort_plan.top_level_effort {
                    reasoning_obj.insert("effort".to_owned(), json!(effort.as_str()));
                } else if reasoning.enabled == Some(true) && !effort_plan.keep_inline_markers {
                    reasoning_obj.insert("effort".to_owned(), json!("medium"));
                }
                if let Some(summary) = &reasoning.summary
                    && *summary != ReasoningSummaryMode::Off
                {
                    reasoning_obj.insert("summary".to_owned(), json!(summary.as_str()));
                }
            }
            if !reasoning_obj.is_empty() {
                body.insert("reasoning".to_owned(), Value::Object(reasoning_obj));
            }
        }
        if let Some(store) = self.spec.responses_compat.store {
            body.insert("store".to_owned(), json!(store));
        }
        if self.spec.responses_compat.include_encrypted_reasoning {
            body.insert("include".to_owned(), json!(["reasoning.encrypted_content"]));
        }
        if let Some(cache_key) = &options.hints.prompt_cache_key {
            body.insert("prompt_cache_key".to_owned(), json!(cache_key));
        }
        if let Some(retention) = &options.hints.cache_retention {
            let wire_retention = match retention {
                CacheRetention::None => None,
                CacheRetention::Short => Some("in_memory"),
                CacheRetention::Long => Some("24h"),
                CacheRetention::Custom(raw) => Some(raw.as_str()),
            };
            if let Some(value) = wire_retention {
                body.insert("prompt_cache_retention".to_owned(), json!(value));
            }
        }
        if let Some(tier) = &options.hints.service_tier {
            body.insert("service_tier".to_owned(), json!(tier.as_str()));
        }
        if !options.hints.metadata.is_empty() {
            body.insert("metadata".to_owned(), json!(options.hints.metadata));
        }
        body.insert("stream".to_owned(), json!(true));
        body.insert("input".to_owned(), Value::Array(input));
        if !request.tools.is_empty() {
            let tools: Vec<Value> = request
                .tools
                .iter()
                .map(|tool| {
                    let mut entry = Map::new();
                    entry.insert("type".to_owned(), json!("function"));
                    entry.insert("name".to_owned(), json!(tool.name));
                    entry.insert("description".to_owned(), json!(tool.description));
                    entry.insert("parameters".to_owned(), tool.parameters_schema.clone());
                    if let Some(strict) = tool.strict {
                        entry.insert("strict".to_owned(), json!(strict));
                    }
                    Value::Object(entry)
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
                        "name": name,
                    }),
                };
                body.insert("tool_choice".to_owned(), wire_choice);
            }
            if let Some(parallel) = options.tools.parallel_tool_calls {
                body.insert("parallel_tool_calls".to_owned(), json!(parallel));
            }
        }
        if let Some(output_format) = &options.output_format {
            let format_val = match output_format {
                OutputFormat::Text => json!({ "type": "text" }),
                OutputFormat::JsonObject => json!({ "type": "json_object" }),
                OutputFormat::JsonSchema(spec) => {
                    let mut fmt_obj = Map::new();
                    fmt_obj.insert("type".to_owned(), json!("json_schema"));
                    fmt_obj.insert("name".to_owned(), json!(spec.name));
                    if let Some(desc) = &spec.description {
                        fmt_obj.insert("description".to_owned(), json!(desc));
                    }
                    fmt_obj.insert("schema".to_owned(), spec.schema.clone());
                    if let Some(strict) = spec.strict {
                        fmt_obj.insert("strict".to_owned(), json!(strict));
                    }
                    Value::Object(fmt_obj)
                }
            };
            body.insert("text".to_owned(), json!({ "format": format_val }));
        }
        if let Some(continuation) = &options.continuation {
            match &continuation.mode {
                ContinuationMode::Stateless | ContinuationMode::AutoChain => {}
                ContinuationMode::ResumeFrom { response_id } => {
                    body.insert("previous_response_id".to_owned(), json!(response_id));
                }
                ContinuationMode::Conversation { conversation_id } => {
                    body.insert("conversation".to_owned(), json!(conversation_id));
                }
            }
        }
        apply_extra_body(&mut body, &options.extensions.extra_body);
        Value::Object(body)
    }
}

impl ModelProvider for OpenAiResponsesProvider {
    fn provider_id(&self) -> &str {
        &self.provider_id
    }

    fn protocol_family(&self) -> ModelProtocolFamily {
        ModelProtocolFamily::OpenAiResponses
    }

    fn resolve_call(&self, request: ModelCallRequest) -> Result<ModelCallSpec, LlmError> {
        resolve_call_with_defaults(
            &self.provider_id,
            ModelProtocolFamily::OpenAiResponses,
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
            if self.spec.responses_compat.store == Some(false)
                && request
                    .call_spec
                    .options
                    .continuation
                    .as_ref()
                    .is_some_and(|c| c.mode != ContinuationMode::Stateless)
            {
                return Err(LlmError::InvalidRequest(
                    "OpenAI Responses continuation requires responses_compat.store != false"
                        .to_owned(),
                ));
            }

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

            let url = format!("{}/responses", self.spec.base_url);
            let idle_timeout = Duration::from_millis(self.spec.stream_idle_timeout_ms);
            let full_payload = self.build_wire_payload(request);

            let mut primary_req = HttpStreamRequest {
                url: url.clone(),
                headers: headers.clone(),
                body: full_payload.clone(),
            };
            let mut primary_commit: Option<ContinuationCommitContext> = None;
            let mut fallback_state: Option<FallbackState> = None;
            let mut invalidate_key: Option<ContinuationKey> = None;

            if let Some(continuation) = &request.call_spec.options.continuation {
                match &continuation.mode {
                    ContinuationMode::AutoChain => {
                        let full_body = full_payload.as_object().cloned().unwrap_or_default();
                        let full_input = full_body
                            .get("input")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        let fingerprint = canonical_invariant_fingerprint(&full_body);
                        let key = ContinuationKey::new(
                            continuation.scope_key.as_deref(),
                            &request.call_spec.model,
                        );
                        match self
                            .continuations
                            .plan_request(&key, &fingerprint, &full_input)
                        {
                            ContinuationPlan::Incremental {
                                previous_response_id,
                                delta_input,
                            } => {
                                let mut inc_body = full_body;
                                inc_body.insert(
                                    "previous_response_id".to_owned(),
                                    json!(previous_response_id),
                                );
                                inc_body.insert("input".to_owned(), Value::Array(delta_input));
                                primary_req.body = Value::Object(inc_body);
                                let commit = ContinuationCommitContext {
                                    store: Arc::clone(&self.continuations),
                                    key: key.clone(),
                                    invariant_fingerprint: fingerprint,
                                    sent_full_input: full_input,
                                };
                                primary_commit = Some(commit.clone());
                                invalidate_key = Some(key);
                                if continuation.fallback_to_full {
                                    fallback_state = Some(FallbackState {
                                        http_req: HttpStreamRequest {
                                            url,
                                            headers,
                                            body: full_payload,
                                        },
                                        commit: Some(commit),
                                        idle_timeout,
                                    });
                                }
                            }
                            ContinuationPlan::Full => {
                                primary_commit = Some(ContinuationCommitContext {
                                    store: Arc::clone(&self.continuations),
                                    key,
                                    invariant_fingerprint: fingerprint,
                                    sent_full_input: full_input,
                                });
                            }
                        }
                    }
                    ContinuationMode::ResumeFrom { .. } => {
                        if continuation.fallback_to_full {
                            let mut full_body =
                                full_payload.as_object().cloned().unwrap_or_default();
                            full_body.remove("previous_response_id");
                            fallback_state = Some(FallbackState {
                                http_req: HttpStreamRequest {
                                    url,
                                    headers,
                                    body: Value::Object(full_body),
                                },
                                commit: None,
                                idle_timeout,
                            });
                        }
                    }
                    ContinuationMode::Stateless | ContinuationMode::Conversation { .. } => {}
                }
            }

            let primary_res = open_sse_stream(
                self.transport.as_ref(),
                primary_req,
                cancel,
                idle_timeout,
                ResponsesSseParser::with_commit(primary_commit),
            )
            .await;

            match primary_res {
                Ok(stream) => match fallback_state {
                    Some(fallback) => {
                        let wrapped: Box<dyn ModelStream> = Box::new(FallbackResponsesStream {
                            primary: stream,
                            fallback_stream: None,
                            fallback: Some(fallback),
                            transport: Arc::clone(&self.transport),
                            cancel: cancel.clone(),
                            yielded_output: false,
                        });
                        Ok(wrapped)
                    }
                    None => Ok(stream),
                },
                Err(err) => {
                    if let Some(fallback) = fallback_state
                        && is_stale_continuation_error(&err)
                    {
                        if let Some(key) = &invalidate_key {
                            self.continuations.invalidate(key);
                        }
                        return open_sse_stream(
                            self.transport.as_ref(),
                            fallback.http_req,
                            cancel,
                            fallback.idle_timeout,
                            ResponsesSseParser::with_commit(fallback.commit),
                        )
                        .await;
                    }
                    Err(err)
                }
            }
        })
    }
}

#[derive(Clone)]
struct ContinuationCommitContext {
    store: Arc<ResponsesContinuationStore>,
    key: ContinuationKey,
    invariant_fingerprint: String,
    sent_full_input: Vec<Value>,
}

struct FallbackState {
    http_req: HttpStreamRequest,
    commit: Option<ContinuationCommitContext>,
    idle_timeout: Duration,
}

struct FallbackResponsesStream {
    primary: Box<dyn ModelStream>,
    fallback_stream: Option<Box<dyn ModelStream>>,
    fallback: Option<FallbackState>,
    transport: Arc<dyn HttpTransport>,
    cancel: CancellationToken,
    yielded_output: bool,
}

impl ModelStream for FallbackResponsesStream {
    fn next_chunk(&mut self) -> BoxFuture<'_, Option<Result<StreamChunk, LlmError>>> {
        Box::pin(async move {
            if let Some(fb_stream) = self.fallback_stream.as_mut() {
                return fb_stream.next_chunk().await;
            }
            let next = self.primary.next_chunk().await;
            match next {
                Some(Ok(chunk)) => {
                    if matches!(
                        chunk,
                        StreamChunk::TextDelta { .. }
                            | StreamChunk::ReasoningDelta { .. }
                            | StreamChunk::RefusalDelta { .. }
                            | StreamChunk::ToolCallDelta { .. }
                            | StreamChunk::Done { .. }
                    ) {
                        self.yielded_output = true;
                        self.fallback = None;
                    }
                    Some(Ok(chunk))
                }
                Some(Err(err)) => {
                    if !self.yielded_output
                        && is_stale_continuation_error(&err)
                        && let Some(fallback) = self.fallback.take()
                    {
                        if let Some(commit) = &fallback.commit {
                            commit.store.invalidate(&commit.key);
                        }
                        match open_sse_stream(
                            self.transport.as_ref(),
                            fallback.http_req,
                            &self.cancel,
                            fallback.idle_timeout,
                            ResponsesSseParser::with_commit(fallback.commit),
                        )
                        .await
                        {
                            Ok(mut fb_stream) => {
                                let first = fb_stream.next_chunk().await;
                                self.fallback_stream = Some(fb_stream);
                                return first;
                            }
                            Err(fb_err) => return Some(Err(fb_err)),
                        }
                    }
                    Some(Err(err))
                }
                None => None,
            }
        })
    }
}

fn is_stale_continuation_error(err: &LlmError) -> bool {
    match err {
        LlmError::HttpStatus { status: 404, .. } => true,
        LlmError::HttpStatus {
            status: 400,
            message,
            ..
        } => {
            let lower = message.to_ascii_lowercase();
            lower.contains("previous_response")
                || lower.contains("previous response")
                || lower.contains("previous_response_not_found")
                || lower.contains("not_found")
                || lower.contains("not found")
        }
        LlmError::InvalidRequest(message) => {
            let lower = message.to_ascii_lowercase();
            lower.contains("previous_response")
                || lower.contains("previous response")
                || lower.contains("previous_response_not_found")
                || lower.contains("not_found")
                || lower.contains("not found")
        }
        LlmError::ProviderTransport(message) => {
            let lower = message.to_ascii_lowercase();
            lower.contains("previous_response")
                || lower.contains("previous response")
                || lower.contains("previous_response_not_found")
        }
        _ => false,
    }
}

#[derive(Default)]
struct ResponsesSseParser {
    item_to_call_id: BTreeMap<String, ToolCallId>,
    saw_tool_calls: bool,
    done_emitted: bool,
    response_id: Option<String>,
    response_id_emitted: bool,
    completed_output_items: Vec<Value>,
    accumulated_text: String,
    tool_call_order: Vec<ToolCallId>,
    tool_call_accumulators: BTreeMap<ToolCallId, (String, String)>,
    continuation_commit: Option<ContinuationCommitContext>,
}

impl ResponsesSseParser {
    fn with_commit(continuation_commit: Option<ContinuationCommitContext>) -> Self {
        Self {
            continuation_commit,
            ..Self::default()
        }
    }

    fn capture_response_id(&mut self, value: &Value) {
        if self.response_id.is_some() {
            return;
        }
        if let Some(id) = value
            .get("response")
            .and_then(|r| r.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.response_id = Some(id.to_owned());
        }
    }

    fn maybe_emit_response_id(&mut self, chunks: &mut Vec<StreamChunk>) {
        if !self.response_id_emitted
            && let Some(id) = self.response_id.as_ref().filter(|s| !s.is_empty())
        {
            self.response_id_emitted = true;
            chunks.push(StreamChunk::ResponseMetadata {
                response_id: Some(id.clone()),
            });
        }
    }
}

impl SseEventParser for ResponsesSseParser {
    fn parse_event(&mut self, event: SseEvent) -> Result<Vec<StreamChunk>, LlmError> {
        let trimmed = event.data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return Ok(Vec::new());
        }

        let value: Value = serde_json::from_str(trimmed).map_err(|err| {
            LlmError::MalformedStream(format!("invalid JSON in OpenAI Responses SSE: {err}"))
        })?;

        let event_type = value
            .get("type")
            .and_then(Value::as_str)
            .or(event.event.as_deref())
            .unwrap_or("");

        let mut chunks = Vec::new();
        match event_type {
            "response.created" | "response.in_progress" => {
                self.capture_response_id(&value);
            }
            "response.output_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.maybe_emit_response_id(&mut chunks);
                    self.accumulated_text.push_str(delta);
                    chunks.push(StreamChunk::TextDelta {
                        delta: delta.to_owned(),
                    });
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.maybe_emit_response_id(&mut chunks);
                    chunks.push(StreamChunk::ReasoningDelta {
                        delta: delta.to_owned(),
                    });
                }
            }
            "response.refusal.delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    self.maybe_emit_response_id(&mut chunks);
                    chunks.push(StreamChunk::RefusalDelta {
                        delta: delta.to_owned(),
                    });
                }
            }
            "response.output_item.added" => {
                if let Some(item) = value.get("item")
                    && item.get("type").and_then(Value::as_str) == Some("function_call")
                {
                    let raw_call_id = item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            LlmError::MalformedStream(
                                "OpenAI Responses function_call item missing call_id".to_owned(),
                            )
                        })?;
                    let call_id = ToolCallId::new(raw_call_id).map_err(|err| {
                        LlmError::MalformedStream(format!("invalid tool call_id: {err}"))
                    })?;
                    if let Some(item_id) = item.get("id").and_then(Value::as_str) {
                        self.item_to_call_id
                            .insert(item_id.to_owned(), call_id.clone());
                    }
                    let name = item.get("name").and_then(Value::as_str).map(str::to_owned);
                    let args = item
                        .get("arguments")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    if !self.tool_call_accumulators.contains_key(&call_id) {
                        self.tool_call_order.push(call_id.clone());
                    }
                    let entry = self
                        .tool_call_accumulators
                        .entry(call_id.clone())
                        .or_default();
                    if let Some(name_str) = &name {
                        entry.0.clone_from(name_str);
                    }
                    if !args.is_empty() {
                        entry.1.push_str(&args);
                    }
                    self.saw_tool_calls = true;
                    self.maybe_emit_response_id(&mut chunks);
                    chunks.push(StreamChunk::ToolCallDelta {
                        call_id,
                        name,
                        arguments_delta: args,
                    });
                }
            }
            "response.function_call_arguments.delta" => {
                let call_id = resolve_responses_call_id(&value, &self.item_to_call_id)?;
                let delta = value
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if !delta.is_empty() {
                    if !self.tool_call_accumulators.contains_key(&call_id) {
                        self.tool_call_order.push(call_id.clone());
                    }
                    self.tool_call_accumulators
                        .entry(call_id.clone())
                        .or_default()
                        .1
                        .push_str(&delta);
                    self.saw_tool_calls = true;
                    self.maybe_emit_response_id(&mut chunks);
                    chunks.push(StreamChunk::ToolCallDelta {
                        call_id,
                        name: None,
                        arguments_delta: delta,
                    });
                }
            }
            "response.output_item.done" => {
                if let Some(item) = value.get("item") {
                    self.completed_output_items.push(item.clone());
                }
            }
            "response.completed" => {
                self.capture_response_id(&value);
                self.maybe_emit_response_id(&mut chunks);
                if let Some(usage) = value.get("response").and_then(|r| r.get("usage"))
                    && let Some(parsed) = parse_responses_usage(usage)
                {
                    chunks.push(StreamChunk::Usage(parsed));
                }
                if let Some(commit) = self.continuation_commit.take()
                    && let Some(response_id) = self.response_id.clone()
                {
                    let response_output = value
                        .get("response")
                        .and_then(|r| r.get("output"))
                        .and_then(Value::as_array)
                        .filter(|arr| !arr.is_empty())
                        .cloned();
                    let server_output_items = if let Some(items) = response_output {
                        items
                    } else if !self.completed_output_items.is_empty() {
                        std::mem::take(&mut self.completed_output_items)
                    } else {
                        let mut synth = Vec::new();
                        if !self.accumulated_text.is_empty() {
                            synth.push(json!({
                                    "type": "message",
                                    "role": "assistant",
                                    "content": [{ "type": "output_text", "text": self.accumulated_text }],
                                }));
                        }
                        for call_id in &self.tool_call_order {
                            if let Some((name, args)) = self.tool_call_accumulators.get(call_id) {
                                synth.push(json!({
                                    "type": "function_call",
                                    "call_id": call_id,
                                    "name": name,
                                    "arguments": args,
                                }));
                            }
                        }
                        synth
                    };
                    commit.store.record_completed(
                        commit.key,
                        response_id,
                        commit.invariant_fingerprint,
                        &commit.sent_full_input,
                        &server_output_items,
                    );
                }
                if !self.done_emitted {
                    self.done_emitted = true;
                    let finish_reason = if self.saw_tool_calls {
                        FinishReason::ToolCalls
                    } else {
                        FinishReason::Stop
                    };
                    chunks.push(StreamChunk::Done { finish_reason });
                }
            }
            "response.incomplete" => {
                self.capture_response_id(&value);
                self.maybe_emit_response_id(&mut chunks);
                if let Some(usage) = value.get("response").and_then(|r| r.get("usage"))
                    && let Some(parsed) = parse_responses_usage(usage)
                {
                    chunks.push(StreamChunk::Usage(parsed));
                }
                if !self.done_emitted {
                    self.done_emitted = true;
                    let reason = value
                        .get("response")
                        .and_then(|r| r.get("incomplete_details"))
                        .and_then(|d| d.get("reason"))
                        .and_then(Value::as_str)
                        .unwrap_or("max_output_tokens");
                    let finish_reason = if reason == "content_filter" {
                        FinishReason::ContentFilter
                    } else {
                        FinishReason::Length
                    };
                    chunks.push(StreamChunk::Done { finish_reason });
                }
            }
            "response.failed" | "error" => {
                let err_obj = value
                    .get("response")
                    .and_then(|r| r.get("error"))
                    .or_else(|| value.get("error"));
                let code = err_obj
                    .and_then(|e| e.get("code"))
                    .or_else(|| value.get("code"))
                    .and_then(Value::as_str);
                let err_type = err_obj.and_then(|e| e.get("type")).and_then(Value::as_str);
                let msg = err_obj
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .or_else(|| value.get("message").and_then(Value::as_str))
                    .unwrap_or("OpenAI Responses stream reported error");
                let full_message = match code {
                    Some(c) if !c.is_empty() && !msg.contains(c) => format!("{c}: {msg}"),
                    _ => msg.to_owned(),
                };
                return Err(crate::transport::classify_stream_error_event(
                    &[code, err_type],
                    full_message,
                ));
            }
            _ => {}
        }

        Ok(chunks)
    }
}

fn resolve_responses_call_id(
    value: &Value,
    item_to_call_id: &BTreeMap<String, ToolCallId>,
) -> Result<ToolCallId, LlmError> {
    if let Some(raw) = value.get("call_id").and_then(Value::as_str) {
        return ToolCallId::new(raw)
            .map_err(|err| LlmError::MalformedStream(format!("invalid tool call_id: {err}")));
    }
    if let Some(item_id) = value.get("item_id").and_then(Value::as_str)
        && let Some(mapped) = item_to_call_id.get(item_id)
    {
        return Ok(mapped.clone());
    }
    Err(LlmError::MalformedStream(
        "OpenAI Responses function_call_arguments.delta missing call_id/item_id mapping".to_owned(),
    ))
}

fn parse_responses_usage(usage: &Value) -> Option<TokenUsage> {
    let input_tokens = usage.get("input_tokens").and_then(Value::as_u64)?;
    let output_tokens = usage.get("output_tokens").and_then(Value::as_u64)?;
    let cached_input_tokens = usage
        .get("input_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64);
    Some(TokenUsage {
        input_tokens,
        output_tokens,
        cached_input_tokens,
    })
}
