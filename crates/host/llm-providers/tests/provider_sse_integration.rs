#![allow(clippy::expect_used)]

use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use bytes::Bytes;
use hameo_llm::CacheRetention;
use hameo_llm::ContentPart;
use hameo_llm::ContinuationConfig;
use hameo_llm::ContinuationMode;
use hameo_llm::FinishReason;
use hameo_llm::JsonSchemaOutputSpec;
use hameo_llm::LlmError;
use hameo_llm::Message;
use hameo_llm::ModelCallOptions;
use hameo_llm::ModelCallRequest;
use hameo_llm::ModelProtocolFamily;
use hameo_llm::ModelProvider;
use hameo_llm::ModelRequest;
use hameo_llm::OutputFormat;
use hameo_llm::ReasoningConfig;
use hameo_llm::ReasoningEffort;
use hameo_llm::ReasoningMeta;
use hameo_llm::ReasoningSummaryMode;
use hameo_llm::Role;
use hameo_llm::ServiceTier;
use hameo_llm::StreamChunk;
use hameo_llm::TokenUsage;
use hameo_llm::ToolChoice;
use hameo_llm::ToolSchema;
use hameo_llm::collect_model_stream;
use hameo_llm_providers::ANTHROPIC_REDACTED_THINKING_FORMAT;
use hameo_llm_providers::ANTHROPIC_THINKING_BLOCK_FORMAT;
use hameo_llm_providers::AnthropicMessagesProvider;
use hameo_llm_providers::AnthropicThinkingMode;
use hameo_llm_providers::CHAT_REASONING_DETAILS_FORMAT;
use hameo_llm_providers::CHAT_REASONING_OPAQUE_FORMAT;
use hameo_llm_providers::HttpByteStream;
use hameo_llm_providers::HttpStreamRequest;
use hameo_llm_providers::HttpStreamResponse;
use hameo_llm_providers::HttpTransport;
use hameo_llm_providers::OpenAiChatCompletionsProvider;
use hameo_llm_providers::OpenAiResponsesProvider;
use hameo_llm_providers::ProviderEndpointRequest;
use hameo_llm_providers::ProviderProfile;
use hameo_llm_providers::ThinkingRequestFormat;
use hameo_llm_providers::UnsupportedOptionPolicy;
use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_protocol::ToolCallId;
use serde_json::json;

enum MockStep {
    Immediate {
        status: u16,
        chunks: Vec<Bytes>,
    },
    ImmediateWithRetryAfter {
        status: u16,
        retry_after_ms: u64,
        chunks: Vec<Bytes>,
    },
    HangingStream {
        status: u16,
        first_chunk: Option<Bytes>,
    },
    HangingHeaders,
}

struct MockHttpTransport {
    steps: Mutex<VecDeque<MockStep>>,
    recorded: Mutex<Vec<HttpStreamRequest>>,
}

impl MockHttpTransport {
    fn with_steps(steps: Vec<MockStep>) -> Self {
        Self {
            steps: Mutex::new(steps.into()),
            recorded: Mutex::new(Vec::new()),
        }
    }

    fn requests(&self) -> Vec<HttpStreamRequest> {
        self.recorded.lock().expect("recorded lock").clone()
    }
}

struct VecByteStream {
    chunks: VecDeque<Bytes>,
}

impl HttpByteStream for VecByteStream {
    fn next_bytes(&mut self) -> BoxFuture<'_, Option<Result<Bytes, LlmError>>> {
        Box::pin(std::future::ready(self.chunks.pop_front().map(Ok)))
    }
}

struct HangingByteStream {
    first_chunk: Option<Bytes>,
}

impl HttpByteStream for HangingByteStream {
    fn next_bytes(&mut self) -> BoxFuture<'_, Option<Result<Bytes, LlmError>>> {
        Box::pin(async move {
            if let Some(chunk) = self.first_chunk.take() {
                return Some(Ok(chunk));
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
            None
        })
    }
}

impl HttpTransport for MockHttpTransport {
    fn post_stream<'a>(
        &'a self,
        req: HttpStreamRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<HttpStreamResponse, LlmError>> {
        self.recorded.lock().expect("recorded lock").push(req);
        let step = self
            .steps
            .lock()
            .expect("steps lock")
            .pop_front()
            .expect("mock HTTP step available");
        let resp = match step {
            MockStep::Immediate { status, chunks } => HttpStreamResponse::new(
                status,
                Box::new(VecByteStream {
                    chunks: chunks.into(),
                }),
            ),
            MockStep::ImmediateWithRetryAfter {
                status,
                retry_after_ms,
                chunks,
            } => HttpStreamResponse {
                status,
                retry_after_ms: Some(retry_after_ms),
                body: Box::new(VecByteStream {
                    chunks: chunks.into(),
                }),
            },
            MockStep::HangingStream {
                status,
                first_chunk,
            } => HttpStreamResponse::new(status, Box::new(HangingByteStream { first_chunk })),
            MockStep::HangingHeaders => {
                return Box::pin(async move {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    Err(LlmError::ProviderTransport(
                        "unexpected completion of hanging headers".to_owned(),
                    ))
                });
            }
        };
        Box::pin(std::future::ready(Ok(resp)))
    }
}

fn endpoint_spec(idle_ms: u64) -> hameo_llm_providers::ProviderEndpointSpec {
    let mut cfg =
        ProviderEndpointRequest::new("https://api.example.com/v1", "test-model", "sk-secret");
    cfg.stream_idle_timeout_ms = Some(idle_ms);
    cfg.resolve().expect("resolve endpoint")
}

#[tokio::test]
async fn openai_responses_parses_split_sse_reasoning_tool_call_and_usage() {
    let sse = concat!(
        "event: response.reasoning_summary_text.delta\n",
        "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"thinking...\"}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Let me check \"}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_rsp_1\",\"name\":\"read_file\",\"arguments\":\"{\\\"pa\"}}\n\n",
        "event: response.function_call_arguments.delta\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"delta\":\"th\\\":\\\"README.md\\\"}\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":42,\"output_tokens\":19,\"input_tokens_details\":{\"cached_tokens\":10}}}}\n\n",
    );

    // Split arbitrarily across byte boundaries to exercise incremental decoding.
    let split = sse
        .as_bytes()
        .chunks(13)
        .map(Bytes::copy_from_slice)
        .collect();
    let transport = Arc::new(MockHttpTransport::with_steps(vec![MockStep::Immediate {
        status: 200,
        chunks: split,
    }]));

    let provider = OpenAiResponsesProvider::with_transport(
        "openai-responses",
        endpoint_spec(5000),
        transport.clone(),
    );
    let call_spec = provider
        .resolve_call(ModelCallRequest::for_provider("openai-responses", "").with_temperature(0.1))
        .expect("resolve");
    let req = ModelRequest {
        call_spec,
        messages: vec![Message::text(Role::User, "read README")],
        tools: vec![ToolSchema {
            name: "read_file".to_owned(),
            description: "reads a file".to_owned(),
            parameters_schema: json!({"type": "object"}),
            strict: None,
        }],
    };

    let cancel = CancellationToken::new();
    let stream = provider
        .stream_call(&req, &cancel)
        .await
        .expect("open stream");
    let response = collect_model_stream(stream, &cancel, |_| {})
        .await
        .expect("collect stream");

    assert_eq!(response.finish_reason, FinishReason::ToolCalls);
    assert_eq!(response.reasoning.as_deref(), Some("thinking..."));
    assert_eq!(
        response.usage,
        Some(TokenUsage {
            input_tokens: 42,
            output_tokens: 19,
            cached_input_tokens: Some(10),
        })
    );
    let calls = response.message.tool_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].call_id.as_str(), "call_rsp_1");
    assert_eq!(calls[0].name, "read_file");
    assert_eq!(calls[0].arguments_json, "{\"path\":\"README.md\"}");

    let recorded = transport.requests();
    assert_eq!(recorded[0].url, "https://api.example.com/v1/responses");
    assert_eq!(recorded[0].body["input"][0]["type"], "message");
}

#[tokio::test]
async fn openai_chat_defers_done_across_trailing_usage_chunk() {
    let sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"Checking \"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_chat_1\",\"type\":\"function\",\"function\":{\"name\":\"list_dir\",\"arguments\":\"{\\\"pa\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"th\\\":\\\".\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":30,\"completion_tokens\":12}}\n\n",
        "data: [DONE]\n\n",
    );

    let transport = Arc::new(MockHttpTransport::with_steps(vec![MockStep::Immediate {
        status: 200,
        chunks: vec![Bytes::from_static(sse.as_bytes())],
    }]));

    let provider = OpenAiChatCompletionsProvider::with_transport(
        "openai-chat",
        endpoint_spec(5000),
        transport,
    );
    let call_spec = provider
        .resolve_call(ModelCallRequest::for_provider("openai-chat", ""))
        .expect("resolve");
    let req = ModelRequest {
        call_spec,
        messages: vec![Message::text(Role::User, "list dir")],
        tools: Vec::new(),
    };

    let cancel = CancellationToken::new();
    let stream = provider
        .stream_call(&req, &cancel)
        .await
        .expect("open stream");
    let mut chunks = Vec::new();
    let response = collect_model_stream(stream, &cancel, |chunk| chunks.push(chunk.clone()))
        .await
        .expect("collect chat stream");

    assert_eq!(response.finish_reason, FinishReason::ToolCalls);
    assert_eq!(
        response.usage,
        Some(TokenUsage {
            input_tokens: 30,
            output_tokens: 12,
            cached_input_tokens: None,
        })
    );
    // Usage must precede Done so StreamAccumulator never sees a chunk after Done.
    let done_pos = chunks
        .iter()
        .position(|c| matches!(c, StreamChunk::Done { .. }))
        .expect("done chunk");
    let usage_pos = chunks
        .iter()
        .position(|c| matches!(c, StreamChunk::Usage(_)))
        .expect("usage chunk");
    assert!(usage_pos < done_pos);
}

#[tokio::test]
async fn anthropic_messages_parses_sse_and_merges_usage() {
    let sse = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":100,\"cache_read_input_tokens\":25,\"output_tokens\":0}}}\n\n",
        "event: ping\n",
        "data: {\"type\":\"ping\"}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read_file\",\"input\":{}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"a.txt\\\"}\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":18}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );

    let transport = Arc::new(MockHttpTransport::with_steps(vec![MockStep::Immediate {
        status: 200,
        chunks: vec![Bytes::from_static(sse.as_bytes())],
    }]));

    let provider = AnthropicMessagesProvider::with_transport(
        "anthropic",
        endpoint_spec(5000),
        transport.clone(),
    );
    let call_spec = provider
        .resolve_call(ModelCallRequest::for_provider("anthropic", ""))
        .expect("resolve");
    let req = ModelRequest {
        call_spec,
        messages: vec![Message {
            role: Role::Tool,
            parts: vec![ContentPart::ToolResult {
                call_id: ToolCallId::new("prev").expect("prev"),
                content: "ok".to_owned(),
                parts: Vec::new(),
                is_error: false,
            }],
        }],
        tools: Vec::new(),
    };

    let cancel = CancellationToken::new();
    let stream = provider
        .stream_call(&req, &cancel)
        .await
        .expect("open stream");
    let response = collect_model_stream(stream, &cancel, |_| {})
        .await
        .expect("collect anthropic stream");

    assert_eq!(response.finish_reason, FinishReason::ToolCalls);
    assert_eq!(
        response.usage,
        Some(TokenUsage {
            input_tokens: 100,
            output_tokens: 18,
            cached_input_tokens: Some(25),
        })
    );
    assert_eq!(response.message.tool_calls().len(), 1);
    let recorded = transport.requests();
    assert_eq!(recorded[0].url, "https://api.example.com/v1/messages");
    assert!(
        recorded[0]
            .headers
            .iter()
            .any(|(k, v)| k == "x-api-key" && v == "sk-secret")
    );
}

#[tokio::test]
async fn http_error_classification_idle_timeout_and_preemptive_cancel() {
    let transport = Arc::new(MockHttpTransport::with_steps(vec![
        MockStep::Immediate {
            status: 401,
            chunks: vec![Bytes::from_static(b"invalid api key")],
        },
        MockStep::Immediate {
            status: 429,
            chunks: vec![Bytes::from_static(b"slow down")],
        },
        MockStep::Immediate {
            status: 503,
            chunks: vec![Bytes::from_static(b"overloaded")],
        },
        MockStep::HangingStream {
            status: 200,
            first_chunk: Some(Bytes::from_static(
                b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n",
            )),
        },
        MockStep::HangingStream {
            status: 200,
            first_chunk: None,
        },
    ]));

    let provider =
        OpenAiChatCompletionsProvider::with_transport("openai-chat", endpoint_spec(60), transport);
    let call_spec = provider
        .resolve_call(ModelCallRequest::for_provider("openai-chat", ""))
        .expect("resolve");
    let req = ModelRequest {
        call_spec,
        messages: vec![Message::text(Role::User, "hi")],
        tools: Vec::new(),
    };
    let cancel = CancellationToken::new();

    // 401 -> AuthenticationFailed
    let err_401 = match provider.stream_call(&req, &cancel).await {
        Ok(_) => panic!("expected 401 error"),
        Err(err) => err,
    };
    assert!(matches!(err_401, LlmError::AuthenticationFailed(_)));

    // 429 -> RateLimited with preserved detail
    let err_429 = match provider.stream_call(&req, &cancel).await {
        Ok(_) => panic!("expected 429 error"),
        Err(err) => err,
    };
    assert_eq!(err_429, LlmError::rate_limited("HTTP 429: slow down"));
    assert!(err_429.to_string().contains("slow down"));

    // 503 -> Retryable HttpStatus
    let err_503 = match provider.stream_call(&req, &cancel).await {
        Ok(_) => panic!("expected 503 error"),
        Err(err) => err,
    };
    assert!(matches!(
        err_503,
        LlmError::HttpStatus {
            status: 503,
            retryable: true,
            ..
        }
    ));

    // Stream idle timeout fires after 60 ms.
    let idle_stream = provider
        .stream_call(&req, &cancel)
        .await
        .expect("open hanging stream");
    let idle_err = collect_model_stream(idle_stream, &cancel, |_| {})
        .await
        .expect_err("idle timeout");
    assert!(matches!(idle_err, LlmError::ProviderTransport(_)));

    // Preemptive cancellation wakes pending stream immediately without waiting for timeout.
    let provider_long = OpenAiChatCompletionsProvider::with_transport(
        "openai-chat",
        endpoint_spec(60_000),
        Arc::new(MockHttpTransport::with_steps(vec![
            MockStep::HangingStream {
                status: 200,
                first_chunk: None,
            },
        ])),
    );
    let cancel_token = CancellationToken::new();
    let trigger = cancel_token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        trigger.cancel();
    });
    let preempt_stream = provider_long
        .stream_call(&req, &cancel_token)
        .await
        .expect("open long hanging stream");
    let cancel_err = collect_model_stream(preempt_stream, &cancel_token, |_| {})
        .await
        .expect_err("preemptive cancel");
    assert_eq!(cancel_err, LlmError::Cancelled);
}

#[test]
fn deepseek_and_openai_profiles_control_reasoning_developer_role_and_max_tokens() {
    let ds_spec =
        ProviderEndpointRequest::new("https://api.deepseek.com", "deepseek-flash", "sk-ds")
            .resolve()
            .expect("resolve deepseek");
    let ds_provider = OpenAiChatCompletionsProvider::new("deepseek", ds_spec);
    let ds_call = ds_provider
        .resolve_call(ModelCallRequest::for_provider("deepseek", "").with_max_output_tokens(1024))
        .expect("resolve ds call");
    assert_eq!(
        ds_call.protocol_family,
        Some(ModelProtocolFamily::OpenAiChatCompletions)
    );

    let call_1 = ToolCallId::new("call_ds_1").expect("call_1");
    let call_2 = ToolCallId::new("call_ds_2").expect("call_2");
    let history_messages = vec![
        Message::text(Role::User, "fix tests"),
        Message {
            role: Role::Assistant,
            parts: vec![
                ContentPart::reasoning("step 1 trace"),
                ContentPart::ToolCall {
                    call_id: call_1.clone(),
                    name: "read_file".to_owned(),
                    arguments_json: "{\"path\":\"lib.rs\"}".to_owned(),
                },
            ],
        },
        Message {
            role: Role::Tool,
            parts: vec![ContentPart::ToolResult {
                call_id: call_1,
                content: "fn a() {}".to_owned(),
                parts: Vec::new(),
                is_error: false,
            }],
        },
        Message {
            role: Role::Assistant,
            parts: vec![ContentPart::ToolCall {
                call_id: call_2.clone(),
                name: "read_file".to_owned(),
                arguments_json: "{\"path\":\"main.rs\"}".to_owned(),
            }],
        },
        Message {
            role: Role::Tool,
            parts: vec![ContentPart::ToolResult {
                call_id: call_2,
                content: "fn main() {}".to_owned(),
                parts: Vec::new(),
                is_error: false,
            }],
        },
        Message::text(Role::Developer, "Verification failed: check edge case"),
    ];

    let ds_payload = ds_provider.build_wire_payload(&ModelRequest {
        call_spec: ds_call,
        messages: history_messages.clone(),
        tools: Vec::new(),
    });
    assert_eq!(ds_payload["max_tokens"], 1024);
    assert!(ds_payload.get("max_completion_tokens").is_none());
    assert_eq!(
        ds_payload["messages"][1]["reasoning_content"],
        "step 1 trace"
    );
    // Assistant message without reasoning must receive explicit empty string under DeepSeek.
    assert_eq!(ds_payload["messages"][3]["reasoning_content"], "");
    assert_eq!(ds_payload["messages"][5]["role"], "system");

    let oai_spec = ProviderEndpointRequest::new("https://api.openai.com/v1", "gpt-5", "sk-oai")
        .resolve()
        .expect("resolve openai");
    let oai_provider = OpenAiChatCompletionsProvider::new("openai", oai_spec);
    let oai_call = oai_provider
        .resolve_call(ModelCallRequest::for_provider("openai", "").with_max_output_tokens(1024))
        .expect("resolve oai call");

    let oai_payload = oai_provider.build_wire_payload(&ModelRequest {
        call_spec: oai_call,
        messages: history_messages,
        tools: Vec::new(),
    });
    assert_eq!(oai_payload["max_completion_tokens"], 1024);
    assert!(oai_payload.get("max_tokens").is_none());
    assert!(
        oai_payload["messages"][1]
            .get("reasoning_content")
            .is_none()
    );
    assert!(
        oai_payload["messages"][3]
            .get("reasoning_content")
            .is_none()
    );
    assert_eq!(oai_payload["messages"][5]["role"], "developer");
}

#[tokio::test]
async fn chat_stream_locks_observed_reasoning_field_avoids_duplication_and_supports_override() {
    let sse_observed = concat!(
        "data: {\"choices\":[{\"delta\":{\"reasoning\":\"first \"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"reasoning\":\"second\",\"reasoning_content\":\"second\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let transport = Arc::new(MockHttpTransport::with_steps(vec![MockStep::Immediate {
        status: 200,
        chunks: vec![Bytes::from_static(sse_observed.as_bytes())],
    }]));

    let provider = OpenAiChatCompletionsProvider::with_transport(
        "local-proxy",
        endpoint_spec(5000),
        transport,
    );
    let call_spec = provider
        .resolve_call(ModelCallRequest::for_provider("local-proxy", ""))
        .expect("resolve");
    let req = ModelRequest {
        call_spec: call_spec.clone(),
        messages: vec![Message::text(Role::User, "hi")],
        tools: Vec::new(),
    };

    let cancel = CancellationToken::new();
    let stream = provider
        .stream_call(&req, &cancel)
        .await
        .expect("open stream");
    let response = collect_model_stream(stream, &cancel, |_| {})
        .await
        .expect("collect");

    assert_eq!(response.reasoning.as_deref(), Some("first second"));
    assert_eq!(
        response
            .reasoning_meta
            .as_ref()
            .and_then(|m| m.wire_field.as_deref()),
        Some("reasoning")
    );

    let replay_req = ModelRequest {
        call_spec: call_spec.clone(),
        messages: vec![Message {
            role: Role::Assistant,
            parts: vec![
                ContentPart::Reasoning {
                    text: response.reasoning.clone().expect("reasoning"),
                    meta: response.reasoning_meta.clone(),
                },
                ContentPart::Text {
                    text: "ok".to_owned(),
                },
            ],
        }],
        tools: Vec::new(),
    };
    let replay_payload = provider.build_wire_payload(&replay_req);
    assert_eq!(replay_payload["messages"][0]["reasoning"], "first second");
    assert!(
        replay_payload["messages"][0]
            .get("reasoning_content")
            .is_none()
    );

    // Explicit `chat_compat.reasoning_field` overrides the observed outbound field.
    let mut override_ep =
        ProviderEndpointRequest::new("https://api.example.com/v1", "test-model", "sk-secret");
    override_ep.chat_compat.reasoning_field = Some("reasoning_content".to_owned());
    let override_provider =
        OpenAiChatCompletionsProvider::new("override", override_ep.resolve().expect("resolve"));
    let override_payload = override_provider.build_wire_payload(&replay_req);
    assert_eq!(
        override_payload["messages"][0]["reasoning_content"],
        "first second"
    );
    assert!(override_payload["messages"][0].get("reasoning").is_none());

    // Even when the first delta sends both `reasoning_content` and `reasoning`, text is not doubled.
    let sse_dual = concat!(
        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"alpha \",\"reasoning\":\"alpha \"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"beta\",\"reasoning\":\"beta\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let dual_transport = Arc::new(MockHttpTransport::with_steps(vec![MockStep::Immediate {
        status: 200,
        chunks: vec![Bytes::from_static(sse_dual.as_bytes())],
    }]));
    let dual_provider = OpenAiChatCompletionsProvider::with_transport(
        "openai-chat",
        endpoint_spec(5000),
        dual_transport,
    );
    let dual_stream = dual_provider
        .stream_call(&req, &cancel)
        .await
        .expect("open dual stream");
    let dual_resp = collect_model_stream(dual_stream, &cancel, |_| {})
        .await
        .expect("collect dual");
    assert_eq!(dual_resp.reasoning.as_deref(), Some("alpha beta"));
}

#[tokio::test]
async fn chat_stream_coalesces_reasoning_details_and_opaque_for_round_trip() {
    let sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"reasoning_opaque\":\"op_1\",\"reasoning_details\":[{\"type\":\"reasoning.text\",\"index\":0,\"text\":\"step 1 \"}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"reasoning_opaque\":\"_2\",\"reasoning_details\":[{\"type\":\"reasoning.text\",\"index\":0,\"text\":\"step 2\",\"signature\":\"sig_det\"}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"reasoning_details\":[{\"type\":\"reasoning.encrypted\",\"index\":1,\"data\":\"enc_a\"}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"final\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let transport = Arc::new(MockHttpTransport::with_steps(vec![MockStep::Immediate {
        status: 200,
        chunks: vec![Bytes::from_static(sse.as_bytes())],
    }]));
    let provider =
        OpenAiChatCompletionsProvider::with_transport("proxy", endpoint_spec(5000), transport);
    let call_spec = provider
        .resolve_call(ModelCallRequest::for_provider("proxy", ""))
        .expect("resolve");
    let req = ModelRequest {
        call_spec: call_spec.clone(),
        messages: vec![Message::text(Role::User, "go")],
        tools: Vec::new(),
    };
    let cancel = CancellationToken::new();
    let stream = provider.stream_call(&req, &cancel).await.expect("open");
    let response = collect_model_stream(stream, &cancel, |_| {})
        .await
        .expect("collect");

    assert_eq!(response.reasoning.as_deref(), Some("step 1 step 2"));
    let meta = response.reasoning_meta.clone().expect("reasoning_meta");
    assert!(
        meta.opaque
            .iter()
            .any(|o| o.format == CHAT_REASONING_OPAQUE_FORMAT)
    );
    assert!(
        meta.opaque
            .iter()
            .any(|o| o.format == CHAT_REASONING_DETAILS_FORMAT)
    );

    let payload = provider.build_wire_payload(&ModelRequest {
        call_spec,
        messages: vec![Message {
            role: Role::Assistant,
            parts: vec![
                ContentPart::Reasoning {
                    text: response.reasoning.expect("text"),
                    meta: Some(meta),
                },
                ContentPart::Text {
                    text: "final".to_owned(),
                },
            ],
        }],
        tools: Vec::new(),
    });
    assert_eq!(payload["messages"][0]["reasoning_opaque"], "op_1_2");
    let details = payload["messages"][0]["reasoning_details"]
        .as_array()
        .expect("reasoning_details array");
    assert_eq!(details.len(), 2);
    assert_eq!(details[0]["text"], "step 1 step 2");
    assert_eq!(details[0]["signature"], "sig_det");
    assert_eq!(details[1]["data"], "enc_a");
}

#[tokio::test]
async fn anthropic_captures_and_replays_signed_and_redacted_thinking_only() {
    let sse = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"deliberate \"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"plan\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_part1_\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"part2\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"redacted_thinking\",\"data\":\"opaque_blob\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"text_delta\",\"text\":\"ready\"}}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":8}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );

    let transport = Arc::new(MockHttpTransport::with_steps(vec![MockStep::Immediate {
        status: 200,
        chunks: vec![Bytes::from_static(sse.as_bytes())],
    }]));
    let provider =
        AnthropicMessagesProvider::with_transport("anthropic", endpoint_spec(5000), transport);
    let call_spec = provider
        .resolve_call(ModelCallRequest::for_provider("anthropic", ""))
        .expect("resolve");
    let req = ModelRequest {
        call_spec: call_spec.clone(),
        messages: vec![Message::text(Role::User, "think")],
        tools: Vec::new(),
    };
    let cancel = CancellationToken::new();
    let stream = provider.stream_call(&req, &cancel).await.expect("open");
    let response = collect_model_stream(stream, &cancel, |_| {})
        .await
        .expect("collect");

    assert_eq!(response.reasoning.as_deref(), Some("deliberate plan"));
    let meta = response.reasoning_meta.expect("meta");
    assert_eq!(meta.opaque.len(), 2);
    assert_eq!(meta.opaque[0].format, ANTHROPIC_THINKING_BLOCK_FORMAT);
    assert_eq!(meta.opaque[1].format, ANTHROPIC_REDACTED_THINKING_FORMAT);

    // Replay signed + redacted blocks while strictly dropping unsigned plain reasoning.
    let payload = provider.build_wire_payload(&ModelRequest {
        call_spec,
        messages: vec![
            Message {
                role: Role::Assistant,
                parts: vec![
                    ContentPart::Reasoning {
                        text: "deliberate plan".to_owned(),
                        meta: Some(meta),
                    },
                    ContentPart::Text {
                        text: "ready".to_owned(),
                    },
                ],
            },
            Message::text(Role::User, "continue"),
            Message {
                role: Role::Assistant,
                parts: vec![
                    ContentPart::Reasoning {
                        text: "unsigned foreign thought".to_owned(),
                        meta: Some(ReasoningMeta::default()),
                    },
                    ContentPart::Text {
                        text: "next".to_owned(),
                    },
                ],
            },
        ],
        tools: Vec::new(),
    });
    let first_content = payload["messages"][0]["content"]
        .as_array()
        .expect("first assistant content");
    assert_eq!(first_content.len(), 3);
    assert_eq!(first_content[0]["type"], "thinking");
    assert_eq!(first_content[0]["thinking"], "deliberate plan");
    assert_eq!(first_content[0]["signature"], "sig_part1_part2");
    assert_eq!(first_content[1]["type"], "redacted_thinking");
    assert_eq!(first_content[1]["data"], "opaque_blob");
    assert_eq!(first_content[2]["type"], "text");

    let third_content = payload["messages"][2]["content"]
        .as_array()
        .expect("third assistant content");
    assert_eq!(third_content.len(), 1);
    assert_eq!(third_content[0]["type"], "text");
}

#[test]
fn chat_thinking_formats_and_optional_capabilities_encode_across_all_dialects() {
    let user_msg = vec![Message::text(Role::User, "reason carefully")];
    let enabled_reasoning = ReasoningConfig {
        enabled: Some(true),
        effort: Some(ReasoningEffort::High),
        budget_tokens: Some(4096),
        summary: None,
    };
    let disabled_reasoning = ReasoningConfig {
        enabled: Some(false),
        ..Default::default()
    };

    // 1. None format suppresses native thinking keys even when reasoning is requested (Ignore).
    let mut none_req = ProviderEndpointRequest::new("https://proxy.example.com/v1", "m", "sk");
    none_req.chat_compat.thinking_format = Some(ThinkingRequestFormat::None);
    let none_provider = OpenAiChatCompletionsProvider::new("chat", none_req.resolve().expect("ok"));
    let none_spec = none_provider
        .resolve_call(
            ModelCallRequest::for_provider("chat", "").with_reasoning(enabled_reasoning.clone()),
        )
        .expect("resolve none");
    let none_body = none_provider.build_wire_payload(&ModelRequest {
        call_spec: none_spec,
        messages: user_msg.clone(),
        tools: Vec::new(),
    });
    assert!(none_body.get("thinking").is_none());
    assert!(none_body.get("reasoning_effort").is_none());
    assert!(none_body.get("enable_thinking").is_none());

    // 2. OpenAiReasoningEffort
    let mut oai_req = ProviderEndpointRequest::new("https://api.openai.com/v1", "gpt-5", "sk");
    oai_req.chat_compat.supports_top_k = Some(true);
    let oai_provider = OpenAiChatCompletionsProvider::new("oai", oai_req.resolve().expect("ok"));
    let oai_spec = oai_provider
        .resolve_call(
            ModelCallRequest::for_provider("oai", "")
                .with_reasoning(enabled_reasoning.clone())
                .with_top_k(16)
                .with_seed(42)
                .with_stop_sequences(vec!["DONE".to_owned()])
                .with_prompt_cache_key("cache-k")
                .with_service_tier(ServiceTier::Priority)
                .with_metadata("trace", "abc"),
        )
        .expect("oai");
    let oai_body = oai_provider.build_wire_payload(&ModelRequest {
        call_spec: oai_spec,
        messages: user_msg.clone(),
        tools: Vec::new(),
    });
    assert_eq!(oai_body["reasoning_effort"], "high");
    assert_eq!(oai_body["top_k"], 16);
    assert_eq!(oai_body["seed"], 42);
    assert_eq!(oai_body["stop"], json!(["DONE"]));
    assert_eq!(oai_body["prompt_cache_key"], "cache-k");
    assert_eq!(oai_body["service_tier"], "priority");
    assert_eq!(oai_body["metadata"]["trace"], "abc");

    // 3. ThinkingObject (DeepSeek default)
    let ds_provider = OpenAiChatCompletionsProvider::new(
        "ds",
        ProviderEndpointRequest::new("https://api.deepseek.com", "deepseek-flash", "sk")
            .resolve()
            .expect("ok"),
    );
    let ds_on = ds_provider
        .resolve_call(
            ModelCallRequest::for_provider("ds", "").with_reasoning(ReasoningConfig {
                enabled: Some(true),
                ..Default::default()
            }),
        )
        .expect("ds on");
    assert_eq!(
        ds_provider.build_wire_payload(&ModelRequest {
            call_spec: ds_on,
            messages: user_msg.clone(),
            tools: Vec::new(),
        })["thinking"],
        json!({ "type": "enabled" })
    );
    let ds_off = ds_provider
        .resolve_call(
            ModelCallRequest::for_provider("ds", "").with_reasoning(disabled_reasoning.clone()),
        )
        .expect("ds off");
    assert_eq!(
        ds_provider.build_wire_payload(&ModelRequest {
            call_spec: ds_off,
            messages: user_msg.clone(),
            tools: Vec::new(),
        })["thinking"],
        json!({ "type": "disabled" })
    );

    // 4. ThinkingWithBudgetObject
    let mut twb_req = ProviderEndpointRequest::new("https://proxy.example.com/v1", "m", "sk");
    twb_req.chat_compat.thinking_format = Some(ThinkingRequestFormat::ThinkingWithBudgetObject);
    let twb_provider = OpenAiChatCompletionsProvider::new("twb", twb_req.resolve().expect("ok"));
    let twb_spec = twb_provider
        .resolve_call(
            ModelCallRequest::for_provider("twb", "").with_reasoning(enabled_reasoning.clone()),
        )
        .expect("twb");
    assert_eq!(
        twb_provider.build_wire_payload(&ModelRequest {
            call_spec: twb_spec,
            messages: user_msg.clone(),
            tools: Vec::new(),
        })["thinking"],
        json!({ "type": "enabled", "budget_tokens": 4096 })
    );

    // 5. EnableThinkingFlag + custom thinking_budget_field
    let mut et_req = ProviderEndpointRequest::new("https://proxy.example.com/v1", "qwen3", "sk");
    et_req.chat_compat.thinking_format = Some(ThinkingRequestFormat::EnableThinkingFlag);
    et_req.chat_compat.thinking_budget_field = Some("thinking_budget".to_owned());
    let et_provider = OpenAiChatCompletionsProvider::new("et", et_req.resolve().expect("ok"));
    let et_spec = et_provider
        .resolve_call(
            ModelCallRequest::for_provider("et", "").with_reasoning(enabled_reasoning.clone()),
        )
        .expect("et");
    let et_body = et_provider.build_wire_payload(&ModelRequest {
        call_spec: et_spec,
        messages: user_msg.clone(),
        tools: Vec::new(),
    });
    assert_eq!(et_body["enable_thinking"], true);
    assert_eq!(et_body["thinking_budget"], 4096);

    // 6. ChatTemplateEnableThinking
    let mut ct_req = ProviderEndpointRequest::new("https://proxy.example.com/v1", "vllm", "sk");
    ct_req.chat_compat.thinking_format = Some(ThinkingRequestFormat::ChatTemplateEnableThinking);
    let ct_provider = OpenAiChatCompletionsProvider::new("ct", ct_req.resolve().expect("ok"));
    let ct_spec = ct_provider
        .resolve_call(
            ModelCallRequest::for_provider("ct", "").with_reasoning(disabled_reasoning.clone()),
        )
        .expect("ct");
    assert_eq!(
        ct_provider.build_wire_payload(&ModelRequest {
            call_spec: ct_spec,
            messages: user_msg.clone(),
            tools: Vec::new(),
        })["chat_template_kwargs"],
        json!({ "enable_thinking": false })
    );

    // 7. OpenRouter host auto-detection -> OpenRouterReasoning
    let or_provider = OpenAiChatCompletionsProvider::new(
        "openrouter",
        ProviderEndpointRequest::new("https://openrouter.ai/api/v1", "deepseek/deepseek-r1", "sk")
            .resolve()
            .expect("ok"),
    );
    let or_spec = or_provider
        .resolve_call(
            ModelCallRequest::for_provider("openrouter", "").with_reasoning(enabled_reasoning),
        )
        .expect("or");
    let or_body = or_provider.build_wire_payload(&ModelRequest {
        call_spec: or_spec,
        messages: user_msg.clone(),
        tools: Vec::new(),
    });
    assert_eq!(
        or_body["reasoning"],
        json!({ "effort": "high", "max_tokens": 4096 })
    );

    let or_off_spec = or_provider
        .resolve_call(
            ModelCallRequest::for_provider("openrouter", "").with_reasoning(disabled_reasoning),
        )
        .expect("or off");
    assert_eq!(
        or_provider.build_wire_payload(&ModelRequest {
            call_spec: or_off_spec,
            messages: user_msg,
            tools: Vec::new(),
        })["reasoning"],
        json!({ "enabled": false })
    );
}

#[test]
fn anthropic_thinking_modes_budget_clamping_cache_control_and_strict_conflicts() {
    // Budget mode derives budget from effort clamped to max_output_tokens - 1024, omitting temp/top_p on wire.
    let budget_provider = AnthropicMessagesProvider::new(
        "anthropic",
        ProviderEndpointRequest::new(
            "https://api.anthropic.com",
            "claude-sonnet-4-5-20250929",
            "sk",
        )
        .resolve()
        .expect("ok"),
    );
    let budget_spec = budget_provider
        .resolve_call(
            ModelCallRequest::for_provider("anthropic", "")
                .with_max_output_tokens(4096)
                .with_temperature(0.7)
                .with_top_p(0.9)
                .with_top_k(40)
                .with_cache_retention(CacheRetention::Long)
                .with_service_tier(ServiceTier::Auto)
                .with_metadata("user_id", "usr-1")
                .with_reasoning(ReasoningConfig {
                    enabled: Some(true),
                    effort: Some(ReasoningEffort::Medium),
                    ..Default::default()
                }),
        )
        .expect("budget resolves under Ignore");
    let budget_body = budget_provider.build_wire_payload(&ModelRequest {
        call_spec: budget_spec,
        messages: vec![
            Message::text(Role::System, "system rule"),
            Message::text(Role::User, "solve"),
        ],
        tools: Vec::new(),
    });
    assert_eq!(
        budget_body["thinking"],
        json!({ "type": "enabled", "budget_tokens": 3072 })
    );
    assert!(budget_body.get("temperature").is_none());
    assert!(budget_body.get("top_p").is_none());
    assert_eq!(budget_body["top_k"], 40);
    assert_eq!(
        budget_body["system"][0]["cache_control"],
        json!({ "type": "ephemeral", "ttl": "1h" })
    );
    assert_eq!(
        budget_body["messages"][0]["content"][0]["cache_control"],
        json!({ "type": "ephemeral", "ttl": "1h" })
    );
    assert_eq!(budget_body["service_tier"], "auto");
    assert_eq!(budget_body["metadata"], json!({ "user_id": "usr-1" }));

    // Adaptive mode for Claude 4.6+ emits thinking.adaptive + output_config.effort.
    let adaptive_spec = budget_provider
        .resolve_call(
            ModelCallRequest::for_provider("anthropic", "claude-opus-4-6")
                .with_max_output_tokens(8192)
                .with_cache_retention(CacheRetention::Short)
                .with_reasoning(ReasoningConfig {
                    enabled: Some(true),
                    effort: Some(ReasoningEffort::High),
                    ..Default::default()
                }),
        )
        .expect("adaptive resolves");
    let adaptive_body = budget_provider.build_wire_payload(&ModelRequest {
        call_spec: adaptive_spec,
        messages: vec![Message::text(Role::User, "plan")],
        tools: Vec::new(),
    });
    assert_eq!(adaptive_body["thinking"], json!({ "type": "adaptive" }));
    assert_eq!(adaptive_body["output_config"], json!({ "effort": "high" }));
    assert_eq!(
        adaptive_body["messages"][0]["content"][0]["cache_control"],
        json!({ "type": "ephemeral" })
    );

    // Budget boundary failures (<1024, >=max_output_tokens, and max_output_tokens<=1024) always fail fast.
    assert!(matches!(
        budget_provider.resolve_call(
            ModelCallRequest::for_provider("anthropic", "")
                .with_max_output_tokens(4096)
                .with_reasoning(ReasoningConfig {
                    enabled: Some(true),
                    budget_tokens: Some(4096),
                    ..Default::default()
                })
        ),
        Err(LlmError::InvalidRequest(_))
    ));
    assert!(matches!(
        budget_provider.resolve_call(
            ModelCallRequest::for_provider("anthropic", "")
                .with_max_output_tokens(1024)
                .with_reasoning(ReasoningConfig {
                    enabled: Some(true),
                    effort: Some(ReasoningEffort::Low),
                    ..Default::default()
                })
        ),
        Err(LlmError::InvalidRequest(_))
    ));

    // Mode override (Budget) applies even to claude-opus-4-6.
    let mut forced_req =
        ProviderEndpointRequest::new("https://api.anthropic.com", "claude-opus-4-6", "sk");
    forced_req.anthropic_compat.thinking_mode = Some(AnthropicThinkingMode::Budget);
    forced_req.unsupported_option_policy = UnsupportedOptionPolicy::Strict;
    let forced_provider =
        AnthropicMessagesProvider::new("anthropic", forced_req.resolve().expect("ok"));
    assert!(matches!(
        forced_provider.resolve_call(
            ModelCallRequest::for_provider("anthropic", "")
                .with_temperature(0.2)
                .with_reasoning(ReasoningConfig {
                    enabled: Some(true),
                    effort: Some(ReasoningEffort::Low),
                    ..Default::default()
                })
        ),
        Err(LlmError::InvalidRequest(_))
    ));
}

#[test]
fn openai_responses_options_and_cross_protocol_tool_choice_invariants_hold() {
    let mut rsp_req = ProviderEndpointRequest::new("https://api.openai.com/v1", "gpt-5", "sk");
    rsp_req.responses_compat.store = Some(false);
    rsp_req.responses_compat.include_encrypted_reasoning = Some(true);
    let rsp_provider = OpenAiResponsesProvider::new("rsp", rsp_req.resolve().expect("ok"));
    let rsp_spec = rsp_provider
        .resolve_call(
            ModelCallRequest::for_provider("rsp", "")
                .with_reasoning(ReasoningConfig {
                    effort: Some(ReasoningEffort::High),
                    summary: Some(ReasoningSummaryMode::Detailed),
                    ..Default::default()
                })
                .with_prompt_cache_key("sess-key")
                .with_cache_retention(CacheRetention::Long)
                .with_service_tier(ServiceTier::Flex)
                .with_metadata("run", "r1"),
        )
        .expect("rsp spec");
    // Empty tools: tool_choice and parallel_tool_calls MUST NOT be emitted on any protocol.
    let empty_tools_body = rsp_provider.build_wire_payload(&ModelRequest {
        call_spec: rsp_spec,
        messages: vec![Message::text(Role::User, "hi")],
        tools: Vec::new(),
    });
    assert_eq!(
        empty_tools_body["reasoning"],
        json!({ "effort": "high", "summary": "detailed" })
    );
    assert_eq!(empty_tools_body["store"], false);
    assert_eq!(
        empty_tools_body["include"],
        json!(["reasoning.encrypted_content"])
    );
    assert_eq!(empty_tools_body["prompt_cache_key"], "sess-key");
    assert_eq!(empty_tools_body["prompt_cache_retention"], "24h");
    assert_eq!(empty_tools_body["service_tier"], "flex");
    assert_eq!(empty_tools_body["metadata"]["run"], "r1");
    assert!(empty_tools_body.get("tool_choice").is_none());
    assert!(empty_tools_body.get("parallel_tool_calls").is_none());

    let tools = vec![ToolSchema {
        name: "search".to_owned(),
        description: "search".to_owned(),
        parameters_schema: json!({"type": "object"}),
        strict: None,
    }];

    // Named tool_choice + parallel_tool_calls across all 3 protocols.
    let rsp_named = rsp_provider
        .resolve_call(
            ModelCallRequest::for_provider("rsp", "")
                .with_tool_choice(ToolChoice::Named {
                    name: "search".to_owned(),
                })
                .with_parallel_tool_calls(false),
        )
        .expect("rsp named");
    let rsp_tools_body = rsp_provider.build_wire_payload(&ModelRequest {
        call_spec: rsp_named,
        messages: vec![Message::text(Role::User, "hi")],
        tools: tools.clone(),
    });
    assert_eq!(
        rsp_tools_body["tool_choice"],
        json!({ "type": "function", "name": "search" })
    );
    assert_eq!(rsp_tools_body["parallel_tool_calls"], false);

    let chat_provider = OpenAiChatCompletionsProvider::new(
        "chat",
        ProviderEndpointRequest::new("https://api.openai.com/v1", "gpt-4o", "sk")
            .resolve()
            .expect("ok"),
    );
    let chat_no_tools = chat_provider
        .resolve_call(
            ModelCallRequest::for_provider("chat", "")
                .with_tool_choice(ToolChoice::Required)
                .with_parallel_tool_calls(false),
        )
        .expect("chat no tools");
    let chat_empty_body = chat_provider.build_wire_payload(&ModelRequest {
        call_spec: chat_no_tools,
        messages: vec![Message::text(Role::User, "hi")],
        tools: Vec::new(),
    });
    assert!(chat_empty_body.get("tool_choice").is_none());
    assert!(chat_empty_body.get("parallel_tool_calls").is_none());

    let chat_named = chat_provider
        .resolve_call(
            ModelCallRequest::for_provider("chat", "")
                .with_tool_choice(ToolChoice::Named {
                    name: "search".to_owned(),
                })
                .with_parallel_tool_calls(true),
        )
        .expect("chat named");
    let chat_tools_body = chat_provider.build_wire_payload(&ModelRequest {
        call_spec: chat_named,
        messages: vec![Message::text(Role::User, "hi")],
        tools: tools.clone(),
    });
    assert_eq!(
        chat_tools_body["tool_choice"],
        json!({ "type": "function", "function": { "name": "search" } })
    );
    assert_eq!(chat_tools_body["parallel_tool_calls"], true);

    // Anthropic: NEVER emit disable_parallel_tool_use when tool_choice is None; omit when tools empty.
    let ant_provider = AnthropicMessagesProvider::new("ant", endpoint_spec(5000));
    let ant_none = ant_provider
        .resolve_call(
            ModelCallRequest::for_provider("ant", "")
                .with_tool_choice(ToolChoice::None)
                .with_parallel_tool_calls(false),
        )
        .expect("ant none");
    assert!(
        ant_provider
            .build_wire_payload(&ModelRequest {
                call_spec: ant_none.clone(),
                messages: vec![Message::text(Role::User, "hi")],
                tools: Vec::new(),
            })
            .get("tool_choice")
            .is_none()
    );
    let ant_none_body = ant_provider.build_wire_payload(&ModelRequest {
        call_spec: ant_none,
        messages: vec![Message::text(Role::User, "hi")],
        tools: tools.clone(),
    });
    assert_eq!(ant_none_body["tool_choice"], json!({ "type": "none" }));

    let ant_named = ant_provider
        .resolve_call(
            ModelCallRequest::for_provider("ant", "")
                .with_tool_choice(ToolChoice::Named {
                    name: "search".to_owned(),
                })
                .with_parallel_tool_calls(false),
        )
        .expect("ant named");
    let ant_named_body = ant_provider.build_wire_payload(&ModelRequest {
        call_spec: ant_named,
        messages: vec![Message::text(Role::User, "hi")],
        tools,
    });
    assert_eq!(
        ant_named_body["tool_choice"],
        json!({
            "type": "tool",
            "name": "search",
            "disable_parallel_tool_use": true
        })
    );
}

#[tokio::test]
async fn inherits_endpoint_defaults_merges_extensions_headers_and_rejects_guards() {
    let sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let transport = Arc::new(MockHttpTransport::with_steps(vec![MockStep::Immediate {
        status: 200,
        chunks: vec![Bytes::from_static(sse.as_bytes())],
    }]));

    let mut req =
        ProviderEndpointRequest::new("https://openrouter.ai/api/v1", "openai/gpt-4o", "sk-root");
    req.default_headers = BTreeMap::from([
        ("X-Title".to_owned(), "HameoBase".to_owned()),
        ("HTTP-Referer".to_owned(), "https://hameo.local".to_owned()),
    ]);
    req.default_options = ModelCallOptions {
        reasoning: Some(ReasoningConfig {
            effort: Some(ReasoningEffort::Medium),
            ..Default::default()
        }),
        extensions: hameo_llm::ProviderExtensions {
            extra_body: BTreeMap::from([(
                "reasoning".to_owned(),
                json!({ "exclude": true, "nested": { "a": 1 } }),
            )]),
            extra_headers: BTreeMap::from([("X-Call-Tag".to_owned(), "base".to_owned())]),
        },
        ..Default::default()
    };

    let provider = OpenAiChatCompletionsProvider::with_transport(
        "openrouter",
        req.resolve().expect("resolve"),
        transport.clone(),
    );

    // Reject protected body key and forbidden header in resolve_call regardless of Ignore policy.
    assert!(matches!(
        provider.resolve_call(
            ModelCallRequest::for_provider("openrouter", "").with_extra_body("messages", json!([]))
        ),
        Err(LlmError::InvalidRequest(_))
    ));
    assert!(matches!(
        provider.resolve_call(
            ModelCallRequest::for_provider("openrouter", "")
                .with_extra_header("Authorization", "Bearer stolen")
        ),
        Err(LlmError::InvalidRequest(_))
    ));

    // Reject unknown Named tool choice in stream_call before touching transport.
    let unknown_named_spec = provider
        .resolve_call(
            ModelCallRequest::for_provider("openrouter", "").with_tool_choice(ToolChoice::Named {
                name: "nonexistent".to_owned(),
            }),
        )
        .expect("named syntax ok");
    let cancel = CancellationToken::new();
    let bad_stream = provider
        .stream_call(
            &ModelRequest {
                call_spec: unknown_named_spec,
                messages: vec![Message::text(Role::User, "hi")],
                tools: Vec::new(),
            },
            &cancel,
        )
        .await;
    assert!(matches!(bad_stream, Err(LlmError::InvalidRequest(_))));
    assert!(transport.requests().is_empty());

    // Valid call inherits defaults, deep-merges reasoning extra_body, and merges headers cleanly.
    let call_spec = provider
        .resolve_call(
            ModelCallRequest::for_provider("openrouter", "")
                .with_extra_body("reasoning", json!({ "nested": { "b": 2 } }))
                .with_extra_header("x-title", "HameoOverride")
                .with_extra_header("X-Call-Tag", "per-call"),
        )
        .expect("valid call");
    let stream = provider
        .stream_call(
            &ModelRequest {
                call_spec,
                messages: vec![Message::text(Role::User, "hi")],
                tools: Vec::new(),
            },
            &cancel,
        )
        .await
        .expect("open stream");
    let _ = collect_model_stream(stream, &cancel, |_| {})
        .await
        .expect("collect");

    let recorded = transport.requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0].body["reasoning"],
        json!({
            "effort": "medium",
            "exclude": true,
            "nested": { "a": 1, "b": 2 }
        })
    );
    assert!(
        recorded[0]
            .headers
            .iter()
            .any(|(k, v)| k == "Authorization" && v == "Bearer sk-root")
    );
    assert!(
        recorded[0]
            .headers
            .iter()
            .any(|(k, v)| k == "x-title" && v == "HameoOverride")
    );
    assert!(
        recorded[0]
            .headers
            .iter()
            .any(|(k, v)| k == "X-Call-Tag" && v == "per-call")
    );
    assert!(
        recorded[0]
            .headers
            .iter()
            .any(|(k, v)| k == "HTTP-Referer" && v == "https://hameo.local")
    );
}

#[tokio::test]
async fn structured_output_wire_encoding_strict_normalization_and_refusal_response_ids() {
    let cancel = CancellationToken::new();

    // 1. OpenAI Chat Completions: normalize_for_strict + response_format + id + delta.refusal.
    let chat_transport = Arc::new(MockHttpTransport::with_steps(vec![MockStep::Immediate {
        status: 200,
        chunks: vec![Bytes::from_static(
            concat!(
                "data: {\"id\":\"chatcmpl-123\",\"choices\":[{\"delta\":{\"refusal\":\"Disallowed \"}}]}\n\n",
                "data: {\"id\":\"chatcmpl-123\",\"choices\":[{\"delta\":{\"refusal\":\"request.\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes(),
        )],
    }]));
    let chat_spec = ProviderEndpointRequest::new("https://api.openai.com/v1", "gpt-5", "sk-test")
        .resolve()
        .expect("resolve chat");
    let chat = OpenAiChatCompletionsProvider::with_transport(
        "openai-chat",
        chat_spec,
        chat_transport.clone(),
    );
    let call_spec = chat
        .resolve_call(
            ModelCallRequest::for_provider("openai-chat", "").with_output_format(
                OutputFormat::JsonSchema(JsonSchemaOutputSpec {
                    name: "reply".to_owned(),
                    description: Some("structured reply".to_owned()),
                    schema: json!({
                        "type": "object",
                        "properties": {
                            "status": { "type": "string" },
                            "note": { "type": "string" }
                        },
                        "required": ["status"]
                    }),
                    strict: Some(true),
                    normalize_for_strict: true,
                }),
            ),
        )
        .expect("resolve normalized json schema");
    let stream = chat
        .stream_call(
            &ModelRequest {
                call_spec,
                messages: vec![Message::text(Role::User, "hi")],
                tools: Vec::new(),
            },
            &cancel,
        )
        .await
        .expect("open chat stream");
    let chat_resp = collect_model_stream(stream, &cancel, |_| {})
        .await
        .expect("collect chat");
    assert_eq!(
        chat_resp.provider_response_id.as_deref(),
        Some("chatcmpl-123")
    );
    assert_eq!(chat_resp.refusal.as_deref(), Some("Disallowed request."));
    let chat_reqs = chat_transport.requests();
    assert_eq!(chat_reqs.len(), 1);
    assert_eq!(chat_reqs[0].body["response_format"]["type"], "json_schema");
    assert_eq!(
        chat_reqs[0].body["response_format"]["json_schema"]["strict"],
        true
    );
    assert_eq!(
        chat_reqs[0].body["response_format"]["json_schema"]["schema"]["additionalProperties"],
        false
    );
    assert_eq!(
        chat_reqs[0].body["response_format"]["json_schema"]["schema"]["properties"]["note"],
        json!({ "anyOf": [{ "type": "string" }, { "type": "null" }] })
    );

    // DeepSeek profile rejects JsonSchema under Strict and omits it under Ignore.
    let mut ds_strict_req =
        ProviderEndpointRequest::new("https://api.deepseek.com/v1", "deepseek-chat", "sk-ds");
    ds_strict_req.profile = ProviderProfile::DeepSeek;
    ds_strict_req.unsupported_option_policy = UnsupportedOptionPolicy::Strict;
    let ds_strict = OpenAiChatCompletionsProvider::new(
        "deepseek",
        ds_strict_req.resolve().expect("ds resolve"),
    );
    assert!(matches!(
        ds_strict.resolve_call(
            ModelCallRequest::for_provider("deepseek", "")
                .with_json_schema_output("out", json!({"type": "object"})),
        ),
        Err(LlmError::InvalidRequest(_))
    ));

    // 2. OpenAI Responses: text.format deep-merges with extra_body.text.verbosity + refusal + id.
    let resp_transport = Arc::new(MockHttpTransport::with_steps(vec![MockStep::Immediate {
        status: 200,
        chunks: vec![Bytes::from_static(
            concat!(
                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_abc\"}}\n\n",
                "data: {\"type\":\"response.refusal.delta\",\"delta\":\"Cannot comply.\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_abc\"}}\n\n"
            )
            .as_bytes(),
        )],
    }]));
    let resp_spec = ProviderEndpointRequest::new("https://api.openai.com/v1", "gpt-5", "sk-test")
        .resolve()
        .expect("resolve resp");
    let responses = OpenAiResponsesProvider::with_transport(
        "openai-responses",
        resp_spec,
        resp_transport.clone(),
    );
    let resp_call = responses
        .resolve_call(
            ModelCallRequest::for_provider("openai-responses", "")
                .with_json_schema_output("summary", json!({ "type": "object" }))
                .with_extra_body("text", json!({ "verbosity": "low" })),
        )
        .expect("resolve resp call");
    let resp_stream = responses
        .stream_call(
            &ModelRequest {
                call_spec: resp_call,
                messages: vec![Message::text(Role::User, "hi")],
                tools: Vec::new(),
            },
            &cancel,
        )
        .await
        .expect("open resp stream");
    let resp_out = collect_model_stream(resp_stream, &cancel, |_| {})
        .await
        .expect("collect resp");
    assert_eq!(resp_out.provider_response_id.as_deref(), Some("resp_abc"));
    assert_eq!(resp_out.refusal.as_deref(), Some("Cannot comply."));
    let resp_reqs = resp_transport.requests();
    assert_eq!(resp_reqs[0].body["text"]["format"]["type"], "json_schema");
    assert_eq!(resp_reqs[0].body["text"]["format"]["name"], "summary");
    assert_eq!(resp_reqs[0].body["text"]["verbosity"], "low");

    // 3. Anthropic Messages: output_config.effort + output_config.format combined + msg id capture.
    let ant_transport = Arc::new(MockHttpTransport::with_steps(vec![MockStep::Immediate {
        status: 200,
        chunks: vec![Bytes::from_static(
            concat!(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_xyz\",\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"{\\\"ok\\\":true}\"}}\n\n",
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n",
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
            )
            .as_bytes(),
        )],
    }]));
    let mut ant_cfg =
        ProviderEndpointRequest::new("https://api.anthropic.com", "claude-opus-4-6", "sk-ant");
    ant_cfg.unsupported_option_policy = UnsupportedOptionPolicy::Strict;
    let anthropic = AnthropicMessagesProvider::with_transport(
        "anthropic",
        ant_cfg.resolve().expect("ant resolve"),
        ant_transport.clone(),
    );
    assert!(matches!(
        anthropic.resolve_call(
            ModelCallRequest::for_provider("anthropic", "").with_json_object_output(),
        ),
        Err(LlmError::InvalidRequest(_))
    ));
    let ant_call = anthropic
        .resolve_call(
            ModelCallRequest::for_provider("anthropic", "")
                .with_reasoning(ReasoningConfig {
                    enabled: Some(true),
                    effort: Some(ReasoningEffort::High),
                    ..Default::default()
                })
                .with_json_schema_output("out", json!({ "type": "object" })),
        )
        .expect("ant call");
    let ant_stream = anthropic
        .stream_call(
            &ModelRequest {
                call_spec: ant_call,
                messages: vec![Message::text(Role::User, "hi")],
                tools: Vec::new(),
            },
            &cancel,
        )
        .await
        .expect("open ant stream");
    let ant_out = collect_model_stream(ant_stream, &cancel, |_| {})
        .await
        .expect("collect ant");
    assert_eq!(ant_out.provider_response_id.as_deref(), Some("msg_xyz"));
    let ant_reqs = ant_transport.requests();
    assert_eq!(
        ant_reqs[0].body["output_config"],
        json!({
            "effort": "high",
            "format": {
                "type": "json_schema",
                "schema": { "type": "object" }
            }
        })
    );
}

#[tokio::test]
async fn mid_conversation_effort_markers_freeze_inline_with_beta_or_strip_safely() {
    let cancel = CancellationToken::new();
    let messages_with_change = vec![
        Message::text(Role::User, "turn 1"),
        Message::text(Role::Assistant, "reply 1"),
        Message::effort_change(Some(ReasoningEffort::Medium), Some(ReasoningEffort::High)),
        Message::text(Role::User, "turn 2"),
    ];

    // 1. Anthropic default conservative (Claude 4.6) strips marker & omits beta header.
    let ant_default = AnthropicMessagesProvider::new(
        "ant",
        ProviderEndpointRequest::new("https://api.anthropic.com", "claude-opus-4-6", "sk-ant")
            .resolve()
            .expect("resolve"),
    );
    let call_high = ant_default
        .resolve_call(
            ModelCallRequest::for_provider("ant", "").with_reasoning(ReasoningConfig {
                enabled: Some(true),
                effort: Some(ReasoningEffort::High),
                ..Default::default()
            }),
        )
        .expect("call high");
    let body_default = ant_default.build_wire_payload(&ModelRequest {
        call_spec: call_high,
        messages: messages_with_change.clone(),
        tools: Vec::new(),
    });
    assert_eq!(body_default["output_config"]["effort"], "high");
    assert_eq!(body_default["messages"].as_array().expect("msgs").len(), 3);

    // 2. Anthropic explicit supports_mid_conversation_effort = Some(true): freezes top-level,
    // emits inline control message without merging surrounding turns, and merges anthropic-beta.
    let ant_transport = Arc::new(MockHttpTransport::with_steps(vec![MockStep::Immediate {
        status: 200,
        chunks: vec![Bytes::from_static(
            concat!(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\n",
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
            )
            .as_bytes(),
        )],
    }]));
    let mut ant_inline_cfg =
        ProviderEndpointRequest::new("https://api.anthropic.com", "claude-opus-4-6", "sk-ant");
    ant_inline_cfg
        .anthropic_compat
        .supports_mid_conversation_effort = Some(true);
    let ant_inline = AnthropicMessagesProvider::with_transport(
        "ant-inline",
        ant_inline_cfg.resolve().expect("resolve"),
        ant_transport.clone(),
    );
    let ant_inline_call = ant_inline
        .resolve_call(
            ModelCallRequest::for_provider("ant-inline", "")
                .with_reasoning(ReasoningConfig {
                    enabled: Some(true),
                    effort: Some(ReasoningEffort::High),
                    ..Default::default()
                })
                .with_extra_header("anthropic-beta", "interleaved-thinking-2025-05-14"),
        )
        .expect("ant inline call");
    let s = ant_inline
        .stream_call(
            &ModelRequest {
                call_spec: ant_inline_call,
                messages: messages_with_change.clone(),
                tools: Vec::new(),
            },
            &cancel,
        )
        .await
        .expect("stream");
    let _ = collect_model_stream(s, &cancel, |_| {}).await.expect("ok");

    let recorded = ant_transport.requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].body["output_config"]["effort"], "medium");
    let wire_msgs = recorded[0].body["messages"].as_array().expect("msgs");
    assert_eq!(wire_msgs.len(), 4);
    assert_eq!(
        wire_msgs[2],
        json!({
            "role": "system",
            "content": [],
            "output_config": { "effort": "high" }
        })
    );
    let beta_headers: Vec<_> = recorded[0]
        .headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case("anthropic-beta"))
        .collect();
    assert_eq!(beta_headers.len(), 1);
    assert_eq!(
        beta_headers[0].1,
        "interleaved-thinking-2025-05-14,mid-conversation-output-config-2026-07-01"
    );

    // 3. OpenAI Responses: default gpt-5 strips; explicit Some(true) freezes top-level & coalesces.
    let resp_default = OpenAiResponsesProvider::new(
        "resp-default",
        ProviderEndpointRequest::new("https://api.openai.com/v1", "gpt-5", "sk-oai")
            .resolve()
            .expect("resolve"),
    );
    let resp_call_default = resp_default
        .resolve_call(
            ModelCallRequest::for_provider("resp-default", "").with_reasoning(ReasoningConfig {
                enabled: Some(true),
                effort: Some(ReasoningEffort::High),
                ..Default::default()
            }),
        )
        .expect("resp default call");
    let resp_body_default = resp_default.build_wire_payload(&ModelRequest {
        call_spec: resp_call_default,
        messages: messages_with_change.clone(),
        tools: Vec::new(),
    });
    assert_eq!(resp_body_default["reasoning"]["effort"], "high");
    assert!(
        resp_body_default["input"]
            .as_array()
            .expect("input")
            .iter()
            .all(|item| item["type"] != "configuration_update")
    );

    let mut resp_inline_cfg =
        ProviderEndpointRequest::new("https://api.openai.com/v1", "gpt-5", "sk-oai");
    resp_inline_cfg
        .responses_compat
        .supports_mid_conversation_effort = Some(true);
    let resp_inline =
        OpenAiResponsesProvider::new("resp-inline", resp_inline_cfg.resolve().expect("resolve"));
    let resp_call_inline = resp_inline
        .resolve_call(
            ModelCallRequest::for_provider("resp-inline", "").with_reasoning(ReasoningConfig {
                enabled: Some(true),
                effort: Some(ReasoningEffort::XHigh),
                ..Default::default()
            }),
        )
        .expect("resp inline call");
    let coalesced_messages = vec![
        Message::text(Role::User, "turn 1"),
        Message::effort_change(Some(ReasoningEffort::Medium), Some(ReasoningEffort::High)),
        Message::effort_change(Some(ReasoningEffort::High), Some(ReasoningEffort::XHigh)),
        Message::text(Role::User, "turn 2"),
    ];
    let resp_body_inline = resp_inline.build_wire_payload(&ModelRequest {
        call_spec: resp_call_inline,
        messages: coalesced_messages,
        tools: Vec::new(),
    });
    assert_eq!(resp_body_inline["reasoning"]["effort"], "medium");
    assert_eq!(
        resp_body_inline["input"],
        json!([
            {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "turn 1" }]
            },
            {
                "type": "configuration_update",
                "reasoning": { "effort": "xhigh" }
            },
            {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "turn 2" }]
            }
        ])
    );

    // 4. OpenAI Chat Completions always strips effort markers cleanly.
    let chat = OpenAiChatCompletionsProvider::new(
        "chat",
        ProviderEndpointRequest::new("https://api.openai.com/v1", "gpt-5", "sk-oai")
            .resolve()
            .expect("resolve"),
    );
    let chat_call = chat
        .resolve_call(ModelCallRequest::for_provider("chat", ""))
        .expect("chat call");
    let chat_body = chat.build_wire_payload(&ModelRequest {
        call_spec: chat_call,
        messages: messages_with_change,
        tools: Vec::new(),
    });
    assert_eq!(chat_body["messages"].as_array().expect("msgs").len(), 3);
}

#[tokio::test]
async fn openai_responses_continuation_delta_reset_fallback_isolation_and_store_guard() {
    let cancel = CancellationToken::new();

    // Part A: store == Some(false) + non-Stateless ALWAYS fails regardless of UnsupportedOptionPolicy::Ignore.
    let mut no_store_cfg =
        ProviderEndpointRequest::new("https://api.openai.com/v1", "gpt-5", "sk-oai");
    no_store_cfg.responses_compat.store = Some(false);
    no_store_cfg.unsupported_option_policy = UnsupportedOptionPolicy::Ignore;
    let no_store_provider = OpenAiResponsesProvider::new(
        "no-store",
        no_store_cfg.resolve().expect("resolve no store"),
    );
    assert!(matches!(
        no_store_provider.resolve_call(
            ModelCallRequest::for_provider("no-store", "")
                .with_auto_chain(Some("sess-a".to_owned())),
        ),
        Err(LlmError::InvalidRequest(_))
    ));

    // Part B: AutoChain delta, concurrent scope isolation, invariant reset, HTTP 404 fallback,
    // re-chaining after fallback, and Conversation mode.
    let sse_completed = |id: &str, text: &str| -> Bytes {
        Bytes::from(format!(
            "data: {{\"type\":\"response.created\",\"response\":{{\"id\":\"{id}\"}}}}\n\n\
             data: {{\"type\":\"response.output_text.delta\",\"delta\":\"{text}\"}}\n\n\
             data: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"{id}\",\"output\":[{{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"{text}\"}}]}}]}}}}\n\n"
        ))
    };

    let transport = Arc::new(MockHttpTransport::with_steps(vec![
        // 0: Session A step 1 -> full, resp_a1
        MockStep::Immediate {
            status: 200,
            chunks: vec![sse_completed("resp_a1", "a1")],
        },
        // 1: Session A step 2 -> incremental (prev = resp_a1), resp_a2
        MockStep::Immediate {
            status: 200,
            chunks: vec![sse_completed("resp_a2", "a2")],
        },
        // 2: Session B step 1 -> full (isolated from Session A), resp_b1
        MockStep::Immediate {
            status: 200,
            chunks: vec![sse_completed("resp_b1", "b1")],
        },
        // 3: Session A step 3 (temperature changed) -> full reset, resp_a3
        MockStep::Immediate {
            status: 200,
            chunks: vec![sse_completed("resp_a3", "a3")],
        },
        // 4: Session A step 4 tries prev = resp_a3 -> HTTP 404 stale error
        MockStep::Immediate {
            status: 404,
            chunks: vec![Bytes::from_static(
                br#"{"error":{"code":"previous_response_not_found","message":"Previous response resp_a3 not found"}}"#,
            )],
        },
        // 5: Transparent single-shot full fallback -> resp_a4
        MockStep::Immediate {
            status: 200,
            chunks: vec![sse_completed("resp_a4", "a4")],
        },
        // 6: Session A step 5 re-chains off resp_a4 -> resp_a5
        MockStep::Immediate {
            status: 200,
            chunks: vec![sse_completed("resp_a5", "a5")],
        },
        // 7: Explicit Conversation mode
        MockStep::Immediate {
            status: 200,
            chunks: vec![sse_completed("resp_conv", "conv ok")],
        },
    ]));

    let provider = OpenAiResponsesProvider::with_transport(
        "oai-resp",
        ProviderEndpointRequest::new("https://api.openai.com/v1", "gpt-5", "sk-oai")
            .resolve()
            .expect("resolve"),
        transport.clone(),
    );

    let run_step = |req_opts: ModelCallRequest, msgs: Vec<Message>| {
        let provider = provider.clone();
        let cancel = cancel.clone();
        async move {
            let call_spec = provider.resolve_call(req_opts).expect("resolve");
            let stream = provider
                .stream_call(
                    &ModelRequest {
                        call_spec,
                        messages: msgs,
                        tools: Vec::new(),
                    },
                    &cancel,
                )
                .await
                .expect("stream open");
            collect_model_stream(stream, &cancel, |_| {})
                .await
                .expect("collect")
        }
    };

    // 0: A1
    let r0 = run_step(
        ModelCallRequest::for_provider("oai-resp", "")
            .with_temperature(0.2)
            .with_auto_chain(Some("sess-a".to_owned())),
        vec![Message::text(Role::User, "u1")],
    )
    .await;
    assert_eq!(r0.provider_response_id.as_deref(), Some("resp_a1"));

    // 1: A2 (incremental)
    let r1 = run_step(
        ModelCallRequest::for_provider("oai-resp", "")
            .with_temperature(0.2)
            .with_auto_chain(Some("sess-a".to_owned())),
        vec![
            Message::text(Role::User, "u1"),
            Message::text(Role::Assistant, "a1"),
            Message::text(Role::User, "u2"),
        ],
    )
    .await;
    assert_eq!(r1.provider_response_id.as_deref(), Some("resp_a2"));

    // 2: B1 (concurrent scope isolation)
    let rb = run_step(
        ModelCallRequest::for_provider("oai-resp", "")
            .with_temperature(0.2)
            .with_auto_chain(Some("sess-b".to_owned())),
        vec![Message::text(Role::User, "ub1")],
    )
    .await;
    assert_eq!(rb.provider_response_id.as_deref(), Some("resp_b1"));

    // 3: A3 (temperature change -> full reset)
    let msgs_a3 = vec![
        Message::text(Role::User, "u1"),
        Message::text(Role::Assistant, "a1"),
        Message::text(Role::User, "u2"),
        Message::text(Role::Assistant, "a2"),
        Message::text(Role::User, "u3"),
    ];
    let r3 = run_step(
        ModelCallRequest::for_provider("oai-resp", "")
            .with_temperature(0.7)
            .with_auto_chain(Some("sess-a".to_owned())),
        msgs_a3.clone(),
    )
    .await;
    assert_eq!(r3.provider_response_id.as_deref(), Some("resp_a3"));

    // 4 -> 5: A4 tries prev=resp_a3 -> 404 -> transparent full retry -> resp_a4
    let mut msgs_a4 = msgs_a3;
    msgs_a4.push(Message::text(Role::Assistant, "a3"));
    msgs_a4.push(Message::text(Role::User, "u4"));
    let r4 = run_step(
        ModelCallRequest::for_provider("oai-resp", "")
            .with_temperature(0.7)
            .with_auto_chain(Some("sess-a".to_owned())),
        msgs_a4.clone(),
    )
    .await;
    assert_eq!(r4.provider_response_id.as_deref(), Some("resp_a4"));

    // 6: A5 chains off resp_a4!
    let mut msgs_a5 = msgs_a4;
    msgs_a5.push(Message::text(Role::Assistant, "a4"));
    msgs_a5.push(Message::text(Role::User, "u5"));
    let r5 = run_step(
        ModelCallRequest::for_provider("oai-resp", "")
            .with_temperature(0.7)
            .with_auto_chain(Some("sess-a".to_owned())),
        msgs_a5,
    )
    .await;
    assert_eq!(r5.provider_response_id.as_deref(), Some("resp_a5"));

    // 7: Conversation mode
    let r_conv = run_step(
        ModelCallRequest::for_provider("oai-resp", "").with_conversation_id("conv_123"),
        vec![Message::text(Role::User, "in conv")],
    )
    .await;
    assert_eq!(r_conv.provider_response_id.as_deref(), Some("resp_conv"));

    let reqs = transport.requests();
    assert_eq!(reqs.len(), 8);
    assert!(reqs[0].body.get("previous_response_id").is_none());
    assert_eq!(reqs[1].body["previous_response_id"], "resp_a1");
    assert_eq!(reqs[1].body["input"].as_array().expect("delta").len(), 1);
    assert!(reqs[2].body.get("previous_response_id").is_none());
    assert!(reqs[3].body.get("previous_response_id").is_none());
    assert_eq!(reqs[3].body["input"].as_array().expect("full").len(), 5);
    assert_eq!(reqs[4].body["previous_response_id"], "resp_a3");
    assert_eq!(reqs[4].body["input"].as_array().expect("delta").len(), 1);
    assert!(reqs[5].body.get("previous_response_id").is_none());
    assert_eq!(reqs[5].body["input"].as_array().expect("full").len(), 7);
    assert_eq!(reqs[6].body["previous_response_id"], "resp_a4");
    assert_eq!(reqs[6].body["input"].as_array().expect("delta").len(), 1);
    assert_eq!(reqs[7].body["conversation"], "conv_123");
    assert!(reqs[7].body.get("previous_response_id").is_none());

    // Part C: Pre-output SSE response.failed (`previous_response_not_found`) fallback without
    // leaking the failed response_id.
    let sse_fb_transport = Arc::new(MockHttpTransport::with_steps(vec![
        MockStep::Immediate {
            status: 200,
            chunks: vec![sse_completed("resp_seed", "seed")],
        },
        MockStep::Immediate {
            status: 200,
            chunks: vec![Bytes::from_static(
                concat!(
                    "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_failed\"}}\n\n",
                    "data: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp_failed\",\"error\":{\"code\":\"previous_response_not_found\",\"message\":\"stale\"}}}\n\n"
                )
                .as_bytes(),
            )],
        },
        MockStep::Immediate {
            status: 200,
            chunks: vec![sse_completed("resp_recovered", "Recovered")],
        },
    ]));
    let sse_fb_provider = OpenAiResponsesProvider::with_transport(
        "oai-sse-fb",
        ProviderEndpointRequest::new("https://api.openai.com/v1", "gpt-5", "sk-oai")
            .resolve()
            .expect("resolve"),
        sse_fb_transport.clone(),
    );
    let s0_spec = sse_fb_provider
        .resolve_call(
            ModelCallRequest::for_provider("oai-sse-fb", "").with_auto_chain(Some("s".to_owned())),
        )
        .expect("s0");
    let s0 = sse_fb_provider
        .stream_call(
            &ModelRequest {
                call_spec: s0_spec,
                messages: vec![Message::text(Role::User, "hello")],
                tools: Vec::new(),
            },
            &cancel,
        )
        .await
        .expect("s0 open");
    let _ = collect_model_stream(s0, &cancel, |_| {})
        .await
        .expect("s0 collect");

    let s1_spec = sse_fb_provider
        .resolve_call(
            ModelCallRequest::for_provider("oai-sse-fb", "").with_continuation(
                ContinuationConfig {
                    mode: ContinuationMode::AutoChain,
                    fallback_to_full: true,
                    scope_key: Some("s".to_owned()),
                },
            ),
        )
        .expect("s1");
    let s1 = sse_fb_provider
        .stream_call(
            &ModelRequest {
                call_spec: s1_spec,
                messages: vec![
                    Message::text(Role::User, "hello"),
                    Message::text(Role::Assistant, "seed"),
                    Message::text(Role::User, "next"),
                ],
                tools: Vec::new(),
            },
            &cancel,
        )
        .await
        .expect("s1 open");
    let s1_out = collect_model_stream(s1, &cancel, |_| {})
        .await
        .expect("s1 recovered");
    assert_eq!(
        s1_out.provider_response_id.as_deref(),
        Some("resp_recovered")
    );
    assert_eq!(
        s1_out.message.parts,
        vec![ContentPart::Text {
            text: "Recovered".to_owned()
        }]
    );
    let fb_reqs = sse_fb_transport.requests();
    assert_eq!(fb_reqs.len(), 3);
    assert_eq!(fb_reqs[1].body["previous_response_id"], "resp_seed");
    assert!(fb_reqs[2].body.get("previous_response_id").is_none());
    assert_eq!(fb_reqs[2].body["input"].as_array().expect("full").len(), 3);
}

#[tokio::test]
async fn response_header_hang_times_out_and_supports_preemptive_cancel() {
    let cancel = CancellationToken::new();

    // Subcase 1: Chat Completions response-header hang times out cleanly with zero retries.
    let chat_transport = Arc::new(MockHttpTransport::with_steps(vec![
        MockStep::HangingHeaders,
    ]));
    let chat_provider = OpenAiChatCompletionsProvider::with_transport(
        "openai-chat",
        endpoint_spec(60),
        chat_transport.clone(),
    );
    let chat_call_spec = chat_provider
        .resolve_call(ModelCallRequest::for_provider("openai-chat", ""))
        .expect("resolve chat");
    let chat_req = ModelRequest {
        call_spec: chat_call_spec,
        messages: vec![Message::text(Role::User, "hi")],
        tools: Vec::new(),
    };

    let start = Instant::now();
    let chat_err = match chat_provider.stream_call(&chat_req, &cancel).await {
        Ok(_) => panic!("expected response header timeout error"),
        Err(err) => err,
    };
    assert!(start.elapsed() < Duration::from_secs(1));
    match &chat_err {
        LlmError::ProviderTransport(msg) => {
            assert!(msg.contains("response header timeout"), "msg: {msg}");
            assert!(msg.contains("60 ms"), "msg: {msg}");
        }
        other => panic!("expected ProviderTransport, got {other:?}"),
    }
    assert_eq!(chat_transport.requests().len(), 1);

    // Subcase 2: OpenAI Responses response-header hang times out with zero fallback retries.
    let rsp_transport = Arc::new(MockHttpTransport::with_steps(vec![
        MockStep::HangingHeaders,
    ]));
    let rsp_provider = OpenAiResponsesProvider::with_transport(
        "openai-responses",
        endpoint_spec(60),
        rsp_transport.clone(),
    );
    let rsp_call_spec = rsp_provider
        .resolve_call(
            ModelCallRequest::for_provider("openai-responses", "")
                .with_resume_from_response("resp_prev"),
        )
        .expect("resolve responses");
    let rsp_req = ModelRequest {
        call_spec: rsp_call_spec,
        messages: vec![Message::text(Role::User, "hi")],
        tools: Vec::new(),
    };

    let rsp_start = Instant::now();
    let rsp_err = match rsp_provider.stream_call(&rsp_req, &cancel).await {
        Ok(_) => panic!("expected responses header timeout error"),
        Err(err) => err,
    };
    assert!(rsp_start.elapsed() < Duration::from_secs(1));
    match &rsp_err {
        LlmError::ProviderTransport(msg) => {
            assert!(msg.contains("response header timeout"), "msg: {msg}");
        }
        other => panic!("expected ProviderTransport, got {other:?}"),
    }
    assert_eq!(rsp_transport.requests().len(), 1);

    // Subcase 3: Preemptive cancel interrupts waiting for response headers without waiting for timeout.
    let cancel_transport = Arc::new(MockHttpTransport::with_steps(vec![
        MockStep::HangingHeaders,
    ]));
    let cancel_provider = OpenAiChatCompletionsProvider::with_transport(
        "openai-chat",
        endpoint_spec(60_000),
        cancel_transport.clone(),
    );
    let cancel_call_spec = cancel_provider
        .resolve_call(ModelCallRequest::for_provider("openai-chat", ""))
        .expect("resolve chat");
    let cancel_req = ModelRequest {
        call_spec: cancel_call_spec,
        messages: vec![Message::text(Role::User, "hi")],
        tools: Vec::new(),
    };

    let cancel_token = CancellationToken::new();
    let trigger = cancel_token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        trigger.cancel();
    });

    let cancel_start = Instant::now();
    let cancel_err = match cancel_provider
        .stream_call(&cancel_req, &cancel_token)
        .await
    {
        Ok(_) => panic!("expected cancellation error"),
        Err(err) => err,
    };
    assert!(cancel_start.elapsed() < Duration::from_secs(1));
    assert_eq!(cancel_err, LlmError::Cancelled);
    assert_eq!(cancel_transport.requests().len(), 1);
}

#[tokio::test]
async fn strict_tool_schemas_wire_encoding_and_compat_gating() {
    let strict_tool = ToolSchema {
        name: "read_file".to_owned(),
        description: "reads a file".to_owned(),
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" }
            },
            "required": ["path"],
            "additionalProperties": false
        }),
        strict: Some(true),
    };
    let cancel = CancellationToken::new();

    // 1. OpenAI Responses emits top-level `strict: true` on function tools.
    let rsp_provider = OpenAiResponsesProvider::new(
        "rsp",
        ProviderEndpointRequest::new("https://api.openai.com/v1", "gpt-5", "sk")
            .resolve()
            .expect("resolve rsp"),
    );
    let rsp_call = rsp_provider
        .resolve_call(ModelCallRequest::for_provider("rsp", ""))
        .expect("rsp call");
    let rsp_body = rsp_provider.build_wire_payload(&ModelRequest {
        call_spec: rsp_call,
        messages: vec![Message::text(Role::User, "hi")],
        tools: vec![strict_tool.clone()],
    });
    assert_eq!(rsp_body["tools"][0]["strict"], true);

    // 2. OpenAI Chat Completions emits `function.strict: true` for OpenAI, omits for DeepSeek under Ignore,
    //    and rejects for DeepSeek under Strict.
    let oai_chat = OpenAiChatCompletionsProvider::new(
        "oai-chat",
        ProviderEndpointRequest::new("https://api.openai.com/v1", "gpt-4o", "sk")
            .resolve()
            .expect("resolve oai"),
    );
    let oai_call = oai_chat
        .resolve_call(ModelCallRequest::for_provider("oai-chat", ""))
        .expect("oai call");
    let oai_body = oai_chat.build_wire_payload(&ModelRequest {
        call_spec: oai_call,
        messages: vec![Message::text(Role::User, "hi")],
        tools: vec![strict_tool.clone()],
    });
    assert_eq!(oai_body["tools"][0]["function"]["strict"], true);

    let mut ds_ignore_req =
        ProviderEndpointRequest::new("https://api.deepseek.com/v1", "deepseek-chat", "sk-ds");
    ds_ignore_req.profile = ProviderProfile::DeepSeek;
    ds_ignore_req.unsupported_option_policy = UnsupportedOptionPolicy::Ignore;
    let ds_ignore = OpenAiChatCompletionsProvider::new(
        "ds-ignore",
        ds_ignore_req.resolve().expect("ds ignore resolve"),
    );
    let ds_ignore_call = ds_ignore
        .resolve_call(ModelCallRequest::for_provider("ds-ignore", ""))
        .expect("ds call");
    let ds_ignore_body = ds_ignore.build_wire_payload(&ModelRequest {
        call_spec: ds_ignore_call,
        messages: vec![Message::text(Role::User, "hi")],
        tools: vec![strict_tool.clone()],
    });
    assert!(
        ds_ignore_body["tools"][0]["function"]
            .get("strict")
            .is_none()
    );

    let mut ds_strict_req =
        ProviderEndpointRequest::new("https://api.deepseek.com/v1", "deepseek-chat", "sk-ds");
    ds_strict_req.profile = ProviderProfile::DeepSeek;
    ds_strict_req.unsupported_option_policy = UnsupportedOptionPolicy::Strict;
    let ds_strict = OpenAiChatCompletionsProvider::with_transport(
        "ds-strict",
        ds_strict_req.resolve().expect("ds strict resolve"),
        Arc::new(MockHttpTransport::with_steps(vec![])),
    );
    let ds_strict_call = ds_strict
        .resolve_call(ModelCallRequest::for_provider("ds-strict", ""))
        .expect("ds strict call");
    let ds_err = match ds_strict
        .stream_call(
            &ModelRequest {
                call_spec: ds_strict_call,
                messages: vec![Message::text(Role::User, "hi")],
                tools: vec![strict_tool.clone()],
            },
            &cancel,
        )
        .await
    {
        Ok(_) => panic!("expected strict tool rejection on DeepSeek"),
        Err(err) => err,
    };
    assert!(matches!(ds_err, LlmError::InvalidRequest(_)));

    // 3. Anthropic Messages omits `strict` by default, rejects under Strict by default,
    //    and emits `strict: true` when `anthropic_compat.supports_strict_tools = Some(true)`.
    let mut ant_default_strict_req =
        ProviderEndpointRequest::new("https://api.anthropic.com", "claude-sonnet-4-5", "sk-ant");
    ant_default_strict_req.unsupported_option_policy = UnsupportedOptionPolicy::Strict;
    let ant_default = AnthropicMessagesProvider::with_transport(
        "ant-default",
        ant_default_strict_req.resolve().expect("ant resolve"),
        Arc::new(MockHttpTransport::with_steps(vec![])),
    );
    let ant_default_call = ant_default
        .resolve_call(ModelCallRequest::for_provider("ant-default", ""))
        .expect("ant default call");
    let ant_default_body = ant_default.build_wire_payload(&ModelRequest {
        call_spec: ant_default_call.clone(),
        messages: vec![Message::text(Role::User, "hi")],
        tools: vec![strict_tool.clone()],
    });
    assert!(ant_default_body["tools"][0].get("strict").is_none());
    let ant_err = match ant_default
        .stream_call(
            &ModelRequest {
                call_spec: ant_default_call,
                messages: vec![Message::text(Role::User, "hi")],
                tools: vec![strict_tool.clone()],
            },
            &cancel,
        )
        .await
    {
        Ok(_) => panic!("expected strict tool rejection on default Anthropic"),
        Err(err) => err,
    };
    assert!(matches!(ant_err, LlmError::InvalidRequest(_)));

    let mut ant_opt_in_req =
        ProviderEndpointRequest::new("https://api.anthropic.com", "claude-sonnet-4-5", "sk-ant");
    ant_opt_in_req.anthropic_compat.supports_strict_tools = Some(true);
    ant_opt_in_req.unsupported_option_policy = UnsupportedOptionPolicy::Strict;
    let ant_opt_in = AnthropicMessagesProvider::new(
        "ant-opt-in",
        ant_opt_in_req.resolve().expect("ant opt-in resolve"),
    );
    let ant_opt_in_call = ant_opt_in
        .resolve_call(ModelCallRequest::for_provider("ant-opt-in", ""))
        .expect("ant opt-in call");
    let ant_opt_in_body = ant_opt_in.build_wire_payload(&ModelRequest {
        call_spec: ant_opt_in_call,
        messages: vec![Message::text(Role::User, "hi")],
        tools: vec![strict_tool],
    });
    assert_eq!(ant_opt_in_body["tools"][0]["strict"], true);
}

#[test]
fn multimodal_tool_results_and_evidence_wire_encoding() {
    use hameo_llm::EvidenceRef;
    use hameo_llm::ToolResultPart;

    let ev = EvidenceRef {
        digest: "sha256:9999".to_owned(),
        locator: "/tmp/spill/call.txt".to_owned(),
        media_type: "text/plain".to_owned(),
        redacted: true,
        byte_len: Some(4096),
    };

    let call_plain = ToolCallId::new("call_plain").expect("plain");
    let call_ev = ToolCallId::new("call_ev").expect("ev");
    let call_mm = ToolCallId::new("call_mm").expect("mm");

    let messages = vec![
        Message {
            role: Role::Tool,
            parts: vec![ContentPart::tool_result_text(call_plain, "plain ok", false)],
        },
        Message {
            role: Role::Tool,
            parts: vec![ContentPart::tool_result_parts(
                call_ev,
                vec![
                    ToolResultPart::text("preview line"),
                    ToolResultPart::evidence(ev),
                ],
                false,
            )],
        },
        Message {
            role: Role::Tool,
            parts: vec![ContentPart::tool_result_parts(
                call_mm,
                vec![
                    ToolResultPart::text("capture failed"),
                    ToolResultPart::image_base64("image/png", "AQID"),
                    ToolResultPart::image_url("https://example.com/snap.png"),
                ],
                true,
            )],
        },
    ];

    // 1. OpenAI Responses emits string for non-image and input_text/input_image arrays for images.
    let resp = OpenAiResponsesProvider::new(
        "resp",
        ProviderEndpointRequest::new("https://api.openai.com/v1", "gpt-5", "sk-oai")
            .resolve()
            .expect("resolve resp"),
    );
    let resp_call = resp
        .resolve_call(ModelCallRequest::for_provider("resp", ""))
        .expect("resp call");
    let resp_body = resp.build_wire_payload(&ModelRequest {
        call_spec: resp_call,
        messages: messages.clone(),
        tools: Vec::new(),
    });
    assert_eq!(resp_body["input"][0]["output"], "plain ok");
    assert_eq!(
        resp_body["input"][1]["output"],
        "preview line\n[evidence:text/plain /tmp/spill/call.txt digest=sha256:9999 bytes=4096 redacted=true]"
    );
    assert_eq!(
        resp_body["input"][2]["output"],
        json!([
            { "type": "input_text", "text": "[tool_error]" },
            { "type": "input_text", "text": "capture failed" },
            { "type": "input_image", "image_url": "data:image/png;base64,AQID" },
            { "type": "input_image", "image_url": "https://example.com/snap.png" },
        ])
    );

    // 2. Anthropic Messages emits string for single text and text/image block arrays otherwise.
    let ant = AnthropicMessagesProvider::new(
        "ant",
        ProviderEndpointRequest::new("https://api.anthropic.com", "claude-sonnet-4-5", "sk-ant")
            .resolve()
            .expect("resolve ant"),
    );
    let ant_call = ant
        .resolve_call(ModelCallRequest::for_provider("ant", ""))
        .expect("ant call");
    let ant_body = ant.build_wire_payload(&ModelRequest {
        call_spec: ant_call,
        messages: messages.clone(),
        tools: Vec::new(),
    });
    let tool_blocks = ant_body["messages"][0]["content"]
        .as_array()
        .expect("merged tool blocks");
    assert_eq!(tool_blocks.len(), 3);
    assert_eq!(tool_blocks[0]["content"], "plain ok");
    assert_eq!(
        tool_blocks[1]["content"],
        json!([
            { "type": "text", "text": "preview line" },
            {
                "type": "text",
                "text": "[evidence:text/plain /tmp/spill/call.txt digest=sha256:9999 bytes=4096 redacted=true]"
            },
        ])
    );
    assert_eq!(tool_blocks[2]["is_error"], true);
    assert_eq!(
        tool_blocks[2]["content"],
        json!([
            { "type": "text", "text": "capture failed" },
            {
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/png",
                    "data": "AQID"
                }
            },
            {
                "type": "image",
                "source": {
                    "type": "url",
                    "url": "https://example.com/snap.png"
                }
            },
        ])
    );

    // 3. OpenAI Chat Completions preserves broad compatibility with string tool content.
    let chat = OpenAiChatCompletionsProvider::new(
        "chat",
        ProviderEndpointRequest::new("https://api.openai.com/v1", "gpt-5", "sk-oai")
            .resolve()
            .expect("resolve chat"),
    );
    let chat_call = chat
        .resolve_call(ModelCallRequest::for_provider("chat", ""))
        .expect("chat call");
    let chat_body = chat.build_wire_payload(&ModelRequest {
        call_spec: chat_call,
        messages,
        tools: Vec::new(),
    });
    assert_eq!(chat_body["messages"][0]["content"], "plain ok");
    assert_eq!(
        chat_body["messages"][1]["content"],
        "preview line\n[evidence:text/plain /tmp/spill/call.txt digest=sha256:9999 bytes=4096 redacted=true]"
    );
    assert_eq!(
        chat_body["messages"][2]["content"],
        "capture failed\n[image:image/png]\n[image_url:https://example.com/snap.png]"
    );
}

#[tokio::test]
async fn provider_preserves_retry_after_ms_from_http_response() {
    let transport = Arc::new(MockHttpTransport::with_steps(vec![
        MockStep::ImmediateWithRetryAfter {
            status: 429,
            retry_after_ms: 2_000,
            chunks: vec![Bytes::from_static(b"rate limit")],
        },
        MockStep::ImmediateWithRetryAfter {
            status: 503,
            retry_after_ms: 5_000,
            chunks: vec![Bytes::from_static(b"busy")],
        },
    ]));
    let provider =
        OpenAiResponsesProvider::with_transport("openai", endpoint_spec(5_000), transport);
    let call = provider
        .resolve_call(ModelCallRequest::for_provider("openai", ""))
        .expect("resolve call");
    let req = ModelRequest {
        call_spec: call,
        messages: vec![Message::text(Role::User, "hi")],
        tools: Vec::new(),
    };
    let cancel = CancellationToken::new();

    let err_429 = match provider.stream_call(&req, &cancel).await {
        Ok(_) => panic!("expected 429"),
        Err(err) => err,
    };
    assert!(err_429.is_retryable());
    assert_eq!(err_429.status_code(), Some(429));
    assert_eq!(err_429.retry_after_ms(), Some(2_000));

    let err_503 = match provider.stream_call(&req, &cancel).await {
        Ok(_) => panic!("expected 503"),
        Err(err) => err,
    };
    assert!(err_503.is_retryable());
    assert_eq!(err_503.status_code(), Some(503));
    assert_eq!(err_503.retry_after_ms(), Some(5_000));
}

async fn first_stream_error(provider: &dyn ModelProvider, provider_id: &str) -> LlmError {
    let cancel = CancellationToken::new();
    let call_spec = provider
        .resolve_call(ModelCallRequest::for_provider(provider_id, ""))
        .expect("resolve call");
    let req = ModelRequest {
        call_spec,
        messages: vec![Message::text(Role::User, "hi")],
        tools: Vec::new(),
    };
    match provider.stream_call(&req, &cancel).await {
        Err(err) => err,
        Ok(stream) => collect_model_stream(stream, &cancel, |_| {})
            .await
            .expect_err("stream must surface the provider error event"),
    }
}

fn sse_step(body: &'static str) -> MockStep {
    MockStep::Immediate {
        status: 200,
        chunks: vec![Bytes::from_static(body.as_bytes())],
    }
}

#[tokio::test]
async fn in_stream_provider_errors_are_retryable_only_for_transient_kinds() {
    let responses_transport = Arc::new(MockHttpTransport::with_steps(vec![
        sse_step(
            "data: {\"type\":\"response.failed\",\"response\":{\"id\":\"r1\",\"error\":{\"code\":\"context_length_exceeded\",\"message\":\"too long\"}}}\n\n",
        ),
        sse_step(
            "data: {\"type\":\"response.failed\",\"response\":{\"id\":\"r2\",\"error\":{\"code\":\"server_error\",\"message\":\"try again\"}}}\n\n",
        ),
    ]));
    let responses = OpenAiResponsesProvider::with_transport(
        "oai",
        endpoint_spec(5000),
        responses_transport.clone(),
    );
    let permanent = first_stream_error(&responses, "oai").await;
    assert!(!permanent.is_retryable(), "{permanent:?}");
    let transient = first_stream_error(&responses, "oai").await;
    assert!(transient.is_retryable(), "{transient:?}");

    let anthropic_transport = Arc::new(MockHttpTransport::with_steps(vec![
        sse_step(
            "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"prompt is too long\"}}\n\n",
        ),
        sse_step(
            "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n",
        ),
    ]));
    let anthropic = AnthropicMessagesProvider::with_transport(
        "anthropic",
        endpoint_spec(5000),
        anthropic_transport,
    );
    let permanent = first_stream_error(&anthropic, "anthropic").await;
    assert!(!permanent.is_retryable(), "{permanent:?}");
    let transient = first_stream_error(&anthropic, "anthropic").await;
    assert!(transient.is_retryable(), "{transient:?}");

    let chat_transport = Arc::new(MockHttpTransport::with_steps(vec![
        sse_step(
            "data: {\"error\":{\"type\":\"invalid_request_error\",\"code\":\"context_length_exceeded\",\"message\":\"too long\"}}\n\n",
        ),
        sse_step(
            "data: {\"error\":{\"type\":\"requests\",\"code\":\"rate_limit_exceeded\",\"message\":\"slow down\"}}\n\n",
        ),
    ]));
    let chat =
        OpenAiChatCompletionsProvider::with_transport("chat", endpoint_spec(5000), chat_transport);
    let permanent = first_stream_error(&chat, "chat").await;
    assert!(!permanent.is_retryable(), "{permanent:?}");
    let throttled = first_stream_error(&chat, "chat").await;
    assert!(
        matches!(throttled, LlmError::RateLimited { .. }),
        "{throttled:?}"
    );
}
