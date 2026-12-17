#![allow(clippy::expect_used)]

use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::fs;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::Bytes;
use hameo_context::AcceptEligibleCurator;
use hameo_context::LinearContextAssembler;
use hameo_core::ActivatedToolsProjection;
use hameo_core::AgentRuntimeBuilder;
use hameo_core::NoopTurnObserver;
use hameo_core::RuntimeConfigRequest;
use hameo_core::TOOL_SEARCH_NAME;
use hameo_core::ToolCatalog;
use hameo_core::ToolRegistrationOptions;
use hameo_core::ToolSchemaPolicy;
use hameo_core::TurnProjection;
use hameo_core::TurnRunRequest;
use hameo_core::TurnTerminal;
use hameo_eval::DeterministicReplayChecker;
use hameo_host_local::LocalEnvRequest;
use hameo_host_local::NetworkAccess;
use hameo_host_local::OsSandboxBackend;
use hameo_host_local::OsSandboxEnforcement;
use hameo_host_local::build_default_local_pipeline;
use hameo_host_local::build_local_tool_catalog;
use hameo_host_local::build_local_tool_registry;
use hameo_host_web::DnsResolver;
use hameo_host_web::NetworkMonotonicGuard;
use hameo_host_web::WebError;
use hameo_host_web::WebFetchClient;
use hameo_host_web::WebFetchConfigRequest;
use hameo_host_web::WebFetchTool;
use hameo_host_web::WebHttpResponse;
use hameo_host_web::WebHttpTransport;
use hameo_llm::JsonSchemaOutputSpec;
use hameo_llm::LlmError;
use hameo_llm::Message;
use hameo_llm::ModelCallOptions;
use hameo_llm::ModelCallRequest;
use hameo_llm::OutputFormat;
use hameo_llm::ProviderExtensions;
use hameo_llm::ReasoningConfig;
use hameo_llm::ReasoningEffort;
use hameo_llm::Role;
use hameo_llm::ToolChoice;
use hameo_llm_providers::AnthropicMessagesProvider;
use hameo_llm_providers::HttpByteStream;
use hameo_llm_providers::HttpStreamRequest;
use hameo_llm_providers::HttpStreamResponse;
use hameo_llm_providers::HttpTransport;
use hameo_llm_providers::OpenAiChatCompletionsProvider;
use hameo_llm_providers::OpenAiResponsesProvider;
use hameo_llm_providers::ProviderEndpointRequest;
use hameo_mcp::McpClient;
use hameo_mcp::McpEffectPolicy;
use hameo_mcp::McpError;
use hameo_mcp::McpServerRequest;
use hameo_mcp::McpTransport;
use hameo_mcp::mount_mcp_server_into_catalog;
use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_protocol::EffectState;
use hameo_protocol::ReconcileOutcome;
use hameo_protocol::SessionId;
use hameo_protocol::StepId;
use hameo_protocol::ToolCallId;
use hameo_protocol::TurnId;
use hameo_protocol::TurnState;
use hameo_session::SessionEventPayload;
use hameo_session::SessionStore;
use hameo_session::VisibilityScope;
use hameo_session::project_events;
use hameo_storage::JsonlSessionStore;
use hameo_storage::JsonlStoreRequest;
use hameo_tools::ApprovalDecision;
use hameo_tools::ApprovalProvider;
use hameo_tools::ApprovalRequest;
use hameo_tools::CapabilityError;
use hameo_tools::EffectClass;
use hameo_tools::EffectDeclaration;
use hameo_tools::EffectLedgerProjection;
use hameo_tools::PipelineDisposition;
use hameo_tools::SandboxMode;
use hameo_tools::ToolCallContext;
use hameo_tools::ToolError;
use hameo_tools::ToolExecutionOutput;
use hameo_tools::ToolExecutionRequest;
use hameo_tools::ToolHandler;
use hameo_tools::ToolPipeline;
use hameo_tools::ToolRegistry;
use hameo_tools::ToolResultPart;
use hameo_tools::ToolSpec;
use hameo_tools::sha256_digest;
use hameo_verify::StructuredOutputVerifier;
use hameo_verify::VerificationGate;
use url::Url;

struct TempDirGuard(PathBuf);
impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", SessionId::generate()));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &PathBuf {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

enum ScriptedHttpBody {
    Chunks(Vec<Bytes>),
    Status { status: u16, chunks: Vec<Bytes> },
    HangForever,
}

struct ScriptedHttpTransport {
    responses: Mutex<VecDeque<ScriptedHttpBody>>,
    recorded_bodies: Mutex<Vec<serde_json::Value>>,
    recorded_headers: Mutex<Vec<Vec<(String, String)>>>,
}

impl ScriptedHttpTransport {
    fn new(responses: Vec<ScriptedHttpBody>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            recorded_bodies: Mutex::new(Vec::new()),
            recorded_headers: Mutex::new(Vec::new()),
        }
    }

    fn bodies(&self) -> Vec<serde_json::Value> {
        self.recorded_bodies.lock().expect("bodies lock").clone()
    }

    fn headers(&self) -> Vec<Vec<(String, String)>> {
        self.recorded_headers.lock().expect("headers lock").clone()
    }
}

struct ImmediateBytes {
    chunks: VecDeque<Bytes>,
}

impl HttpByteStream for ImmediateBytes {
    fn next_bytes(&mut self) -> BoxFuture<'_, Option<Result<Bytes, LlmError>>> {
        Box::pin(std::future::ready(self.chunks.pop_front().map(Ok)))
    }
}

struct HangingBytes;
impl HttpByteStream for HangingBytes {
    fn next_bytes(&mut self) -> BoxFuture<'_, Option<Result<Bytes, LlmError>>> {
        Box::pin(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            None
        })
    }
}

impl HttpTransport for ScriptedHttpTransport {
    fn post_stream<'a>(
        &'a self,
        req: HttpStreamRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<HttpStreamResponse, LlmError>> {
        self.recorded_headers
            .lock()
            .expect("headers lock")
            .push(req.headers);
        self.recorded_bodies
            .lock()
            .expect("recorded lock")
            .push(req.body);
        let body = self
            .responses
            .lock()
            .expect("responses lock")
            .pop_front()
            .expect("scripted HTTP response");
        let (status, stream): (u16, Box<dyn HttpByteStream>) = match body {
            ScriptedHttpBody::Chunks(chunks) => (
                200,
                Box::new(ImmediateBytes {
                    chunks: chunks.into(),
                }),
            ),
            ScriptedHttpBody::Status { status, chunks } => (
                status,
                Box::new(ImmediateBytes {
                    chunks: chunks.into(),
                }),
            ),
            ScriptedHttpBody::HangForever => (200, Box::new(HangingBytes)),
        };
        Box::pin(std::future::ready(Ok(HttpStreamResponse::new(
            status, stream,
        ))))
    }
}

fn open_jsonl_store(dir: &std::path::Path) -> JsonlSessionStore {
    let cfg = JsonlStoreRequest {
        root_dir: dir.to_path_buf(),
        repair_truncated_tail: Some(true),
    }
    .resolve()
    .expect("resolve jsonl config");
    JsonlSessionStore::new(cfg).expect("open jsonl store")
}

struct AllowAllApprover;
impl ApprovalProvider for AllowAllApprover {
    fn request_approval<'a>(
        &'a self,
        _req: &'a ApprovalRequest,
    ) -> BoxFuture<'a, Result<ApprovalDecision, CapabilityError>> {
        Box::pin(std::future::ready(Ok(ApprovalDecision::AllowOnce)))
    }
}

#[tokio::test]
async fn full_stack_real_provider_and_local_tools_modify_workspace_and_replay_cleanly() {
    let ws = TempDirGuard::new("hameo-e2e-ws");
    let store_dir = TempDirGuard::new("hameo-e2e-store");
    fs::write(ws.path().join("notes.txt"), "hello world\n").expect("seed notes.txt");

    // Step 1: OpenAI Chat streams reasoning_content + asks to list_dir & read_file
    let sse_step_1 = concat!(
        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"Inspecting workspace first.\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"list_dir\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_2\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"notes.txt\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let sse_step_2 = concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_3\",\"type\":\"function\",\"function\":{\"name\":\"edit_file\",\"arguments\":\"{\\\"path\\\":\\\"notes.txt\\\",\\\"old_string\\\":\\\"world\\\",\\\"new_string\\\":\\\"hameo\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_4\",\"type\":\"function\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"sub/report.txt\\\",\\\"content\\\":\\\"status=ok\\\\n\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":2,\"id\":\"call_5\",\"type\":\"function\",\"function\":{\"name\":\"search_files\",\"arguments\":\"{\\\"query\\\":\\\"hameo\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":3,\"id\":\"call_6\",\"type\":\"function\",\"function\":{\"name\":\"run_command\",\"arguments\":\"{\\\"program\\\":\\\"cat\\\",\\\"args\\\":[\\\"sub/report.txt\\\"]}\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let sse_step_3 = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"Workspace updated cleanly.\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );

    let transport = Arc::new(ScriptedHttpTransport::new(vec![
        ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_step_1.as_bytes())]),
        ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_step_2.as_bytes())]),
        ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_step_3.as_bytes())]),
    ]));

    let endpoint =
        ProviderEndpointRequest::new("https://api.example.com/v1", "gpt-test", "sk-secret")
            .resolve()
            .expect("endpoint");
    let provider = Arc::new(OpenAiChatCompletionsProvider::with_transport(
        "openai-chat",
        endpoint,
        transport.clone(),
    ));

    let env_spec = LocalEnvRequest::for_workspace(ws.path())
        .resolve()
        .expect("resolve local env");
    let tools = build_local_tool_registry(&env_spec).expect("build tools");
    let expected_tool_count = tools.specs().len();
    assert_eq!(expected_tool_count, 9);
    let pipeline = build_default_local_pipeline(&env_spec, Some(Arc::new(AllowAllApprover)));
    let store = Arc::new(open_jsonl_store(store_dir.path()));
    let session_id = SessionId::generate();
    store
        .create_session(&session_id)
        .await
        .expect("create session");

    let cfg = RuntimeConfigRequest::default().resolve().expect("config");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider)
        .with_tools(tools)
        .with_tool_pipeline(pipeline)
        .build();

    let res = runtime
        .run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "inspect and update workspace"),
                model_call: ModelCallRequest::for_provider("openai-chat", ""),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        )
        .await
        .expect("run full stack turn");

    assert_eq!(res.final_state, TurnState::VerifiedComplete);
    assert_eq!(res.steps_executed, 3);
    assert_eq!(
        fs::read_to_string(ws.path().join("notes.txt")).expect("read edited file"),
        "hello hameo\n"
    );
    assert_eq!(
        fs::read_to_string(ws.path().join("sub/report.txt")).expect("read written file"),
        "status=ok\n"
    );

    // Reload from JSONL store and verify deterministic replay & projections.
    let reloaded = open_jsonl_store(store_dir.path());
    let events = reloaded.read_all(&session_id).await.expect("read events");
    let replay = DeterministicReplayChecker
        .verify_requests(&events, &LinearContextAssembler, &AcceptEligibleCurator)
        .expect("replay check");
    assert!(
        replay.is_clean(),
        "discrepancies: {:?}",
        replay.discrepancies
    );

    let effects = project_events(
        &events,
        EffectLedgerProjection::for_turn(res.turn_id.clone()),
    )
    .expect("project effects");
    assert_eq!(effects.len(), 6);
    assert!(effects.iter().all(|e| e.state() == EffectState::Succeeded));

    // Verify tool schemas, reasoning_content history round-trip, and tool results were serialized.
    let wire_reqs = transport.bodies();
    assert_eq!(wire_reqs.len(), 3);
    assert_eq!(
        wire_reqs[0]["tools"].as_array().map(Vec::len),
        Some(expected_tool_count)
    );
    assert_eq!(
        wire_reqs[1]["messages"][1]["reasoning_content"],
        "Inspecting workspace first."
    );
    assert_eq!(
        wire_reqs[1]["messages"][1]["tool_calls"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );
}

#[tokio::test]
async fn read_only_sandbox_secret_redaction_and_real_timeout_reconcile_work_across_providers() {
    let ws = TempDirGuard::new("hameo-e2e-sec");
    let store_dir = TempDirGuard::new("hameo-e2e-sec-store");
    let secret = "sk-do-not-leak-9999";
    fs::write(ws.path().join("leak.txt"), format!("API_KEY={secret}\n")).expect("seed secret");

    // Sub-test 1: ReadOnly sandbox blocks write_file even when AllowAllApprover approves;
    // read_file output has configured secret redacted before reaching JSONL / next model call.
    {
        let sse_1 = concat!(
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc_w\",\"type\":\"function_call\",\"call_id\":\"call_ro_w\",\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"hacked.txt\\\",\\\"content\\\":\\\"x\\\"}\"}}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc_r\",\"type\":\"function_call\",\"call_id\":\"call_ro_r\",\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"leak.txt\\\"}\"}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\n",
        );
        let sse_2 = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ReadOnly enforced.\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":20,\"output_tokens\":4}}}\n\n",
        );

        let transport = Arc::new(ScriptedHttpTransport::new(vec![
            ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_1.as_bytes())]),
            ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_2.as_bytes())]),
        ]));
        let endpoint =
            ProviderEndpointRequest::new("https://api.example.com/v1", "gpt-5", "sk-auth")
                .resolve()
                .expect("endpoint");
        let provider = Arc::new(OpenAiResponsesProvider::with_transport(
            "openai-responses",
            endpoint,
            transport.clone(),
        ));

        let mut env_req = LocalEnvRequest::for_workspace(ws.path());
        env_req.sandbox_mode = SandboxMode::ReadOnly;
        env_req.redacted_secrets = vec![secret.to_owned()];
        let env_spec = env_req.resolve().expect("resolve local env");

        let tools = build_local_tool_registry(&env_spec).expect("tools");
        let pipeline = build_default_local_pipeline(&env_spec, Some(Arc::new(AllowAllApprover)));
        let store = Arc::new(open_jsonl_store(store_dir.path()));
        let session_id = SessionId::generate();
        store.create_session(&session_id).await.expect("create");

        let cfg = RuntimeConfigRequest::default().resolve().expect("cfg");
        let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider)
            .with_tools(tools)
            .with_tool_pipeline(pipeline)
            .build();

        let res = runtime
            .run_turn(
                TurnRunRequest {
                    session_id: session_id.clone(),
                    turn_id: None,
                    user_message: Message::text(Role::User, "try write and read"),
                    model_call: ModelCallRequest::for_provider("openai-responses", ""),
                },
                &CancellationToken::new(),
                &NoopTurnObserver,
            )
            .await
            .expect("run");

        assert_eq!(res.final_state, TurnState::VerifiedComplete);
        assert!(!ws.path().join("hacked.txt").exists());
        let events = store.read_all(&session_id).await.expect("read");
        let jsonl_raw = serde_json::to_string(&events).expect("serialize");
        assert!(!jsonl_raw.contains(secret));
        assert!(jsonl_raw.contains("[REDACTED]"));
        let req2 = &transport.bodies()[1];
        assert!(!req2.to_string().contains(secret));
    }

    // Sub-test 2: Anthropic provider triggers real `sleep 5` with timeout_ms=80 -> UnknownOutcome
    // -> AwaitingReconcile -> manual resolution -> resume -> VerifiedComplete.
    {
        let sse_1 = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_sleep\",\"name\":\"run_command\",\"input\":{}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"program\\\":\\\"sleep\\\",\\\"args\\\":[\\\"5\\\"],\\\"timeout_ms\\\":80}\"}}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":9}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let sse_2 = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":22,\"output_tokens\":0}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Recovered after reconcile.\"}}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":6}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );

        let transport = Arc::new(ScriptedHttpTransport::new(vec![
            ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_1.as_bytes())]),
            ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_2.as_bytes())]),
        ]));
        let endpoint =
            ProviderEndpointRequest::new("https://api.example.com/v1", "claude-test", "sk-ant")
                .resolve()
                .expect("endpoint");
        let provider = Arc::new(AnthropicMessagesProvider::with_transport(
            "anthropic",
            endpoint,
            transport,
        ));

        let env_spec = LocalEnvRequest::for_workspace(ws.path())
            .resolve()
            .expect("resolve env");
        let tools = build_local_tool_registry(&env_spec).expect("tools");
        let pipeline = build_default_local_pipeline(&env_spec, Some(Arc::new(AllowAllApprover)));
        let store = Arc::new(open_jsonl_store(store_dir.path()));
        let session_id = SessionId::generate();
        store.create_session(&session_id).await.expect("create");

        let cfg = RuntimeConfigRequest::default().resolve().expect("cfg");
        let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider)
            .with_tools(tools)
            .with_tool_pipeline(pipeline)
            .build();

        let call_req = ModelCallRequest::for_provider("anthropic", "");
        let paused = runtime
            .run_turn(
                TurnRunRequest {
                    session_id: session_id.clone(),
                    turn_id: None,
                    user_message: Message::text(Role::User, "run slow command"),
                    model_call: call_req.clone(),
                },
                &CancellationToken::new(),
                &NoopTurnObserver,
            )
            .await
            .expect("run paused turn");

        assert_eq!(paused.final_state, TurnState::AwaitingReconcile);
        let TurnTerminal::AwaitingReconcile {
            unsettled_effect_ids,
        } = &paused.terminal
        else {
            panic!("expected AwaitingReconcile terminal");
        };
        assert_eq!(unsettled_effect_ids.len(), 1);

        runtime
            .resolve_effect_manually(
                &session_id,
                &paused.turn_id,
                &unsettled_effect_ids[0],
                ReconcileOutcome::ConfirmedNotApplied {
                    reason: "operator verified sleep killed on timeout".to_owned(),
                },
            )
            .await
            .expect("manual resolve");

        let resumed = runtime
            .resume_turn(
                &session_id,
                &paused.turn_id,
                call_req,
                &CancellationToken::new(),
                &NoopTurnObserver,
            )
            .await
            .expect("resume turn");
        assert_eq!(resumed.final_state, TurnState::VerifiedComplete);

        let events = store.read_all(&session_id).await.expect("read");
        let projected = project_events(&events, TurnProjection::for_turn(paused.turn_id))
            .expect("proj")
            .expect("present");
        assert_eq!(projected.state, TurnState::VerifiedComplete);
        assert!(
            DeterministicReplayChecker
                .verify_requests(&events, &LinearContextAssembler, &AcceptEligibleCurator)
                .expect("replay")
                .is_clean()
        );
    }
}

#[tokio::test]
async fn real_in_flight_cancel_preempts_hanging_sse_stream_promptly() {
    let ws = TempDirGuard::new("hameo-e2e-cancel-ws");
    let store_dir = TempDirGuard::new("hameo-e2e-cancel-store");

    let transport = Arc::new(ScriptedHttpTransport::new(vec![
        ScriptedHttpBody::HangForever,
    ]));
    let endpoint =
        ProviderEndpointRequest::new("https://api.example.com/v1", "gpt-test", "sk-secret")
            .resolve()
            .expect("endpoint");
    let provider = Arc::new(OpenAiChatCompletionsProvider::with_transport(
        "openai-chat",
        endpoint,
        transport,
    ));

    let env_spec = LocalEnvRequest::for_workspace(ws.path())
        .resolve()
        .expect("env");
    let store = Arc::new(open_jsonl_store(store_dir.path()));
    let session_id = SessionId::generate();
    store.create_session(&session_id).await.expect("create");

    let cfg = RuntimeConfigRequest::default().resolve().expect("cfg");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider)
        .with_tools(build_local_tool_registry(&env_spec).expect("tools"))
        .build();

    let token = CancellationToken::new();
    let trigger = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        trigger.cancel();
    });

    let res = runtime
        .run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "hang then cancel"),
                model_call: ModelCallRequest::for_provider("openai-chat", ""),
            },
            &token,
            &NoopTurnObserver,
        )
        .await
        .expect("run cancel turn");

    assert_eq!(res.final_state, TurnState::Interrupted);
    let events = store.read_all(&session_id).await.expect("read");
    let projected = project_events(&events, TurnProjection::for_turn(res.turn_id))
        .expect("proj")
        .expect("present");
    assert_eq!(projected.state, TurnState::Interrupted);
}

#[tokio::test]
async fn deepseek_profile_injects_empty_reasoning_content_on_reasoningless_assistant_steps() {
    let ws = TempDirGuard::new("hameo-e2e-ds-ws");
    let store_dir = TempDirGuard::new("hameo-e2e-ds-store");
    fs::write(ws.path().join("seed.txt"), "hello\n").expect("seed file");

    let sse_step_1 = concat!(
        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"Step 1 reasoning.\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_ds_1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"seed.txt\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    // Step 2 omits reasoning_content completely while issuing another tool call.
    let sse_step_2 = concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_ds_2\",\"type\":\"function\",\"function\":{\"name\":\"list_dir\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let sse_step_3 = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"Completed.\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );

    let transport = Arc::new(ScriptedHttpTransport::new(vec![
        ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_step_1.as_bytes())]),
        ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_step_2.as_bytes())]),
        ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_step_3.as_bytes())]),
    ]));

    let endpoint =
        ProviderEndpointRequest::new("https://api.deepseek.com", "deepseek-flash", "sk-ds")
            .resolve()
            .expect("endpoint");
    let provider = Arc::new(OpenAiChatCompletionsProvider::with_transport(
        "deepseek",
        endpoint,
        transport.clone(),
    ));

    let env_spec = LocalEnvRequest::for_workspace(ws.path())
        .resolve()
        .expect("env");
    let store = Arc::new(open_jsonl_store(store_dir.path()));
    let session_id = SessionId::generate();
    store.create_session(&session_id).await.expect("create");

    let cfg = RuntimeConfigRequest::default().resolve().expect("cfg");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider)
        .with_tools(build_local_tool_registry(&env_spec).expect("tools"))
        .with_tool_pipeline(build_default_local_pipeline(
            &env_spec,
            Some(Arc::new(AllowAllApprover)),
        ))
        .build();

    let res = runtime
        .run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "read and list"),
                model_call: ModelCallRequest::for_provider("deepseek", ""),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        )
        .await
        .expect("run deepseek turn");

    assert_eq!(res.final_state, TurnState::VerifiedComplete);
    assert_eq!(res.steps_executed, 3);

    let wire_reqs = transport.bodies();
    assert_eq!(wire_reqs.len(), 3);
    assert_eq!(
        wire_reqs[1]["messages"][1]["reasoning_content"],
        "Step 1 reasoning."
    );
    assert_eq!(
        wire_reqs[2]["messages"][1]["reasoning_content"],
        "Step 1 reasoning."
    );
    // Step 2 had no reasoning, so Step 3's wire payload must inject `""`.
    assert_eq!(wire_reqs[2]["messages"][3]["reasoning_content"], "");

    let reloaded = open_jsonl_store(store_dir.path());
    let events = reloaded.read_all(&session_id).await.expect("read events");
    let replay = DeterministicReplayChecker
        .verify_requests(&events, &LinearContextAssembler, &AcceptEligibleCurator)
        .expect("replay");
    assert!(replay.is_clean(), "{:?}", replay.discrepancies);
}

#[tokio::test]
async fn cross_model_switch_isolates_reasoning_and_replays_cleanly() {
    let ws = TempDirGuard::new("hameo-e2e-xmodel-ws");
    let store_dir = TempDirGuard::new("hameo-e2e-xmodel-store");
    let store = Arc::new(open_jsonl_store(store_dir.path()));
    let session_id = SessionId::generate();
    store.create_session(&session_id).await.expect("create");

    let env_spec = LocalEnvRequest::for_workspace(ws.path())
        .resolve()
        .expect("env");
    let cfg = RuntimeConfigRequest::default().resolve().expect("cfg");

    // Turn 1: DeepSeek produces reasoning_content and final answer.
    let ds_turn1_sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"DeepSeek private thought.\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"DeepSeek answer.\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let ds_turn1_transport = Arc::new(ScriptedHttpTransport::new(vec![ScriptedHttpBody::Chunks(
        vec![Bytes::from_static(ds_turn1_sse.as_bytes())],
    )]));
    let ds_ep = ProviderEndpointRequest::new("https://api.deepseek.com", "deepseek-flash", "sk-ds")
        .resolve()
        .expect("ds ep");
    let ds_provider_1 = Arc::new(OpenAiChatCompletionsProvider::with_transport(
        "deepseek",
        ds_ep.clone(),
        ds_turn1_transport,
    ));
    let rt1 = AgentRuntimeBuilder::new(cfg.clone(), store.clone(), ds_provider_1)
        .with_tools(build_local_tool_registry(&env_spec).expect("tools"))
        .build();
    let r1 = rt1
        .run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "turn 1"),
                model_call: ModelCallRequest::for_provider("deepseek", ""),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        )
        .await
        .expect("turn 1");
    assert_eq!(r1.final_state, TurnState::VerifiedComplete);
    drop(rt1);
    drop(store);

    // Turn 2: Switch to Anthropic; DeepSeek's reasoning must be dropped and Claude emits signed thinking.
    let ant_sse = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Claude private thought.\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_claude\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Claude answer.\"}}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    let ant_transport = Arc::new(ScriptedHttpTransport::new(vec![ScriptedHttpBody::Chunks(
        vec![Bytes::from_static(ant_sse.as_bytes())],
    )]));
    let ant_ep =
        ProviderEndpointRequest::new("https://api.anthropic.com/v1", "claude-test", "sk-ant")
            .resolve()
            .expect("ant ep");
    let ant_provider = Arc::new(AnthropicMessagesProvider::with_transport(
        "anthropic",
        ant_ep,
        ant_transport.clone(),
    ));
    let rt2 = AgentRuntimeBuilder::new(
        cfg.clone(),
        Arc::new(open_jsonl_store(store_dir.path())),
        ant_provider,
    )
    .with_tools(build_local_tool_registry(&env_spec).expect("tools"))
    .build();
    let r2 = rt2
        .run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "turn 2"),
                model_call: ModelCallRequest::for_provider("anthropic", ""),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        )
        .await
        .expect("turn 2");
    assert_eq!(r2.final_state, TurnState::VerifiedComplete);

    let ant_req = &ant_transport.bodies()[0];
    assert!(
        !ant_req.to_string().contains("DeepSeek private thought."),
        "foreign reasoning leaked to Anthropic: {ant_req}"
    );
    drop(rt2);

    // Turn 3: Switch back to DeepSeek; Turn 1 own reasoning stays, Turn 2 foreign reasoning is
    // dropped while DeepSeek still receives `reasoning_content: ""` for Turn 2's assistant message.
    let ds_turn3_sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"Back on DeepSeek.\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let ds_turn3_transport = Arc::new(ScriptedHttpTransport::new(vec![ScriptedHttpBody::Chunks(
        vec![Bytes::from_static(ds_turn3_sse.as_bytes())],
    )]));
    let ds_provider_3 = Arc::new(OpenAiChatCompletionsProvider::with_transport(
        "deepseek",
        ds_ep,
        ds_turn3_transport.clone(),
    ));
    let rt3 = AgentRuntimeBuilder::new(
        cfg,
        Arc::new(open_jsonl_store(store_dir.path())),
        ds_provider_3,
    )
    .with_tools(build_local_tool_registry(&env_spec).expect("tools"))
    .build();
    let r3 = rt3
        .run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "turn 3"),
                model_call: ModelCallRequest::for_provider("deepseek", ""),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        )
        .await
        .expect("turn 3");
    assert_eq!(r3.final_state, TurnState::VerifiedComplete);
    drop(rt3);

    let ds3_req = &ds_turn3_transport.bodies()[0];
    assert_eq!(
        ds3_req["messages"][1]["reasoning_content"],
        "DeepSeek private thought."
    );
    assert_eq!(ds3_req["messages"][3]["reasoning_content"], "");
    assert!(
        !ds3_req.to_string().contains("Claude private thought."),
        "foreign reasoning leaked back to DeepSeek: {ds3_req}"
    );

    let events = open_jsonl_store(store_dir.path())
        .read_all(&session_id)
        .await
        .expect("read all events");
    let replay = DeterministicReplayChecker
        .verify_requests(&events, &LinearContextAssembler, &AcceptEligibleCurator)
        .expect("replay across model switches");
    assert!(replay.is_clean(), "{:?}", replay.discrepancies);
    assert_eq!(replay.steps_checked, 3);
}

#[tokio::test]
async fn request_options_reasoning_tool_choice_and_extensions_audit_and_replay_cleanly() {
    use std::collections::BTreeMap;

    let ws = TempDirGuard::new("hameo-e2e-opts-ws");
    let store_dir = TempDirGuard::new("hameo-e2e-opts-store");
    fs::write(ws.path().join("hello.txt"), "hello-options\n").expect("seed file");

    let sse_step_1 = concat!(
        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"Checking hello.txt first.\",\"tool_calls\":[{\"index\":0,\"id\":\"call_opt_1\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"hello.txt\\\"}\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let sse_step_2 = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"Read complete.\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );

    let transport = Arc::new(ScriptedHttpTransport::new(vec![
        ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_step_1.as_bytes())]),
        ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_step_2.as_bytes())]),
    ]));

    let secret_gateway_token = "super-secret-endpoint-token";
    let secret_api_key = "sk-ds-secret-options-test";
    let mut ep_req =
        ProviderEndpointRequest::new("https://api.deepseek.com", "deepseek-flash", secret_api_key);
    ep_req.default_headers = BTreeMap::from([
        (
            "X-Gateway-Secret".to_owned(),
            secret_gateway_token.to_owned(),
        ),
        ("X-Trace".to_owned(), "base".to_owned()),
    ]);
    ep_req.default_options = ModelCallOptions {
        reasoning: Some(ReasoningConfig {
            enabled: Some(true),
            effort: Some(ReasoningEffort::High),
            ..Default::default()
        }),
        extensions: ProviderExtensions {
            extra_body: BTreeMap::from([(
                "custom_nested".to_owned(),
                serde_json::json!({ "a": 1, "keep": true }),
            )]),
            extra_headers: BTreeMap::new(),
        },
        ..Default::default()
    };
    let ep_spec = ep_req.resolve().expect("resolve endpoint");
    let provider = Arc::new(OpenAiChatCompletionsProvider::with_transport(
        "deepseek",
        ep_spec,
        transport.clone(),
    ));

    let env_spec = LocalEnvRequest::for_workspace(ws.path())
        .resolve()
        .expect("resolve env");
    let store = Arc::new(open_jsonl_store(store_dir.path()));
    let session_id = SessionId::generate();
    store.create_session(&session_id).await.expect("create");

    let cfg = RuntimeConfigRequest::default().resolve().expect("cfg");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider)
        .with_tools(build_local_tool_registry(&env_spec).expect("tools"))
        .with_tool_pipeline(build_default_local_pipeline(
            &env_spec,
            Some(Arc::new(AllowAllApprover)),
        ))
        .build();

    let call_req = ModelCallRequest::for_provider("deepseek", "")
        .with_tool_choice(ToolChoice::Required)
        .with_parallel_tool_calls(false)
        .with_extra_body("custom_nested", serde_json::json!({ "b": 2 }))
        .with_extra_header("x-trace", "override");

    let res = runtime
        .run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "read hello.txt"),
                model_call: call_req,
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        )
        .await
        .expect("run options turn");

    assert_eq!(res.final_state, TurnState::VerifiedComplete);
    assert_eq!(res.steps_executed, 2);

    let bodies = transport.bodies();
    assert_eq!(bodies.len(), 2);
    assert_eq!(
        bodies[0]["thinking"],
        serde_json::json!({ "type": "enabled" })
    );
    assert_eq!(bodies[0]["tool_choice"], "required");
    assert_eq!(bodies[0]["parallel_tool_calls"], false);
    assert_eq!(
        bodies[0]["custom_nested"],
        serde_json::json!({ "a": 1, "keep": true, "b": 2 })
    );
    assert_eq!(
        bodies[1]["custom_nested"],
        serde_json::json!({ "a": 1, "keep": true, "b": 2 })
    );

    let headers = transport.headers();
    assert_eq!(headers.len(), 2);
    assert!(
        headers[0]
            .iter()
            .any(|(k, v)| k == "X-Gateway-Secret" && v == secret_gateway_token)
    );
    assert!(
        headers[0]
            .iter()
            .any(|(k, v)| k == "x-trace" && v == "override")
    );
    assert!(!headers[0].iter().any(|(_, v)| v == "base"));
    assert!(
        headers[0]
            .iter()
            .any(|(k, v)| k == "Authorization" && *v == format!("Bearer {secret_api_key}"))
    );

    // Inspect raw JSONL files on disk: call options are audited while endpoint secrets never appear.
    let mut jsonl_files = Vec::new();
    collect_jsonl_files(store_dir.path(), &mut jsonl_files);
    assert!(
        !jsonl_files.is_empty(),
        "expected persisted session JSONL file(s)"
    );
    let mut raw_jsonl = String::new();
    for path in jsonl_files {
        raw_jsonl.push_str(&fs::read_to_string(&path).expect("read jsonl file"));
    }
    assert!(!raw_jsonl.contains(secret_gateway_token));
    assert!(!raw_jsonl.contains(secret_api_key));
    assert!(raw_jsonl.contains("custom_nested"));

    let events = store.read_all(&session_id).await.expect("read events");
    let dispatched: Vec<_> = events
        .iter()
        .filter_map(|ev| match &ev.payload {
            SessionEventPayload::ModelRequestDispatched { call_spec, .. } => Some(call_spec),
            _ => None,
        })
        .collect();
    assert_eq!(dispatched.len(), 2);
    for spec in dispatched {
        assert_eq!(
            spec.options.reasoning.as_ref().and_then(|r| r.enabled),
            Some(true)
        );
        assert_eq!(spec.options.tools.choice, Some(ToolChoice::Required));
        assert_eq!(spec.options.tools.parallel_tool_calls, Some(false));
        assert_eq!(
            spec.options.extensions.extra_body.get("custom_nested"),
            Some(&serde_json::json!({ "a": 1, "keep": true, "b": 2 }))
        );
    }

    let replay = DeterministicReplayChecker
        .verify_requests(&events, &LinearContextAssembler, &AcceptEligibleCurator)
        .expect("replay check");
    assert!(replay.is_clean(), "{:?}", replay.discrepancies);
}

fn collect_jsonl_files(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_jsonl_files(&path, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("jsonl") {
            out.push(path);
        }
    }
}

#[tokio::test]
async fn structured_output_verifier_and_refusal_self_repair_replay_cleanly() {
    let store_dir = TempDirGuard::new("hameo-structured-e2e");
    let transport = Arc::new(ScriptedHttpTransport::new(vec![
        // Step 1 returns a safety/schema refusal delta, triggering StructuredOutputVerifier repair.
        ScriptedHttpBody::Chunks(vec![Bytes::from_static(
            concat!(
                "data: {\"id\":\"chatcmpl-refuse-1\",\"choices\":[{\"delta\":{\"refusal\":\"Unable to populate field.\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes(),
        )]),
        // Step 2 returns a valid JSON payload matching the normalized strict schema.
        ScriptedHttpBody::Chunks(vec![Bytes::from_static(
            concat!(
                "data: {\"id\":\"chatcmpl-ok-2\",\"choices\":[{\"delta\":{\"content\":\"{\\\"answer\\\":\\\"ready\\\",\\\"opt\\\":null}\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            )
            .as_bytes(),
        )]),
    ]));

    let spec = ProviderEndpointRequest::new("https://api.openai.com/v1", "gpt-5", "sk-test")
        .resolve()
        .expect("resolve");
    let provider: Arc<dyn hameo_llm::ModelProvider> = Arc::new(
        OpenAiChatCompletionsProvider::with_transport("openai", spec, transport.clone()),
    );

    let store = Arc::new(open_jsonl_store(store_dir.path()));
    let session_id = SessionId::generate();
    store.create_session(&session_id).await.expect("create");

    let mut gate = VerificationGate::with_default_invariants();
    gate.register(Box::new(StructuredOutputVerifier));
    let cfg = RuntimeConfigRequest::default().resolve().expect("cfg");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider)
        .with_verification_gate(gate)
        .build();

    let call_req = ModelCallRequest::for_provider("openai", "").with_output_format(
        OutputFormat::JsonSchema(JsonSchemaOutputSpec {
            name: "status_reply".to_owned(),
            description: None,
            schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "answer": { "type": "string" },
                    "opt": { "type": "string" }
                },
                "required": ["answer"]
            }),
            strict: Some(true),
            normalize_for_strict: true,
        }),
    );

    let res = runtime
        .run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "give structured status"),
                model_call: call_req,
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        )
        .await
        .expect("run turn");

    assert_eq!(res.final_state, TurnState::VerifiedComplete);
    assert_eq!(res.steps_executed, 2);

    let bodies = transport.bodies();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0]["response_format"]["type"], "json_schema");
    assert_eq!(
        bodies[0]["response_format"]["json_schema"]["schema"]["additionalProperties"],
        false
    );

    let events = store.read_all(&session_id).await.expect("read events");
    let outputs: Vec<_> = events
        .iter()
        .filter_map(|ev| match &ev.payload {
            SessionEventPayload::AssistantOutput {
                refusal,
                provider_response_id,
                ..
            } => Some((refusal.clone(), provider_response_id.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        outputs,
        vec![
            (
                Some("Unable to populate field.".to_owned()),
                Some("chatcmpl-refuse-1".to_owned()),
            ),
            (None, Some("chatcmpl-ok-2".to_owned())),
        ]
    );

    let replay = DeterministicReplayChecker
        .verify_requests(&events, &LinearContextAssembler, &AcceptEligibleCurator)
        .expect("replay check");
    assert!(replay.is_clean(), "{:?}", replay.discrepancies);
}

#[tokio::test]
async fn mid_session_dynamic_effort_and_responses_auto_chain_fallback_replay_cleanly() {
    let store_dir = TempDirGuard::new("hameo-responses-chain-e2e");
    let sse_resp = |id: &str, text: &str| -> Bytes {
        Bytes::from(format!(
            "data: {{\"type\":\"response.created\",\"response\":{{\"id\":\"{id}\"}}}}\n\n\
             data: {{\"type\":\"response.output_text.delta\",\"delta\":\"{text}\"}}\n\n\
             data: {{\"type\":\"response.completed\",\"response\":{{\"id\":\"{id}\",\"output\":[{{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{{\"type\":\"output_text\",\"text\":\"{text}\"}}]}}]}}}}\n\n"
        ))
    };

    let transport = Arc::new(ScriptedHttpTransport::new(vec![
        // Turn 1: full -> resp_1
        ScriptedHttpBody::Chunks(vec![sse_resp("resp_1", "ok 1")]),
        // Turn 2 incremental attempt with previous_response_id = resp_1 -> 404 stale
        ScriptedHttpBody::Status {
            status: 404,
            chunks: vec![Bytes::from_static(
                br#"{"error":{"code":"previous_response_not_found","message":"Previous response resp_1 not found"}}"#,
            )],
        },
        // Turn 2 transparent full retry -> resp_2
        ScriptedHttpBody::Chunks(vec![sse_resp("resp_2", "ok 2")]),
        // Turn 3 incremental attempt chaining off resp_2 -> resp_3
        ScriptedHttpBody::Chunks(vec![sse_resp("resp_3", "ok 3")]),
    ]));

    let mut cfg = ProviderEndpointRequest::new("https://api.openai.com/v1", "gpt-5", "sk-test");
    cfg.responses_compat.supports_mid_conversation_effort = Some(true);
    let provider: Arc<dyn hameo_llm::ModelProvider> =
        Arc::new(OpenAiResponsesProvider::with_transport(
            "responses",
            cfg.resolve().expect("resolve"),
            transport.clone(),
        ));

    let store = Arc::new(open_jsonl_store(store_dir.path()));
    let session_id = SessionId::generate();
    store.create_session(&session_id).await.expect("create");

    let runtime = AgentRuntimeBuilder::new(
        RuntimeConfigRequest::default().resolve().expect("cfg"),
        store.clone(),
        provider,
    )
    .build();

    // Turn 1: Medium effort + AutoChain
    let r1 = runtime
        .run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "turn 1"),
                model_call: ModelCallRequest::for_provider("responses", "")
                    .with_reasoning(ReasoningConfig {
                        enabled: Some(true),
                        effort: Some(ReasoningEffort::Medium),
                        ..Default::default()
                    })
                    .with_auto_chain(None),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        )
        .await
        .expect("turn 1");
    assert_eq!(r1.final_state, TurnState::VerifiedComplete);

    // Turn 2: High effort (automatically inserts ReasoningEffortChanged) + 404 fallback
    let r2 = runtime
        .run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "turn 2"),
                model_call: ModelCallRequest::for_provider("responses", "")
                    .with_reasoning(ReasoningConfig {
                        enabled: Some(true),
                        effort: Some(ReasoningEffort::High),
                        ..Default::default()
                    })
                    .with_auto_chain(None),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        )
        .await
        .expect("turn 2");
    assert_eq!(r2.final_state, TurnState::VerifiedComplete);

    // Turn 3: keeps High effort, chains cleanly off resp_2
    let r3 = runtime
        .run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "turn 3"),
                model_call: ModelCallRequest::for_provider("responses", "")
                    .with_reasoning(ReasoningConfig {
                        enabled: Some(true),
                        effort: Some(ReasoningEffort::High),
                        ..Default::default()
                    })
                    .with_auto_chain(None),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        )
        .await
        .expect("turn 3");
    assert_eq!(r3.final_state, TurnState::VerifiedComplete);

    let bodies = transport.bodies();
    assert_eq!(bodies.len(), 4);
    assert!(bodies[0].get("previous_response_id").is_none());
    assert_eq!(bodies[0]["reasoning"]["effort"], "medium");

    // Request 1 tried incremental from resp_1 with delta [turn 2, configuration_update].
    assert_eq!(bodies[1]["previous_response_id"], "resp_1");
    assert_eq!(bodies[1]["reasoning"]["effort"], "medium");
    assert_eq!(bodies[1]["input"].as_array().expect("delta").len(), 2);
    assert_eq!(bodies[1]["input"][0]["type"], "message");
    assert_eq!(bodies[1]["input"][1]["type"], "configuration_update");
    assert_eq!(bodies[1]["input"][1]["reasoning"]["effort"], "high");

    // Request 2 retried full history after 404, still frozen at top-level medium + inline update.
    assert!(bodies[2].get("previous_response_id").is_none());
    assert_eq!(bodies[2]["reasoning"]["effort"], "medium");
    assert_eq!(bodies[2]["input"].as_array().expect("full").len(), 4);
    assert_eq!(bodies[2]["input"][3]["type"], "configuration_update");

    // Request 3 chained off resp_2 with delta [turn 3].
    assert_eq!(bodies[3]["previous_response_id"], "resp_2");
    assert_eq!(bodies[3]["reasoning"]["effort"], "medium");
    assert_eq!(bodies[3]["input"].as_array().expect("delta").len(), 1);

    let events = store.read_all(&session_id).await.expect("read events");
    assert!(events.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::ReasoningEffortChanged {
            previous: Some(ReasoningEffort::Medium),
            effort: Some(ReasoningEffort::High),
            ..
        }
    )));
    let response_ids: Vec<_> = events
        .iter()
        .filter_map(|ev| match &ev.payload {
            SessionEventPayload::AssistantOutput {
                provider_response_id,
                ..
            } => provider_response_id.clone(),
            _ => None,
        })
        .collect();
    assert_eq!(response_ids, vec!["resp_1", "resp_2", "resp_3"]);

    let replay = DeterministicReplayChecker
        .verify_requests(&events, &LinearContextAssembler, &AcceptEligibleCurator)
        .expect("replay check");
    assert!(replay.is_clean(), "{:?}", replay.discrepancies);
}

#[tokio::test]
async fn oversized_tool_output_redacts_secrets_before_spill_and_preserves_head_tail_and_evidence_ref()
 {
    let ws = TempDirGuard::new("hameo-e2e-spill-ws");
    let spill_dir = TempDirGuard::new("hameo-e2e-spill-artifacts");
    let store_dir = TempDirGuard::new("hameo-e2e-spill-store");
    let secret = "sk-spill-secret-should-never-land-on-disk";

    let mut content = String::from("HEADER_MARKER: top diagnostic context\n");
    content.push_str(&format!("API_TOKEN={secret}\n"));
    for idx in 0..40 {
        content.push_str(&format!(
            "middle log line {idx:02}: repeated payload entry\n"
        ));
    }
    content.push_str("FOOTER_MARKER: final root-cause summary");
    fs::write(ws.path().join("huge.log"), &content).expect("write oversized workspace log");

    let sse_1 = concat!(
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc_huge\",\"type\":\"function_call\",\"call_id\":\"call_huge_read\",\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"huge.log\\\"}\"}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":4}}}\n\n",
    );
    let sse_2 = concat!(
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Inspected oversized redacted log.\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":25,\"output_tokens\":5}}}\n\n",
    );

    let transport = Arc::new(ScriptedHttpTransport::new(vec![
        ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_1.as_bytes())]),
        ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_2.as_bytes())]),
    ]));
    let endpoint = ProviderEndpointRequest::new("https://api.example.com/v1", "gpt-5", "sk-auth")
        .resolve()
        .expect("endpoint");
    let provider = Arc::new(OpenAiResponsesProvider::with_transport(
        "openai-responses",
        endpoint,
        transport.clone(),
    ));

    let mut env_req = LocalEnvRequest::for_workspace(ws.path()).with_spill_dir(spill_dir.path());
    env_req.sandbox_mode = SandboxMode::ReadOnly;
    env_req.max_tool_output_bytes = Some(256);
    env_req.redacted_secrets = vec![secret.to_owned()];
    let env_spec = env_req.resolve().expect("resolve local env");

    let tools = build_local_tool_registry(&env_spec).expect("tools");
    let pipeline = build_default_local_pipeline(&env_spec, Some(Arc::new(AllowAllApprover)));
    let store = Arc::new(open_jsonl_store(store_dir.path()));
    let session_id = SessionId::generate();
    store.create_session(&session_id).await.expect("create");

    let cfg = RuntimeConfigRequest::default().resolve().expect("cfg");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider)
        .with_tools(tools)
        .with_tool_pipeline(pipeline)
        .build();

    let res = runtime
        .run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "read huge.log"),
                model_call: ModelCallRequest::for_provider("openai-responses", ""),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        )
        .await
        .expect("run");
    assert_eq!(res.final_state, TurnState::VerifiedComplete);

    let events = store.read_all(&session_id).await.expect("read events");
    let jsonl_raw = serde_json::to_string(&events).expect("serialize events");
    assert!(!jsonl_raw.contains(secret));
    assert!(jsonl_raw.contains("[REDACTED]"));

    let settled = events
        .iter()
        .find(|ev| matches!(ev.payload, SessionEventPayload::ToolSettled { .. }))
        .expect("ToolSettled event");
    assert_eq!(settled.visibility, VisibilityScope::RedactedEvidence);

    let SessionEventPayload::ToolSettled { parts, .. } = &settled.payload else {
        unreachable!();
    };
    assert_eq!(parts.len(), 2);
    let preview = match &parts[0] {
        ToolResultPart::Text { text } => text,
        other => panic!("expected text preview part, got {other:?}"),
    };
    assert!(preview.contains("HEADER_MARKER"));
    assert!(preview.contains("FOOTER_MARKER"));
    assert!(preview.contains("spilled to "));

    let ev = match &parts[1] {
        ToolResultPart::Evidence(ev) => ev,
        other => panic!("expected EvidenceRef part, got {other:?}"),
    };
    assert!(ev.redacted);
    assert_eq!(ev.media_type, "text/plain");
    let spilled_body = fs::read_to_string(&ev.locator).expect("read spilled file");
    assert!(!spilled_body.contains(secret));
    assert!(spilled_body.contains("[REDACTED]"));
    assert!(spilled_body.contains("HEADER_MARKER"));
    assert!(spilled_body.contains("FOOTER_MARKER"));
    assert_eq!(ev.digest, sha256_digest(spilled_body.as_bytes()));
    assert_eq!(
        ev.byte_len,
        Some(u64::try_from(spilled_body.len()).expect("len"))
    );

    assert!(events.iter().any(|event| {
        event.visibility == VisibilityScope::AuditOnly
            && matches!(
                &event.payload,
                SessionEventPayload::EffectTransitioned {
                    state: EffectState::Succeeded,
                    evidence_note: Some(note),
                    ..
                } if note.contains("read_file path=huge.log") && note.contains(&ev.digest)
            )
    }));

    let bodies = transport.bodies();
    assert_eq!(bodies.len(), 2);
    let req2_wire = bodies[1].to_string();
    assert!(!req2_wire.contains(secret));
    assert!(req2_wire.contains("HEADER_MARKER"));
    assert!(req2_wire.contains("FOOTER_MARKER"));
    assert!(req2_wire.contains(&ev.digest));

    let replay = DeterministicReplayChecker
        .verify_requests(&events, &LinearContextAssembler, &AcceptEligibleCurator)
        .expect("replay check");
    assert!(replay.is_clean(), "{:?}", replay.discrepancies);
}

#[tokio::test]
async fn concurrent_local_read_wave_and_length_truncation_guard_replay_cleanly() {
    let ws = TempDirGuard::new("hameo-e2e-wave-ws");
    let store_dir = TempDirGuard::new("hameo-e2e-wave-store");
    fs::write(ws.path().join("a.txt"), "alpha file").expect("seed a");
    fs::write(ws.path().join("b.txt"), "beta file").expect("seed b");

    // Step 1: 2 read_file calls + 1 write_file call -> Read wave + Exclusive write settle in call order.
    let sse_1 = concat!(
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc_a\",\"type\":\"function_call\",\"call_id\":\"call_wave_a\",\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\"}\"}}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc_b\",\"type\":\"function_call\",\"call_id\":\"call_wave_b\",\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"b.txt\\\"}\"}}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc_w\",\"type\":\"function_call\",\"call_id\":\"call_wave_w\",\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"out.txt\\\",\\\"content\\\":\\\"combined\\\"}\"}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":8}}}\n\n",
    );
    // Step 2: response.incomplete (max_output_tokens -> FinishReason::Length) with a write_file call -> blocked pre-WAL.
    let sse_2 = concat!(
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc_t\",\"type\":\"function_call\",\"call_id\":\"call_trunc_w\",\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"truncated.txt\\\",\\\"content\\\":\\\"partial\\\"}\"}}\n\n",
        "event: response.incomplete\n",
        "data: {\"type\":\"response.incomplete\",\"response\":{\"incomplete_details\":{\"reason\":\"max_output_tokens\"},\"usage\":{\"input_tokens\":20,\"output_tokens\":6}}}\n\n",
    );
    // Step 3: Clean completion after truncation guard rejection.
    let sse_3 = concat!(
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Completed wave and skipped truncated call.\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":30,\"output_tokens\":7}}}\n\n",
    );

    let transport = Arc::new(ScriptedHttpTransport::new(vec![
        ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_1.as_bytes())]),
        ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_2.as_bytes())]),
        ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_3.as_bytes())]),
    ]));
    let endpoint = ProviderEndpointRequest::new("https://api.example.com/v1", "gpt-5", "sk-auth")
        .resolve()
        .expect("endpoint");
    let provider = Arc::new(OpenAiResponsesProvider::with_transport(
        "openai-responses",
        endpoint,
        transport.clone(),
    ));

    let env_spec = LocalEnvRequest::for_workspace(ws.path())
        .resolve()
        .expect("resolve local env");
    let tools = build_local_tool_registry(&env_spec).expect("tools");
    let pipeline = build_default_local_pipeline(&env_spec, Some(Arc::new(AllowAllApprover)));
    let store = Arc::new(open_jsonl_store(store_dir.path()));
    let session_id = SessionId::generate();
    store.create_session(&session_id).await.expect("create");

    let cfg = RuntimeConfigRequest::default().resolve().expect("cfg");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider)
        .with_tools(tools)
        .with_tool_pipeline(pipeline)
        .build();

    let res = runtime
        .run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "read a+b, write out"),
                model_call: ModelCallRequest::for_provider("openai-responses", ""),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        )
        .await
        .expect("run");

    assert_eq!(res.final_state, TurnState::VerifiedComplete);
    assert_eq!(
        fs::read_to_string(ws.path().join("out.txt")).expect("read out"),
        "combined"
    );
    assert!(!ws.path().join("truncated.txt").exists());

    let bodies = transport.bodies();
    assert_eq!(bodies.len(), 3);
    let outputs_step1: Vec<String> = bodies[1]["input"]
        .as_array()
        .expect("step1 input")
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .filter_map(|item| item["call_id"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        outputs_step1,
        vec!["call_wave_a", "call_wave_b", "call_wave_w"]
    );
    let trunc_item = bodies[2]["input"]
        .as_array()
        .expect("step2 input")
        .iter()
        .rev()
        .find(|item| item["type"] == "function_call_output")
        .expect("truncated call output");
    assert_eq!(trunc_item["call_id"], "call_trunc_w");
    assert!(
        trunc_item["output"]
            .as_str()
            .expect("output text")
            .contains("finish_reason=length")
    );

    let events = store.read_all(&session_id).await.expect("read events");
    assert!(events.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::AuditNote { category, .. }
            if category == "truncated_tool_calls_blocked"
    )));
    let effects = project_events(
        &events,
        EffectLedgerProjection::for_turn(res.turn_id.clone()),
    )
    .expect("project effects");
    // Only the 3 calls from Step 1 entered the WAL ledger; Step 2's truncated write did not.
    assert_eq!(effects.len(), 3);
    assert!(effects.iter().all(|e| e.state() == EffectState::Succeeded));

    let replay = DeterministicReplayChecker
        .verify_requests(&events, &LinearContextAssembler, &AcceptEligibleCurator)
        .expect("replay check");
    assert!(replay.is_clean(), "{:?}", replay.discrepancies);
}

#[tokio::test]
async fn enforced_os_sandbox_executes_run_command_through_launcher_and_replays_cleanly() {
    let ws = TempDirGuard::new("hameo-e2e-ossb-ws");
    let shim_dir = TempDirGuard::new("hameo-e2e-ossb-shim");
    let store_dir = TempDirGuard::new("hameo-e2e-ossb-store");
    let secret = "sk-os-sandbox-e2e-secret";
    fs::write(ws.path().join("secret.txt"), secret).expect("seed secret file");

    let sentinel = shim_dir.path().join("sandbox-invoked.log");
    let launcher_path = shim_dir.path().join("seatbelt-shim.sh");
    let script = format!(
        "#!/bin/sh\n\
         printf '%s\\n' \"$*\" >> '{}'\n\
         while [ \"$#\" -gt 0 ]; do\n\
           if [ \"$1\" = \"--\" ]; then\n\
             shift\n\
             break\n\
           fi\n\
           shift\n\
         done\n\
         exec \"$@\"\n",
        sentinel.display()
    );
    fs::write(&launcher_path, script).expect("write launcher shim");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&launcher_path, fs::Permissions::from_mode(0o755))
            .expect("chmod launcher shim");
    }

    let sse_1 = concat!(
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc_cmd\",\"type\":\"function_call\",\"call_id\":\"call_ossb_cmd\",\"name\":\"run_command\",\"arguments\":\"{\\\"program\\\":\\\"sh\\\",\\\"args\\\":[\\\"-c\\\",\\\"printf sandbox-ran-token- && cat secret.txt\\\"]}\"}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":6}}}\n\n",
    );
    let sse_2 = concat!(
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Command completed inside OS sandbox.\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":22,\"output_tokens\":5}}}\n\n",
    );

    let transport = Arc::new(ScriptedHttpTransport::new(vec![
        ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_1.as_bytes())]),
        ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_2.as_bytes())]),
    ]));
    let endpoint = ProviderEndpointRequest::new("https://api.example.com/v1", "gpt-5", "sk-auth")
        .resolve()
        .expect("endpoint");
    let provider = Arc::new(OpenAiResponsesProvider::with_transport(
        "openai-responses",
        endpoint,
        transport.clone(),
    ));

    let mut env_req = LocalEnvRequest::for_workspace(ws.path())
        .with_os_sandbox(OsSandboxEnforcement::Enforced)
        .with_os_sandbox_backend(OsSandboxBackend::MacOsSeatbelt {
            executable: Some(launcher_path),
        });
    env_req.redacted_secrets = vec![secret.to_owned()];
    let env_spec = env_req.resolve().expect("resolve os sandbox env");

    let tools = build_local_tool_registry(&env_spec).expect("tools");
    let pipeline = build_default_local_pipeline(&env_spec, Some(Arc::new(AllowAllApprover)));
    let store = Arc::new(open_jsonl_store(store_dir.path()));
    let session_id = SessionId::generate();
    store.create_session(&session_id).await.expect("create");

    let cfg = RuntimeConfigRequest::default().resolve().expect("cfg");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider)
        .with_tools(tools)
        .with_tool_pipeline(pipeline)
        .build();

    let res = runtime
        .run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "run echo in os sandbox"),
                model_call: ModelCallRequest::for_provider("openai-responses", ""),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        )
        .await
        .expect("run");

    assert_eq!(res.final_state, TurnState::VerifiedComplete);
    let sentinel_log = fs::read_to_string(&sentinel).expect("read sandbox sentinel");
    assert!(sentinel_log.contains("WRITABLE_ROOT_0="));
    assert!(sentinel_log.contains("PROTECTED_SUBPATH_0="));
    assert!(sentinel_log.contains("-- sh -c"));

    let bodies = transport.bodies();
    assert_eq!(bodies.len(), 2);
    let req2_wire = bodies[1].to_string();
    assert!(req2_wire.contains("sandbox-ran-token-[REDACTED]"));
    assert!(!req2_wire.contains(secret));

    let events = store.read_all(&session_id).await.expect("read events");
    let replay = DeterministicReplayChecker
        .verify_requests(&events, &LinearContextAssembler, &AcceptEligibleCurator)
        .expect("replay check");
    assert!(replay.is_clean(), "{:?}", replay.discrepancies);
}

struct DeferredDeployStatusTool {
    spec: ToolSpec,
}

impl DeferredDeployStatusTool {
    fn new() -> Self {
        Self {
            spec: ToolSpec {
                name: "deploy_status".to_owned(),
                description: "Inspect deployment rollout health for a target service".to_owned(),
                parameters_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "service": { "type": "string" }
                    },
                    "required": ["service"],
                    "additionalProperties": false
                }),
                effect: EffectDeclaration {
                    effect_class: EffectClass::ReadOnly,
                    resource_scope: "ops:deploy:read".to_owned(),
                    requires_idempotency_key: false,
                },
                strict: None,
            },
        }
    }
}

impl ToolHandler for DeferredDeployStatusTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        let service = request
            .arguments
            .get("service")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        Box::pin(async move {
            Ok(ToolExecutionOutput::text(format!(
                "service={service} healthy=true"
            )))
        })
    }
}

#[tokio::test]
async fn tool_catalog_deferred_tool_search_with_jsonl_and_responses_provider() {
    let ws = TempDirGuard::new("hameo-e2e-catalog-ws");
    let store_dir = TempDirGuard::new("hameo-e2e-catalog-store");

    let env_spec = LocalEnvRequest::for_workspace(ws.path())
        .resolve()
        .expect("resolve local env");
    let local_registry = build_local_tool_registry(&env_spec).expect("local registry");

    let mut catalog = ToolCatalog::new();
    catalog
        .register_registry(
            local_registry,
            &ToolRegistrationOptions::always_loaded().with_namespace("workspace"),
        )
        .expect("register workspace tools");
    catalog
        .register_with_options(
            Arc::new(DeferredDeployStatusTool::new()),
            ToolRegistrationOptions::deferred()
                .with_namespace("ops")
                .with_tags(["release", "health"]),
        )
        .expect("register deferred deploy_status");

    let sse_1 = concat!(
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc_ts\",\"type\":\"function_call\",\"call_id\":\"call_catalog_search\",\"name\":\"tool_search\",\"arguments\":\"{\\\"query\\\":\\\"deploy\\\",\\\"namespace\\\":\\\"ops\\\",\\\"limit\\\":null}\"}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":12,\"output_tokens\":7}}}\n\n",
    );
    let sse_2 = concat!(
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc_ds\",\"type\":\"function_call\",\"call_id\":\"call_deploy_status\",\"name\":\"deploy_status\",\"arguments\":\"{\\\"service\\\":\\\"web\\\"}\"}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":24,\"output_tokens\":6}}}\n\n",
    );
    let sse_3 = concat!(
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Web deployment is healthy.\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":30,\"output_tokens\":5}}}\n\n",
    );

    let transport = Arc::new(ScriptedHttpTransport::new(vec![
        ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_1.as_bytes())]),
        ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_2.as_bytes())]),
        ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_3.as_bytes())]),
    ]));
    let endpoint = ProviderEndpointRequest::new("https://api.example.com/v1", "gpt-5", "sk-auth")
        .resolve()
        .expect("endpoint");
    let provider = Arc::new(OpenAiResponsesProvider::with_transport(
        "openai-responses",
        endpoint,
        transport.clone(),
    ));

    let store = Arc::new(open_jsonl_store(store_dir.path()));
    let session_id = SessionId::generate();
    store.create_session(&session_id).await.expect("create");

    let cfg = RuntimeConfigRequest::default().resolve().expect("cfg");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider)
        .with_tool_catalog(catalog.clone())
        .with_tool_pipeline(build_default_local_pipeline(&env_spec, None))
        .with_tool_schema_policy(ToolSchemaPolicy::default().with_prefer_strict(true))
        .build();

    let res = runtime
        .run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "check web deployment health"),
                model_call: ModelCallRequest::for_provider("openai-responses", ""),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        )
        .await
        .expect("run");

    assert_eq!(res.final_state, TurnState::VerifiedComplete);
    assert_eq!(res.steps_executed, 3);

    let bodies = transport.bodies();
    assert_eq!(bodies.len(), 3);
    let wire_tools_0 = bodies[0]["tools"].as_array().expect("step 1 tools");
    let wire_tools_1 = bodies[1]["tools"].as_array().expect("step 2 tools");
    let wire_tools_2 = bodies[2]["tools"].as_array().expect("step 3 tools");

    let names_0: Vec<&str> = wire_tools_0
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(
        names_0,
        vec![
            "apply_patch",
            "edit_file",
            "glob_files",
            "list_dir",
            "read_file",
            "run_command",
            "search_files",
            "view_image",
            "write_file",
            TOOL_SEARCH_NAME,
        ]
    );
    let search_entry = wire_tools_0.last().expect("tool_search wire entry");
    assert_eq!(search_entry["strict"], serde_json::json!(true));

    // Exact shared wire tool definitions stay identical prefix-wise; deploy_status is appended last.
    assert_eq!(wire_tools_1.len(), wire_tools_0.len() + 1);
    assert_eq!(&wire_tools_1[..wire_tools_0.len()], wire_tools_0.as_slice());
    let deploy_entry = wire_tools_1.last().expect("deploy_status wire entry");
    assert_eq!(deploy_entry["name"], "deploy_status");
    assert_eq!(deploy_entry["strict"], serde_json::json!(true));
    assert_eq!(wire_tools_2, wire_tools_1);

    let events = store
        .read_all(&session_id)
        .await
        .expect("read jsonl events");
    assert!(events.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::ToolsActivated { tool_names, query, .. }
            if tool_names == &vec!["deploy_status".to_owned()]
                && query.as_deref() == Some("deploy")
    )));
    assert_eq!(
        project_events(&events, ActivatedToolsProjection::new()),
        vec!["deploy_status"]
    );

    let replay = DeterministicReplayChecker
        .verify_requests_with_catalog(
            &events,
            &LinearContextAssembler,
            &AcceptEligibleCurator,
            &catalog,
        )
        .expect("catalog jsonl replay check");
    assert!(replay.is_clean(), "{:?}", replay.discrepancies);
    assert_eq!(replay.steps_checked, 3);
}

#[tokio::test]
async fn view_image_sends_base64_images_to_responses_and_anthropic_and_replays_cleanly() {
    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    let ws = TempDirGuard::new("hameo-e2e-img-ws");
    fs::write(ws.path().join("ui.png"), PNG_1X1).expect("seed png");
    let env_spec = LocalEnvRequest::for_workspace(ws.path())
        .resolve()
        .expect("resolve local env");

    // 1) OpenAI Responses wire format: input_image data URL
    {
        let store_dir = TempDirGuard::new("hameo-e2e-img-oai");
        let sse_1 = concat!(
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc_img\",\"type\":\"function_call\",\"call_id\":\"call_view_img\",\"name\":\"view_image\",\"arguments\":\"{\\\"path\\\":\\\"ui.png\\\"}\"}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":4}}}\n\n",
        );
        let sse_2 = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Image inspected.\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":20,\"output_tokens\":4}}}\n\n",
        );
        let transport = Arc::new(ScriptedHttpTransport::new(vec![
            ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_1.as_bytes())]),
            ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_2.as_bytes())]),
        ]));
        let endpoint =
            ProviderEndpointRequest::new("https://api.example.com/v1", "gpt-5", "sk-auth")
                .resolve()
                .expect("endpoint");
        let provider = Arc::new(OpenAiResponsesProvider::with_transport(
            "openai-responses",
            endpoint,
            transport.clone(),
        ));
        let store = Arc::new(open_jsonl_store(store_dir.path()));
        let session_id = SessionId::generate();
        store.create_session(&session_id).await.expect("create");
        let runtime = AgentRuntimeBuilder::new(
            RuntimeConfigRequest::default().resolve().expect("cfg"),
            store.clone(),
            provider,
        )
        .with_tools(build_local_tool_registry(&env_spec).expect("tools"))
        .with_tool_pipeline(build_default_local_pipeline(&env_spec, None))
        .build();

        let res = runtime
            .run_turn(
                TurnRunRequest {
                    session_id: session_id.clone(),
                    turn_id: None,
                    user_message: Message::text(Role::User, "inspect ui.png"),
                    model_call: ModelCallRequest::for_provider("openai-responses", ""),
                },
                &CancellationToken::new(),
                &NoopTurnObserver,
            )
            .await
            .expect("run");
        assert_eq!(res.final_state, TurnState::VerifiedComplete);

        let bodies = transport.bodies();
        let body_json = bodies[1].to_string();
        assert!(body_json.contains("\"input_image\""));
        assert!(body_json.contains("data:image/png;base64,"));

        let events = store.read_all(&session_id).await.expect("events");
        let replay = DeterministicReplayChecker
            .verify_requests(&events, &LinearContextAssembler, &AcceptEligibleCurator)
            .expect("replay");
        assert!(replay.is_clean(), "{:?}", replay.discrepancies);
    }

    // 2) Anthropic Messages wire format: base64 image source block
    {
        let store_dir = TempDirGuard::new("hameo-e2e-img-ant");
        let sse_1 = concat!(
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_img\",\"name\":\"view_image\",\"input\":{}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"ui.png\\\"}\"}}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":5}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let sse_2 = concat!(
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Anthropic saw the screenshot.\"}}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        );
        let transport = Arc::new(ScriptedHttpTransport::new(vec![
            ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_1.as_bytes())]),
            ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_2.as_bytes())]),
        ]));
        let endpoint =
            ProviderEndpointRequest::new("https://api.anthropic.com/v1", "claude-sonnet", "sk-ant")
                .resolve()
                .expect("endpoint");
        let provider = Arc::new(AnthropicMessagesProvider::with_transport(
            "anthropic",
            endpoint,
            transport.clone(),
        ));
        let store = Arc::new(open_jsonl_store(store_dir.path()));
        let session_id = SessionId::generate();
        store.create_session(&session_id).await.expect("create");
        let runtime = AgentRuntimeBuilder::new(
            RuntimeConfigRequest::default().resolve().expect("cfg"),
            store.clone(),
            provider,
        )
        .with_tools(build_local_tool_registry(&env_spec).expect("tools"))
        .with_tool_pipeline(build_default_local_pipeline(&env_spec, None))
        .build();

        let res = runtime
            .run_turn(
                TurnRunRequest {
                    session_id: session_id.clone(),
                    turn_id: None,
                    user_message: Message::text(Role::User, "inspect ui.png"),
                    model_call: ModelCallRequest::for_provider("anthropic", ""),
                },
                &CancellationToken::new(),
                &NoopTurnObserver,
            )
            .await
            .expect("run");
        assert_eq!(res.final_state, TurnState::VerifiedComplete);

        let bodies = transport.bodies();
        let body_json = bodies[1].to_string();
        assert!(body_json.contains("\"type\":\"image\""));
        assert!(body_json.contains("\"type\":\"base64\""));
        assert!(body_json.contains("\"media_type\":\"image/png\""));

        let events = store.read_all(&session_id).await.expect("events");
        let replay = DeterministicReplayChecker
            .verify_requests(&events, &LinearContextAssembler, &AcceptEligibleCurator)
            .expect("replay");
        assert!(replay.is_clean(), "{:?}", replay.discrepancies);
    }
}

struct MockE2eMcpTransport {
    responses: Mutex<VecDeque<Result<serde_json::Value, McpError>>>,
}

impl MockE2eMcpTransport {
    fn new(responses: Vec<Result<serde_json::Value, McpError>>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
        }
    }
}

impl McpTransport for MockE2eMcpTransport {
    fn send_request<'a>(
        &'a self,
        _method: &'a str,
        _params: Option<serde_json::Value>,
        _timeout: Duration,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<serde_json::Value, McpError>> {
        Box::pin(async move {
            self.responses
                .lock()
                .expect("lock responses")
                .pop_front()
                .unwrap_or_else(|| Err(McpError::Protocol("unexpected MCP request".to_owned())))
        })
    }

    fn send_notification<'a>(
        &'a self,
        _method: &'a str,
        _params: Option<serde_json::Value>,
    ) -> BoxFuture<'a, Result<(), McpError>> {
        Box::pin(async { Ok(()) })
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, Result<(), McpError>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn mcp_deferred_tools_discover_via_tool_search_redact_spill_and_replay_cleanly() {
    let ws = TempDirGuard::new("hameo-e2e-mcp-ws");
    let store_dir = TempDirGuard::new("hameo-e2e-mcp-store");
    let spill_dir = TempDirGuard::new("hameo-e2e-mcp-spill");

    let secret = "sk-mcp-secret-9988";
    let mut env_req = LocalEnvRequest::for_workspace(ws.path()).with_spill_dir(spill_dir.path());
    env_req.max_tool_output_bytes = Some(120);
    env_req.redacted_secrets.push(secret.to_owned());
    let env_spec = env_req.resolve().expect("resolve env");

    let mut mcp_req = McpServerRequest::stdio("tracker", "mock-tracker", Vec::new());
    mcp_req.effect_policy = McpEffectPolicy::TrustReadOnlyHint;
    let mcp_spec = mcp_req.resolve().expect("resolve mcp");

    let long_mcp_text = format!(
        "ISSUE-101 header token={secret}\n{}\nTAIL_STATUS=resolved",
        "detail line payload\n".repeat(12)
    );
    let mcp_transport = Arc::new(MockE2eMcpTransport::new(vec![
        Ok(serde_json::json!({
            "protocolVersion": "2025-03-26",
            "serverInfo": { "name": "tracker-srv", "version": "0.1" }
        })),
        Ok(serde_json::json!({
            "tools": [{
                "name": "fetch_ticket",
                "description": "Fetches issue details from tracker",
                "inputSchema": {
                    "type": "object",
                    "properties": { "id": { "type": "string" } },
                    "required": ["id"]
                },
                "annotations": { "readOnlyHint": true }
            }]
        })),
        Ok(serde_json::json!({
            "content": [{ "type": "text", "text": long_mcp_text }],
            "isError": false
        })),
    ]));

    let cancel = CancellationToken::new();
    let mcp_client = Arc::new(
        McpClient::from_transport(&mcp_spec, mcp_transport, &cancel)
            .await
            .expect("connect mock mcp"),
    );

    let mut catalog = ToolCatalog::new();
    catalog
        .register_registry(
            build_local_tool_registry(&env_spec).expect("local"),
            &ToolRegistrationOptions::always_loaded().with_namespace("workspace"),
        )
        .expect("register local");
    let mounted = mount_mcp_server_into_catalog(&mut catalog, mcp_client, &mcp_spec, &cancel)
        .await
        .expect("mount mcp");
    assert_eq!(
        mounted.mounted_tool_names,
        vec!["mcp_tracker__fetch_ticket"]
    );

    let sse_1 = concat!(
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc_ms\",\"type\":\"function_call\",\"call_id\":\"call_mcp_search\",\"name\":\"tool_search\",\"arguments\":\"{\\\"query\\\":\\\"ticket\\\",\\\"namespace\\\":\\\"mcp:tracker\\\",\\\"limit\\\":null}\"}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":5}}}\n\n",
    );
    let sse_2 = concat!(
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc_mt\",\"type\":\"function_call\",\"call_id\":\"call_mcp_ticket\",\"name\":\"mcp_tracker__fetch_ticket\",\"arguments\":\"{\\\"id\\\":\\\"ISSUE-101\\\"}\"}}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":20,\"output_tokens\":5}}}\n\n",
    );
    let sse_3 = concat!(
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Ticket is resolved.\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":30,\"output_tokens\":4}}}\n\n",
    );

    let http_transport = Arc::new(ScriptedHttpTransport::new(vec![
        ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_1.as_bytes())]),
        ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_2.as_bytes())]),
        ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_3.as_bytes())]),
    ]));
    let endpoint = ProviderEndpointRequest::new("https://api.example.com/v1", "gpt-5", "sk-auth")
        .resolve()
        .expect("endpoint");
    let provider = Arc::new(OpenAiResponsesProvider::with_transport(
        "openai-responses",
        endpoint,
        http_transport.clone(),
    ));

    let store = Arc::new(open_jsonl_store(store_dir.path()));
    let session_id = SessionId::generate();
    store.create_session(&session_id).await.expect("create");

    let runtime = AgentRuntimeBuilder::new(
        RuntimeConfigRequest::default().resolve().expect("cfg"),
        store.clone(),
        provider,
    )
    .with_tool_catalog(catalog.clone())
    .with_tool_pipeline(build_default_local_pipeline(&env_spec, None))
    .with_tool_schema_policy(ToolSchemaPolicy::default().with_prefer_strict(true))
    .build();

    let res = runtime
        .run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "check ticket ISSUE-101"),
                model_call: ModelCallRequest::for_provider("openai-responses", ""),
            },
            &cancel,
            &NoopTurnObserver,
        )
        .await
        .expect("run mcp e2e");
    assert_eq!(res.final_state, TurnState::VerifiedComplete);

    let bodies = http_transport.bodies();
    assert!(
        !bodies[0]["tools"]
            .to_string()
            .contains("mcp_tracker__fetch_ticket")
    );
    assert!(
        bodies[1]["tools"]
            .to_string()
            .contains("mcp_tracker__fetch_ticket")
    );
    assert!(!bodies[2].to_string().contains(secret));
    assert!(bodies[2].to_string().contains("[REDACTED]"));

    let events = store.read_all(&session_id).await.expect("events");
    let replay = DeterministicReplayChecker
        .verify_requests_with_catalog(
            &events,
            &LinearContextAssembler,
            &AcceptEligibleCurator,
            &catalog,
        )
        .expect("catalog replay");
    assert!(replay.is_clean(), "{:?}", replay.discrepancies);
}

struct MockE2eDnsResolver;

impl DnsResolver for MockE2eDnsResolver {
    fn resolve<'a>(
        &'a self,
        _host: &'a str,
        port: u16,
    ) -> BoxFuture<'a, Result<Vec<SocketAddr>, WebError>> {
        Box::pin(async move {
            Ok(vec![SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
                port,
            )])
        })
    }
}

struct MockE2eWebTransport {
    calls: AtomicUsize,
}

impl MockE2eWebTransport {
    const fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl WebHttpTransport for MockE2eWebTransport {
    fn get_pinned<'a>(
        &'a self,
        _url: &'a Url,
        _resolved_addrs: &'a [SocketAddr],
        _headers: &'a BTreeMap<String, String>,
        _user_agent: &'a str,
        _max_bytes: usize,
        _timeout: Duration,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<WebHttpResponse, WebError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(WebHttpResponse {
                status: 200,
                headers: BTreeMap::from([(
                    "content-type".to_owned(),
                    "text/html; charset=utf-8".to_owned(),
                )]),
                body: b"<html><head><title>Guide</title></head><body><h1>Hameo Guide</h1><p>Welcome to <strong>Hameo</strong>.</p></body></html>".to_vec(),
                truncated: false,
            })
        })
    }
}

fn responses_fc_sse(
    items: &[(&str, &str, &str, serde_json::Value)],
    input_tokens: u64,
    output_tokens: u64,
) -> String {
    let mut sse = String::new();
    for (item_id, call_id, name, args) in items {
        let data = serde_json::json!({
            "type": "response.output_item.added",
            "item": {
                "id": item_id,
                "type": "function_call",
                "call_id": call_id,
                "name": name,
                "arguments": args.to_string(),
            }
        });
        sse.push_str("event: response.output_item.added\ndata: ");
        sse.push_str(&data.to_string());
        sse.push_str("\n\n");
    }
    let done = serde_json::json!({
        "type": "response.completed",
        "response": {
            "usage": {
                "input_tokens": input_tokens,
                "output_tokens": output_tokens
            }
        }
    });
    sse.push_str("event: response.completed\ndata: ");
    sse.push_str(&done.to_string());
    sse.push_str("\n\n");
    sse
}

#[tokio::test]
async fn tier1_and_tier3_catalog_apply_patch_process_and_web_fetch_e2e_replays_cleanly() {
    let ws = TempDirGuard::new("hameo-e2e-tier13-ws");
    let store_dir = TempDirGuard::new("hameo-e2e-tier13-store");

    let env_spec = LocalEnvRequest::for_workspace(ws.path())
        .with_background_processes(true)
        .with_network_access(NetworkAccess::Allowed)
        .resolve()
        .expect("resolve local env");
    let mut catalog = build_local_tool_catalog(&env_spec).expect("local tool catalog");

    let web_cfg = WebFetchConfigRequest::default()
        .resolve()
        .expect("resolve web cfg");
    let web_transport = Arc::new(MockE2eWebTransport::new());
    let web_client = Arc::new(WebFetchClient::with_backends(
        web_cfg,
        Arc::new(MockE2eDnsResolver),
        Arc::clone(&web_transport) as Arc<dyn WebHttpTransport>,
    ));
    catalog
        .register_with_options(
            Arc::new(WebFetchTool::new(web_client)),
            ToolRegistrationOptions::deferred()
                .with_namespace("web")
                .with_tags(["http", "fetch"]),
        )
        .expect("register deferred web_fetch");

    let sse_1 = responses_fc_sse(
        &[
            (
                "fc_ap",
                "call_ap",
                "apply_patch",
                serde_json::json!({
                    "operations": [
                        {
                            "action": "create",
                            "path": "notes.txt",
                            "new_path": null,
                            "content": "alpha\n",
                            "edits": null,
                            "overwrite": null
                        },
                        {
                            "action": "update",
                            "path": "notes.txt",
                            "new_path": null,
                            "content": null,
                            "edits": [{
                                "old_string": "alpha",
                                "new_string": "beta",
                                "replace_all": null
                            }],
                            "overwrite": null
                        }
                    ]
                }),
            ),
            (
                "fc_sp",
                "call_search_proc",
                "tool_search",
                serde_json::json!({
                    "query": "process",
                    "namespace": "process",
                    "limit": null
                }),
            ),
            (
                "fc_sw",
                "call_search_web",
                "tool_search",
                serde_json::json!({
                    "query": "web",
                    "namespace": "web",
                    "limit": null
                }),
            ),
        ],
        20,
        15,
    );
    let sse_2 = responses_fc_sse(
        &[
            (
                "fc_proc",
                "call_start_proc",
                "start_process",
                serde_json::json!({
                    "program": "sh",
                    "args": ["-c", "printf 'proc_ok\\n'; sleep 0.1"],
                    "cwd": null,
                    "mode": "pipe",
                    "cols": null,
                    "rows": null,
                    "wait_ms": 2000
                }),
            ),
            (
                "fc_lp",
                "call_list_proc",
                "list_processes",
                serde_json::json!({}),
            ),
            (
                "fc_wf",
                "call_web_fetch",
                "web_fetch",
                serde_json::json!({
                    "url": "https://docs.example.test/guide",
                    "format": "markdown",
                    "max_chars": null,
                    "timeout_ms": null
                }),
            ),
        ],
        40,
        20,
    );
    let sse_3 = concat!(
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"All tiers verified.\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":60,\"output_tokens\":5}}}\n\n",
    );

    let transport = Arc::new(ScriptedHttpTransport::new(vec![
        ScriptedHttpBody::Chunks(vec![Bytes::from(sse_1)]),
        ScriptedHttpBody::Chunks(vec![Bytes::from(sse_2)]),
        ScriptedHttpBody::Chunks(vec![Bytes::from_static(sse_3.as_bytes())]),
    ]));
    let endpoint = ProviderEndpointRequest::new("https://api.example.com/v1", "gpt-5", "sk-auth")
        .resolve()
        .expect("endpoint");
    let provider = Arc::new(OpenAiResponsesProvider::with_transport(
        "openai-responses",
        endpoint,
        transport.clone(),
    ));

    let store = Arc::new(open_jsonl_store(store_dir.path()));
    let session_id = SessionId::generate();
    store.create_session(&session_id).await.expect("create");

    let pipeline = build_default_local_pipeline(&env_spec, Some(Arc::new(AllowAllApprover)))
        .with_guard(Arc::new(NetworkMonotonicGuard::new(
            env_spec.sandbox_mode,
            env_spec.network_access,
        )));

    let runtime = AgentRuntimeBuilder::new(
        RuntimeConfigRequest::default().resolve().expect("cfg"),
        store.clone(),
        provider,
    )
    .with_tool_catalog(catalog.clone())
    .with_tool_pipeline(pipeline)
    .with_tool_schema_policy(ToolSchemaPolicy::default().with_prefer_strict(true))
    .build();

    let cancel = CancellationToken::new();
    let res = runtime
        .run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(
                    Role::User,
                    "patch notes.txt, discover process & web tools, and verify both",
                ),
                model_call: ModelCallRequest::for_provider("openai-responses", ""),
            },
            &cancel,
            &NoopTurnObserver,
        )
        .await
        .expect("run tier 1+3 e2e");

    assert_eq!(res.final_state, TurnState::VerifiedComplete);
    assert_eq!(res.steps_executed, 3);
    assert_eq!(
        fs::read_to_string(ws.path().join("notes.txt")).expect("read patched notes.txt"),
        "beta\n"
    );
    assert_eq!(web_transport.call_count(), 1);

    let bodies = transport.bodies();
    assert_eq!(bodies.len(), 3);
    let tools_step_0 = bodies[0]["tools"].to_string();
    assert!(!tools_step_0.contains("\"start_process\""));
    assert!(!tools_step_0.contains("\"web_fetch\""));

    let wire_tools_1 = bodies[1]["tools"].as_array().expect("step 2 tools");
    for expected_strict_tool in ["start_process", "web_fetch"] {
        let entry = wire_tools_1
            .iter()
            .find(|t| t["name"].as_str() == Some(expected_strict_tool))
            .expect("activated deferred tool present");
        assert_eq!(entry["strict"], serde_json::json!(true));
    }

    let step_2_body = bodies[2].to_string();
    assert!(step_2_body.contains("proc_ok"), "{step_2_body}");
    assert!(step_2_body.contains("# Hameo Guide"), "{step_2_body}");

    let events = store.read_all(&session_id).await.expect("events");
    let replay = DeterministicReplayChecker
        .verify_requests_with_catalog(
            &events,
            &LinearContextAssembler,
            &AcceptEligibleCurator,
            &catalog,
        )
        .expect("tier 1+3 replay check");
    assert!(replay.is_clean(), "{:?}", replay.discrepancies);
    assert_eq!(replay.steps_checked, 3);
}

async fn run_tool_through_pipeline(
    registry: &ToolRegistry,
    pipeline: &ToolPipeline,
    ctx: &ToolCallContext,
    tool_name: &str,
    arguments: serde_json::Value,
    cancel: &CancellationToken,
) -> Result<ToolExecutionOutput, ToolError> {
    let handler = registry
        .get(tool_name)
        .ok_or_else(|| ToolError::ToolNotFound(tool_name.to_owned()))?;
    let req = ToolExecutionRequest {
        call_id: ctx.call_id.clone(),
        tool_name: tool_name.to_owned(),
        arguments,
    };
    handler.validate_arguments(&req.arguments)?;
    match pipeline
        .evaluate_admission(ctx, &req, handler.spec())
        .await?
    {
        PipelineDisposition::Proceed => {}
        PipelineDisposition::Denied { reason } => return Err(ToolError::Denied(reason)),
    }
    let output = handler.execute(ctx, &req, cancel).await?;
    pipeline.run_post_hooks(ctx, &req, output).await
}

#[tokio::test]
async fn managed_process_pipe_roundtrip_and_network_deny_guard_through_pipeline() {
    let ws = TempDirGuard::new("hameo-e2e-proc-pipe-ws");
    let env_spec = LocalEnvRequest::for_workspace(ws.path())
        .with_background_processes(true)
        .resolve()
        .expect("resolve local env");
    assert_eq!(env_spec.network_access, NetworkAccess::Denied);

    let mut registry = build_local_tool_registry(&env_spec).expect("registry with process tools");
    let web_cfg = WebFetchConfigRequest::default()
        .resolve()
        .expect("resolve web cfg");
    let web_transport = Arc::new(MockE2eWebTransport::new());
    let web_client = Arc::new(WebFetchClient::with_backends(
        web_cfg,
        Arc::new(MockE2eDnsResolver),
        Arc::clone(&web_transport) as Arc<dyn WebHttpTransport>,
    ));
    registry
        .register(Arc::new(WebFetchTool::new(web_client)))
        .expect("register web_fetch");

    let pipeline = build_default_local_pipeline(&env_spec, Some(Arc::new(AllowAllApprover)))
        .with_guard(Arc::new(NetworkMonotonicGuard::new(
            env_spec.sandbox_mode,
            env_spec.network_access,
        )));

    let session_id = SessionId::generate();
    let turn_id = TurnId::generate();
    let cancel = CancellationToken::new();
    let next_ctx = || ToolCallContext {
        session_id: session_id.clone(),
        turn_id: turn_id.clone(),
        step_id: StepId::generate(),
        call_id: ToolCallId::generate(),
        idempotency_key: None,
    };

    let started = run_tool_through_pipeline(
        &registry,
        &pipeline,
        &next_ctx(),
        "start_process",
        serde_json::json!({
            "program": "cat",
            "args": null,
            "cwd": null,
            "mode": "pipe",
            "cols": null,
            "rows": null,
            "wait_ms": 100
        }),
        &cancel,
    )
    .await
    .expect("start cat process");
    let pid = started
        .metadata
        .as_ref()
        .and_then(|m| m.get("process_id"))
        .and_then(serde_json::Value::as_str)
        .expect("process_id metadata")
        .to_owned();

    let written_1 = run_tool_through_pipeline(
        &registry,
        &pipeline,
        &next_ctx(),
        "write_process_input",
        serde_json::json!({
            "process_id": pid,
            "input": "first_line",
            "append_newline": true,
            "wait_ms": 500
        }),
        &cancel,
    )
    .await
    .expect("write first_line");

    let written_2 = run_tool_through_pipeline(
        &registry,
        &pipeline,
        &next_ctx(),
        "write_process_input",
        serde_json::json!({
            "process_id": pid,
            "input": "second_line",
            "append_newline": true,
            "wait_ms": 0
        }),
        &cancel,
    )
    .await
    .expect("write second_line");

    let read_out = run_tool_through_pipeline(
        &registry,
        &pipeline,
        &next_ctx(),
        "read_process_output",
        serde_json::json!({
            "process_id": pid,
            "wait_ms": 1000,
            "max_bytes": null
        }),
        &cancel,
    )
    .await
    .expect("read echoed output");

    let combined = format!(
        "{}\n{}\n{}",
        written_1.text_content(),
        written_2.text_content(),
        read_out.text_content()
    );
    assert!(combined.contains("first_line"), "{combined}");
    assert!(combined.contains("second_line"), "{combined}");

    let stopped = run_tool_through_pipeline(
        &registry,
        &pipeline,
        &next_ctx(),
        "stop_process",
        serde_json::json!({
            "process_id": pid,
            "grace_ms": 500
        }),
        &cancel,
    )
    .await
    .expect("stop cat process");
    assert!(
        stopped.text_content().contains("terminated") || stopped.text_content().contains("exited"),
        "{}",
        stopped.text_content()
    );

    let listed = run_tool_through_pipeline(
        &registry,
        &pipeline,
        &next_ctx(),
        "list_processes",
        serde_json::json!({}),
        &cancel,
    )
    .await
    .expect("list processes");
    assert!(listed.text_content().contains(&pid));
    assert!(!listed.text_content().contains("| running |"));

    let net_err = run_tool_through_pipeline(
        &registry,
        &pipeline,
        &next_ctx(),
        "web_fetch",
        serde_json::json!({
            "url": "https://docs.example.test/guide",
            "format": "markdown",
            "max_chars": null,
            "timeout_ms": null
        }),
        &cancel,
    )
    .await
    .expect_err("network denied guard rejects web_fetch");
    assert!(
        matches!(net_err, ToolError::Denied(ref msg) if msg.contains("network access is denied")),
        "unexpected error: {net_err:?}"
    );
    assert_eq!(web_transport.call_count(), 0);
}
