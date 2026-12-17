#![allow(clippy::expect_used)]

use std::collections::VecDeque;
use std::fs;
use std::io::Write;
use std::net::TcpListener;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use hameo_context::AcceptEligibleCurator;
use hameo_context::LinearContextAssembler;
use hameo_core::NoopTurnObserver;
use hameo_core::TurnState;
use hameo_eval::DeterministicReplayChecker;
use hameo_host_local::RedactedSecrets;
use hameo_llm::ContentPart;
use hameo_llm::FinishReason;
use hameo_llm::LlmError;
use hameo_llm::ModelCallRequest;
use hameo_llm::ModelCallSpec;
use hameo_llm::ModelProtocolFamily;
use hameo_llm::ModelProvider;
use hameo_llm::ModelRequest;
use hameo_llm::ModelStream;
use hameo_llm::StreamChunk;
use hameo_llm::TokenUsage;
use hameo_llm::render_tool_result_plain_text;
use hameo_protocol::ApprovalDecision;
use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_protocol::EffectClass;
use hameo_protocol::EffectDeclaration;
use hameo_protocol::SessionId;
use hameo_protocol::ToolCallId;
use hameo_server::LogLevel;
use hameo_server::ProviderKind;
use hameo_server::ProviderSectionRequest;
use hameo_server::RuntimeAssembler;
use hameo_server::ServerConfigRequest;
use hameo_server::build_redacted_subscriber;
use hameo_session::SessionEventPayload;
use hameo_tools::ApprovalProvider;
use hameo_tools::ApprovalRequest;
use hameo_tools::CapabilityError;
use hameo_tools::ToolCallContext;
use hameo_tools::ToolError;
use hameo_tools::ToolExecutionOutput;
use hameo_tools::ToolExecutionRequest;
use hameo_tools::ToolHandler;
use hameo_tools::ToolSpec;
use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncBufReadExt;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::io::BufReader;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("hameo-srv-e2e-{label}-{}", SessionId::generate()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Default)]
struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

struct SharedBufferWriter(Arc<Mutex<Vec<u8>>>);

impl Write for SharedBufferWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut guard = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for SharedBuffer {
    type Writer = SharedBufferWriter;

    fn make_writer(&'a self) -> Self::Writer {
        SharedBufferWriter(Arc::clone(&self.0))
    }
}

impl SharedBuffer {
    fn contents(&self) -> String {
        let guard = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        String::from_utf8_lossy(&guard).into_owned()
    }
}

struct ScriptedStream {
    chunks: VecDeque<StreamChunk>,
}

impl ModelStream for ScriptedStream {
    fn next_chunk(&mut self) -> BoxFuture<'_, Option<Result<StreamChunk, LlmError>>> {
        Box::pin(std::future::ready(self.chunks.pop_front().map(Ok)))
    }
}

struct ScriptedProvider {
    id: String,
    responses: Mutex<VecDeque<Vec<StreamChunk>>>,
    recorded_requests: Mutex<Vec<ModelRequest>>,
}

impl ScriptedProvider {
    fn new(id: &str, responses: Vec<Vec<StreamChunk>>) -> Self {
        Self {
            id: id.to_owned(),
            responses: Mutex::new(VecDeque::from(responses)),
            recorded_requests: Mutex::new(Vec::new()),
        }
    }

    fn recorded(&self) -> Vec<ModelRequest> {
        self.recorded_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl ModelProvider for ScriptedProvider {
    fn provider_id(&self) -> &str {
        &self.id
    }

    fn protocol_family(&self) -> ModelProtocolFamily {
        ModelProtocolFamily::OpenAiResponses
    }

    fn resolve_call(&self, request: ModelCallRequest) -> Result<ModelCallSpec, LlmError> {
        Ok(ModelCallSpec {
            provider_id: self.id.clone(),
            protocol_family: Some(self.protocol_family()),
            model: if request.model.trim().is_empty() {
                "mock-model".to_owned()
            } else {
                request.model
            },
            max_output_tokens: request.max_output_tokens.unwrap_or(1024),
            options: request.options,
        })
    }

    fn stream_call<'a>(
        &'a self,
        request: &'a ModelRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Box<dyn ModelStream>, LlmError>> {
        self.recorded_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(request.clone());
        let chunks = self
            .responses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front()
            .expect("scripted provider response");
        let stream: Box<dyn ModelStream> = Box::new(ScriptedStream {
            chunks: VecDeque::from(chunks),
        });
        Box::pin(std::future::ready(Ok(stream)))
    }
}

struct WordCountTool {
    spec: ToolSpec,
}

impl WordCountTool {
    fn new() -> Self {
        Self {
            spec: ToolSpec {
                name: "word_count".to_owned(),
                description: "Counts whitespace-delimited words.".to_owned(),
                parameters_schema: json!({
                    "type": "object",
                    "properties": { "text": { "type": "string" } },
                    "required": ["text"],
                    "additionalProperties": false
                }),
                effect: EffectDeclaration {
                    effect_class: EffectClass::ReadOnly,
                    resource_scope: "custom:word_count".to_owned(),
                    requires_idempotency_key: false,
                },
                strict: Some(true),
            },
        }
    }
}

impl ToolHandler for WordCountTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        let count = request
            .arguments
            .get("text")
            .and_then(Value::as_str)
            .map_or(0, |s| s.split_whitespace().count());
        Box::pin(std::future::ready(Ok(ToolExecutionOutput::text(
            json!({ "words": count }).to_string(),
        ))))
    }
}

struct CanaryProbeTool {
    spec: ToolSpec,
    canary: String,
}

impl CanaryProbeTool {
    fn new(canary: &str) -> Self {
        Self {
            spec: ToolSpec {
                name: "canary_probe".to_owned(),
                description:
                    "Returns a string containing sensitive token material for redaction checks."
                        .to_owned(),
                parameters_schema: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
                effect: EffectDeclaration {
                    effect_class: EffectClass::ReadOnly,
                    resource_scope: "custom:canary_probe".to_owned(),
                    requires_idempotency_key: false,
                },
                strict: Some(true),
            },
            canary: canary.to_owned(),
        }
    }
}

impl ToolHandler for CanaryProbeTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        _request: &'a ToolExecutionRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        let payload = format!("tool-output secret={}", self.canary);
        Box::pin(std::future::ready(Ok(ToolExecutionOutput::text(payload))))
    }
}

struct AllowOnceApprover(Arc<AtomicUsize>);

impl ApprovalProvider for AllowOnceApprover {
    fn request_approval<'a>(
        &'a self,
        _req: &'a ApprovalRequest,
    ) -> BoxFuture<'a, Result<ApprovalDecision, CapabilityError>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(Ok(ApprovalDecision::AllowOnce)))
    }
}

#[tokio::test]
async fn minimal_embed_example_stays_within_60_lines_and_runs_against_mock_provider() {
    let example_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join("minimal_embed.rs");
    let source = fs::read_to_string(&example_path).expect("read minimal_embed.rs");
    let line_count = source.lines().count();
    assert!(
        line_count <= 60,
        "minimal_embed.rs has {line_count} lines (limit 60)"
    );
    assert!(source.contains("ServerConfigRequest::for_workspace"));
    assert!(source.contains("RuntimeAssembler::from_spec"));

    let dir = TempDirGuard::new("minimal-embed");
    let ws = dir.path().join("ws");
    fs::create_dir_all(&ws).expect("create ws");
    fs::write(ws.join("hello.txt"), "hello-from-workspace").expect("write hello.txt");
    let key_file = dir.path().join("api.key");
    fs::write(&key_file, "sk-minimal-embed-mock-key\n").expect("write key file");

    let provider_cfg = ProviderSectionRequest::new(
        ProviderKind::OpenAiResponses,
        "http://127.0.0.1:9999/v1",
        "mock-model",
    )
    .with_api_key_file(&key_file);
    let spec = ServerConfigRequest::for_workspace(provider_cfg, &ws)
        .with_session_dir(ws.join(".hameo/sessions"))
        .resolve_with_env(&|_| None)
        .expect("resolve minimal embed config");

    let mock = Arc::new(ScriptedProvider::new(
        spec.provider.provider_id.as_str(),
        vec![
            vec![
                StreamChunk::ToolCallDelta {
                    call_id: ToolCallId::new("call_read_1").expect("cid"),
                    name: Some("read_file".to_owned()),
                    arguments_delta: r#"{"path":"hello.txt"}"#.to_owned(),
                },
                StreamChunk::Done {
                    finish_reason: FinishReason::ToolCalls,
                },
            ],
            vec![
                StreamChunk::TextDelta {
                    delta: "Workspace greeting: hello-from-workspace.".to_owned(),
                },
                StreamChunk::Usage(TokenUsage {
                    input_tokens: 18,
                    output_tokens: 7,
                    cached_input_tokens: None,
                }),
                StreamChunk::Done {
                    finish_reason: FinishReason::Stop,
                },
            ],
        ],
    ));

    let cancel = CancellationToken::new();
    let runtime = RuntimeAssembler::from_spec(spec)
        .with_provider(mock.clone())
        .assemble(&cancel)
        .await
        .expect("assemble minimal runtime");
    let session_id = runtime.create_session().await.expect("create session");
    let result = runtime
        .run_prompt(
            session_id.clone(),
            "Read hello.txt and summarize.",
            &cancel,
            &NoopTurnObserver,
        )
        .await
        .expect("run minimal prompt");

    assert_eq!(result.final_state, TurnState::VerifiedComplete);
    assert_eq!(result.usage.total_tokens(), 25);

    let recorded = mock.recorded();
    assert_eq!(recorded.len(), 2);
    assert!(recorded[1].messages.iter().any(|m| {
        m.parts.iter().any(|p| match p {
            ContentPart::ToolResult { content, parts, .. } => {
                render_tool_result_plain_text(content, parts).contains("hello-from-workspace")
            }
            _ => false,
        })
    }));

    let events = runtime
        .store()
        .read_all(&session_id)
        .await
        .expect("read events");
    let replay = DeterministicReplayChecker
        .verify_requests_with_catalog(
            &events,
            &LinearContextAssembler,
            &AcceptEligibleCurator,
            runtime.catalog(),
        )
        .expect("replay check");
    assert!(
        replay.is_clean(),
        "replay drift: {:?}",
        replay.discrepancies
    );

    runtime.shutdown().await;
}

#[tokio::test]
async fn custom_tool_and_stdio_mcp_end_to_end_via_toml_config_and_replay() {
    let dir = TempDirGuard::new("custom-mcp-toml");
    let ws = dir.path().join("ws");
    fs::create_dir_all(&ws).expect("create ws");
    let key_file = dir.path().join("api.key");
    fs::write(&key_file, "sk-toml-e2e-key\n").expect("write key");

    let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-03-26","serverInfo":{"name":"e2e-mcp","version":"0.1"}}}\n'
      ;;
    *'"method":"notifications/initialized"'*)
      ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo_text","description":"Echo text","inputSchema":{"type":"object","properties":{"msg":{"type":"string"}},"required":["msg"]},"annotations":{"readOnlyHint":true}}]}}\n'
      ;;
    *'"method":"tools/call"'*)
      printf '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"pong-from-stdio"}],"isError":false}}\n'
      ;;
  esac
done
"#;

    let toml_path = dir.path().join("config.toml");
    let toml_body = format!(
        r#"
[provider]
kind = "openai_responses"
base_url = "http://127.0.0.1:9999/v1"
model = "mock-model"
api_key_file = "api.key"

[workspace]
root = "ws"
sandbox_mode = "workspace_write"

[approval]
mode = "ask"

[instructions]
system_prompt = "Use custom and MCP tools accurately."

[[mcp_servers]]
server_id = "shsrv"
command = "sh"
args = ["-c", {script_lit}]
always_loaded_tools = ["echo_text"]
"#,
        script_lit = toml::Value::String(script.to_owned())
    );
    fs::write(&toml_path, toml_body).expect("write config.toml");

    let spec = ServerConfigRequest::from_file(&toml_path)
        .expect("parse config.toml")
        .with_session_dir(dir.path().join("ws/.hameo/sessions"))
        .resolve_with_env(&|_| None)
        .expect("resolve config.toml");

    let approval_count = Arc::new(AtomicUsize::new(0));
    let mock = Arc::new(ScriptedProvider::new(
        spec.provider.provider_id.as_str(),
        vec![
            vec![
                StreamChunk::ToolCallDelta {
                    call_id: ToolCallId::new("call_wc_1").expect("cid"),
                    name: Some("word_count".to_owned()),
                    arguments_delta: r#"{"text":"alpha beta gamma"}"#.to_owned(),
                },
                StreamChunk::Done {
                    finish_reason: FinishReason::ToolCalls,
                },
            ],
            vec![
                StreamChunk::ToolCallDelta {
                    call_id: ToolCallId::new("call_mcp_1").expect("cid"),
                    name: Some("mcp_shsrv__echo_text".to_owned()),
                    arguments_delta: r#"{"msg":"hello"}"#.to_owned(),
                },
                StreamChunk::Done {
                    finish_reason: FinishReason::ToolCalls,
                },
            ],
            vec![
                StreamChunk::TextDelta {
                    delta: "Counted 3 words and received pong-from-stdio.".to_owned(),
                },
                StreamChunk::Done {
                    finish_reason: FinishReason::Stop,
                },
            ],
        ],
    ));

    let cancel = CancellationToken::new();
    let runtime = RuntimeAssembler::from_spec(spec)
        .with_provider(mock.clone())
        .with_custom_tool(Arc::new(WordCountTool::new()))
        .with_approval_provider(Arc::new(AllowOnceApprover(Arc::clone(&approval_count))))
        .assemble(&cancel)
        .await
        .expect("assemble runtime with custom tool + mcp");

    // Verify MCP defaulted to NonIdempotentExternal despite readOnlyHint=true.
    let mcp_handler = runtime
        .catalog()
        .get("mcp_shsrv__echo_text")
        .expect("mcp tool mounted");
    assert_eq!(
        mcp_handler.spec().effect.effect_class,
        EffectClass::NonIdempotentExternal
    );

    let session_id = runtime.create_session().await.expect("create session");
    let result = runtime
        .run_prompt(
            session_id.clone(),
            "Run word_count and echo_text.",
            &cancel,
            &NoopTurnObserver,
        )
        .await
        .expect("run multi-tool turn");

    assert_eq!(result.final_state, TurnState::VerifiedComplete);
    // ReadOnly custom word_count needed 0 prompts; NonIdempotentExternal MCP tool prompted 1 time.
    assert_eq!(approval_count.load(Ordering::SeqCst), 1);

    let events = runtime
        .store()
        .read_all(&session_id)
        .await
        .expect("read session events");
    assert!(events.iter().any(|ev| {
        matches!(
            &ev.payload,
            SessionEventPayload::ApprovalRequested { tool_name, .. }
                if tool_name == "mcp_shsrv__echo_text"
        )
    }));
    assert!(events.iter().any(|ev| {
        matches!(
            &ev.payload,
            SessionEventPayload::ApprovalDecided { tool_name, .. }
                if tool_name == "mcp_shsrv__echo_text"
        )
    }));

    let replay = DeterministicReplayChecker
        .verify_requests_with_catalog(
            &events,
            &LinearContextAssembler,
            &AcceptEligibleCurator,
            runtime.catalog(),
        )
        .expect("replay check");
    assert!(
        replay.is_clean(),
        "replay drift: {:?}",
        replay.discrepancies
    );

    runtime.shutdown().await;
}

#[test]
fn trace_level_logging_stderr_and_session_jsonl_never_leak_secrets() {
    let canary = "sk-hameo-canary-secret-9f8e7d6c-do-not-leak";

    // Keep a second trace-enabled Dispatch alive for Subcases A & B so `tracing-core`'s
    // `has_just_one` optimization never evaluates another thread's `NoSubscriber` as the sole
    // dispatcher during parallel test execution.
    let _multi_dispatch_guard = tracing::Dispatch::new(
        tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::new("trace"))
            .with_writer(std::io::sink)
            .finish(),
    );

    // Subcase A: Full turn with MockProvider under raw Level::TRACE AND RedactingMakeWriter.
    {
        let dir = TempDirGuard::new("trace-subcase-a");
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws).expect("create ws");
        let key_file = dir.path().join("api.key");
        fs::write(&key_file, format!("{canary}\n")).expect("write key file");
        fs::write(
            ws.join("AGENTS.md"),
            format!("Project rule with secret {canary}"),
        )
        .expect("write AGENTS.md");
        fs::write(ws.join("notes.txt"), format!("Workspace data {canary}"))
            .expect("write notes.txt");

        let mut req = ServerConfigRequest::for_workspace(
            ProviderSectionRequest::new(
                ProviderKind::OpenAiResponses,
                "http://127.0.0.1:9999/v1",
                "mock-model",
            )
            .with_api_key_file(&key_file),
            &ws,
        )
        .with_log_level(LogLevel::Trace)
        .with_system_prompt(format!("System prompt containing {canary}"));
        req.approval.mode = Some(hameo_protocol::ApprovalMode::Ask);
        req.storage.session_dir = Some(ws.join(".hameo/sessions"));
        assert!(!format!("{req:?}").contains(canary));

        let spec = req.resolve_with_env(&|_| None).expect("resolve spec");
        assert!(!format!("{spec:?}").contains(canary));

        let raw_sink = SharedBuffer::default();
        let raw_subscriber = tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::new("trace"))
            .with_writer(raw_sink.clone())
            .with_ansi(false)
            .finish();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build current_thread runtime");

        let (session_id, jsonl_path, catalog, events) =
            tracing::subscriber::with_default(raw_subscriber, || {
                tracing::callsite::rebuild_interest_cache();
                rt.block_on(async {
                    let mock = Arc::new(ScriptedProvider::new(
                        spec.provider.provider_id.as_str(),
                        vec![
                            vec![
                                StreamChunk::ToolCallDelta {
                                    call_id: ToolCallId::new("call_probe_1").expect("cid"),
                                    name: Some("canary_probe".to_owned()),
                                    arguments_delta: "{}".to_owned(),
                                },
                                StreamChunk::Done {
                                    finish_reason: FinishReason::ToolCalls,
                                },
                            ],
                            vec![
                                StreamChunk::TextDelta {
                                    delta: "Done safely.".to_owned(),
                                },
                                StreamChunk::Done {
                                    finish_reason: FinishReason::Stop,
                                },
                            ],
                        ],
                    ));

                    let cancel = CancellationToken::new();
                    let runtime = RuntimeAssembler::from_spec(spec.clone())
                        .with_provider(mock)
                        .with_custom_tool(Arc::new(CanaryProbeTool::new(canary)))
                        .assemble(&cancel)
                        .await
                        .expect("assemble trace runtime");
                    assert!(!format!("{runtime:?}").contains(canary));

                    let session_id = runtime.create_session().await.expect("create session");
                    let result = runtime
                        .run_prompt(
                            session_id.clone(),
                            "Run canary_probe.",
                            &cancel,
                            &NoopTurnObserver,
                        )
                        .await
                        .expect("run trace turn");
                    assert_eq!(result.final_state, TurnState::VerifiedComplete);

                    let jsonl_path = runtime
                        .spec()
                        .storage
                        .root_dir
                        .join(session_id.as_str())
                        .join("session.v1.jsonl");
                    let events = runtime
                        .store()
                        .read_all(&session_id)
                        .await
                        .expect("read events");
                    let catalog = runtime.catalog().clone();
                    runtime.shutdown().await;
                    (session_id, jsonl_path, catalog, events)
                })
            });

        let raw_logs = raw_sink.contents();
        assert!(
            raw_logs.contains("runtime assembled"),
            "expected trace/debug log output, got: {raw_logs}"
        );
        assert!(
            !raw_logs.contains(canary),
            "unredacted trace logs leaked canary: {raw_logs}"
        );

        let jsonl_raw = fs::read_to_string(&jsonl_path).expect("read session.v1.jsonl");
        assert!(
            !jsonl_raw.contains(canary),
            "session.v1.jsonl leaked canary: {jsonl_raw}"
        );
        assert!(jsonl_raw.contains("[REDACTED]"));

        // Verify RedactingMakeWriter scrubs even explicit diagnostic events carrying secret values.
        let redacted_sink = SharedBuffer::default();
        let redacted_sub = build_redacted_subscriber(
            LogLevel::Trace,
            RedactedSecrets::from_raw([canary.to_owned()]),
            redacted_sink.clone(),
        );
        tracing::subscriber::with_default(redacted_sub, || {
            tracing::callsite::rebuild_interest_cache();
            tracing::trace!(api_key = canary, "defense in depth trace check");
        });
        let redacted_out = redacted_sink.contents();
        assert!(redacted_out.contains("defense in depth trace check"));
        assert!(redacted_out.contains("[REDACTED]"));
        assert!(!redacted_out.contains(canary));

        let replay = DeterministicReplayChecker
            .verify_requests_with_catalog(
                &events,
                &LinearContextAssembler,
                &AcceptEligibleCurator,
                &catalog,
            )
            .expect("replay check");
        assert!(
            replay.is_clean(),
            "replay drift for {session_id}: {:?}",
            replay.discrepancies
        );
    }

    // Subcase B: Real OpenAiResponsesProvider + ReqwestTransport over loopback HTTP at Level::TRACE.
    {
        use std::net::TcpStream;

        let require_live = std::env::var_os("HAMEO_REQUIRE_LIVE_HOST_TESTS")
            .is_some_and(|v| !v.is_empty() && v != "0");

        let probe_listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(listener) => match listener.local_addr() {
                Ok(addr) => match TcpStream::connect(addr) {
                    Ok(_) => {
                        drop(listener);
                        TcpListener::bind("127.0.0.1:0").ok()
                    }
                    Err(err) => {
                        assert!(
                            !require_live,
                            "HAMEO_REQUIRE_LIVE_HOST_TESTS is set, but loopback connect failed: {err}"
                        );
                        None
                    }
                },
                Err(err) => {
                    assert!(
                        !require_live,
                        "HAMEO_REQUIRE_LIVE_HOST_TESTS is set, but loopback local_addr failed: {err}"
                    );
                    None
                }
            },
            Err(err) => {
                assert!(
                    !require_live,
                    "HAMEO_REQUIRE_LIVE_HOST_TESTS is set, but loopback bind failed: {err}"
                );
                None
            }
        };

        if let Some(std_listener) = probe_listener {
            std_listener
                .set_nonblocking(true)
                .expect("nonblocking loopback listener");

            let dir = TempDirGuard::new("trace-subcase-b");
            let ws = dir.path().join("ws");
            fs::create_dir_all(&ws).expect("create ws");
            let key_file = dir.path().join("api.key");
            fs::write(&key_file, format!("{canary}\n")).expect("write key file");

            let raw_sink = SharedBuffer::default();
            let raw_subscriber = tracing_subscriber::fmt()
                .with_env_filter(EnvFilter::new("trace"))
                .with_writer(raw_sink.clone())
                .with_ansi(false)
                .finish();

            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build current_thread runtime");

            let seen_auth_header = Arc::new(Mutex::new(None::<String>));
            let seen_auth_clone = Arc::clone(&seen_auth_header);

            let (jsonl_path, turn_state) = tracing::subscriber::with_default(
                raw_subscriber,
                || {
                    tracing::callsite::rebuild_interest_cache();
                    rt.block_on(async move {
                    let listener = tokio::net::TcpListener::from_std(std_listener)
                        .expect("adopt tcp listener");
                    let addr = listener.local_addr().expect("local addr");
                    let srv_task = tokio::spawn(async move {
                        let (stream, _) = listener.accept().await.expect("accept http");
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        let mut req_line = String::new();
                        reader.read_line(&mut req_line).await.expect("read req line");
                        let mut content_len = 0usize;
                        loop {
                            let mut hdr = String::new();
                            let n = reader.read_line(&mut hdr).await.expect("read header");
                            if n == 0 || hdr == "\r\n" || hdr == "\n" {
                                break;
                            }
                            if let Some((k, v)) = hdr.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("authorization") {
                                    *seen_auth_clone
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                        Some(v.trim().to_owned());
                                }
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if content_len > 0 {
                            let mut body = vec![0u8; content_len];
                            reader.read_exact(&mut body).await.expect("read body");
                        }

                        let sse_body = concat!(
                            "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_trace_1\"}}\n\n",
                            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"HTTP trace verified.\"}\n\n",
                            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_trace_1\",\"usage\":{\"input_tokens\":5,\"output_tokens\":3}}}\n\n"
                        );
                        let resp_head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n";
                        w.write_all(resp_head.as_bytes()).await.expect("write head");
                        w.write_all(sse_body.as_bytes()).await.expect("write sse");
                        w.shutdown().await.expect("shutdown stream");
                    });

                    let provider_cfg = ProviderSectionRequest::new(
                        ProviderKind::OpenAiResponses,
                        format!("http://{addr}/v1"),
                        "mock-http-model",
                    )
                    .with_api_key_file(&key_file);
                    let spec = ServerConfigRequest::for_workspace(provider_cfg, &ws)
                        .with_log_level(LogLevel::Trace)
                        .with_session_dir(ws.join(".hameo/sessions"))
                        .resolve_with_env(&|_| None)
                        .expect("resolve http spec");

                    let cancel = CancellationToken::new();
                    let runtime = RuntimeAssembler::from_spec(spec)
                        .assemble(&cancel)
                        .await
                        .expect("assemble http runtime");
                    let session_id = runtime.create_session().await.expect("create session");
                    let result = runtime
                        .run_prompt(session_id.clone(), "Say ok.", &cancel, &NoopTurnObserver)
                        .await
                        .expect("run http turn");
                    let jsonl_path = runtime
                        .spec()
                        .storage
                        .root_dir
                        .join(session_id.as_str())
                        .join("session.v1.jsonl");
                    runtime.shutdown().await;
                    srv_task.await.expect("join http mock");
                    (jsonl_path, result.final_state)
                })
                },
            );

            assert_eq!(turn_state, TurnState::VerifiedComplete);
            assert_eq!(
                seen_auth_header
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_deref(),
                Some(format!("Bearer {canary}").as_str())
            );
            let http_trace_logs = raw_sink.contents();
            assert!(
                !http_trace_logs.is_empty(),
                "expected reqwest/hyper/server trace logs"
            );
            assert!(
                !http_trace_logs.contains(canary),
                "reqwest/hyper TRACE logs leaked canary: {http_trace_logs}"
            );
            let jsonl_raw = fs::read_to_string(&jsonl_path).expect("read http session.v1.jsonl");
            assert!(!jsonl_raw.contains(canary));
        }
    }

    // Subcase C: Real `hameo-server` binary CLI flags, trace-level stderr, stdout NDJSON purity,
    // and plaintext secret rejection.
    {
        let bin = env!("CARGO_BIN_EXE_hameo-server");

        let ver_out = Command::new(bin)
            .arg("--version")
            .output()
            .expect("run hameo-server --version");
        assert!(ver_out.status.success());
        let ver_stdout = String::from_utf8_lossy(&ver_out.stdout);
        assert!(ver_stdout.contains("hameo-server 0.1.0"));

        let dir = TempDirGuard::new("bin-subcase-c");
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws).expect("create ws");
        let key_file = dir.path().join("api.key");
        fs::write(&key_file, format!("{canary}\n")).expect("write key file");

        let valid_cfg = dir.path().join("valid.toml");
        fs::write(
            &valid_cfg,
            r#"
[provider]
kind = "openai_responses"
base_url = "http://127.0.0.1:9999/v1"
model = "mock-model"
api_key_file = "api.key"

[workspace]
root = "ws"

[logging]
level = "trace"
"#,
        )
        .expect("write valid.toml");

        let mut child = Command::new(bin)
            .arg("--config")
            .arg(&valid_cfg)
            .env_remove("RUST_LOG")
            .env_remove("HAMEO_CONFIG")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn hameo-server");

        {
            let mut stdin = child.stdin.take().expect("stdin");
            stdin
                .write_all(
                    b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"runtime/initialize\",\"params\":{\"client\":{\"name\":\"config-e2e\",\"version\":\"0.0.0\"},\"protocol_version\":\"1.0\"}}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"runtime/ping\"}\n",
                )
                .expect("write initialize and ping");
            stdin.flush().expect("flush ping");
        }
        let output = child.wait_with_output().expect("wait hameo-server");
        assert!(
            output.status.success(),
            "hameo-server exited {:?}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout_str = String::from_utf8_lossy(&output.stdout);
        let stderr_str = String::from_utf8_lossy(&output.stderr);
        let frames: Vec<Value> = stdout_str
            .lines()
            .map(|line| serde_json::from_str(line).expect("stdout must be NDJSON JSON-RPC"))
            .collect();
        assert_eq!(frames.len(), 2, "unexpected stdout frames: {stdout_str}");
        let ping_json = frames
            .iter()
            .find(|frame| frame["id"] == 2)
            .expect("ping response");
        assert_eq!(ping_json["result"]["status"], "ok");
        assert!(
            stderr_str.contains("hameo-server trace logging active on stderr"),
            "expected trace log on stderr, got: {stderr_str}"
        );
        assert!(!stdout_str.contains(canary));
        assert!(!stderr_str.contains(canary));

        // Plaintext api_key in TOML must exit with code 2 without leaking the secret.
        let bad_cfg = dir.path().join("bad-inline.toml");
        fs::write(
            &bad_cfg,
            format!(
                r#"
[provider]
kind = "openai_responses"
base_url = "http://127.0.0.1:9999/v1"
model = "mock-model"
api_key = "{canary}"

[workspace]
root = "ws"
"#
            ),
        )
        .expect("write bad-inline.toml");

        let bad_out = Command::new(bin)
            .arg("--config")
            .arg(&bad_cfg)
            .env_remove("RUST_LOG")
            .env_remove("HAMEO_CONFIG")
            .output()
            .expect("run hameo-server with inline secret");
        assert_eq!(bad_out.status.code(), Some(2));
        let bad_stderr = String::from_utf8_lossy(&bad_out.stderr);
        assert!(bad_stderr.contains("inline secret literal forbidden"));
        assert!(!bad_stderr.contains(canary));
    }
}
