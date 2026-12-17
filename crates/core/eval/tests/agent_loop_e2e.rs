#![allow(clippy::expect_used)]

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::task::Wake;
use std::task::Waker;
use std::thread;

use hameo_context::AcceptEligibleCurator;
use hameo_context::ContextAssembler;
use hameo_context::ContextError;
use hameo_context::ContextItemSource;
use hameo_context::LinearContextAssembler;
use hameo_core::AgentRuntimeBuilder;
use hameo_core::ApprovalMode;
use hameo_core::ContextBudgetRequest;
use hameo_core::EngineError;
use hameo_core::InstructionLoadContext;
use hameo_core::InstructionProvider;
use hameo_core::InstructionSourceKind;
use hameo_core::LoadedInstruction;
use hameo_core::NoopTurnObserver;
use hameo_core::RetryPolicyRequest;
use hameo_core::RuntimeConfigRequest;
use hameo_core::SleepOutcome;
use hameo_core::Sleeper;
use hameo_core::StaticInstructionProvider;
use hameo_core::SteerInbox;
use hameo_core::StepCallPolicy;
use hameo_core::StepPolicyContext;
use hameo_core::StructuredOutputVerifier;
use hameo_core::TurnExecutionOptions;
use hameo_core::TurnObserver;
use hameo_core::TurnProjection;
use hameo_core::TurnRunRequest;
use hameo_core::TurnState;
use hameo_core::TurnStateTransition;
use hameo_core::TurnTerminal;
use hameo_eval::DeterministicReplayChecker;
use hameo_llm::ContentPart;
use hameo_llm::EvidenceRef;
use hameo_llm::FinishReason;
use hameo_llm::JsonSchemaOutputSpec;
use hameo_llm::LlmError;
use hameo_llm::Message;
use hameo_llm::ModelCallRequest;
use hameo_llm::ModelCallSpec;
use hameo_llm::ModelProtocolFamily;
use hameo_llm::ModelProvider;
use hameo_llm::ModelRequest;
use hameo_llm::ModelStream;
use hameo_llm::OutputFormat;
use hameo_llm::ReasoningConfig;
use hameo_llm::ReasoningEffort;
use hameo_llm::Role;
use hameo_llm::StreamChunk;
use hameo_llm::TokenUsage;
use hameo_llm::ToolResultPart;
use hameo_llm::VecModelStream;
use hameo_llm::normalize_strict_json_schema;
use hameo_protocol::ApprovalDecisionSource;
use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_protocol::EffectClass;
use hameo_protocol::EffectDeclaration;
use hameo_protocol::EffectState;
use hameo_protocol::ErrorCode;
use hameo_protocol::FailureKind;
use hameo_protocol::MonotonicClock;
use hameo_protocol::ReconcileOutcome;
use hameo_protocol::SessionId;
use hameo_protocol::StepId;
use hameo_protocol::ToolCallId;
use hameo_protocol::TurnId;
use hameo_protocol::VerificationVerdict;
use hameo_session::InMemorySessionStore;
use hameo_session::SessionErrorInfo;
use hameo_session::SessionEventEnvelope;
use hameo_session::SessionEventPayload;
use hameo_session::SessionStore;
use hameo_session::SessionSummaryProjection;
use hameo_session::SessionTurnTerminal;
use hameo_session::UserInputSource;
use hameo_session::VisibilityScope;
use hameo_session::project_events;
use hameo_tools::ActivatedToolsProjection;
use hameo_tools::ApprovalDecision;
use hameo_tools::ApprovalGrantStore;
use hameo_tools::ApprovalProvider;
use hameo_tools::ApprovalRequest;
use hameo_tools::CapabilityError;
use hameo_tools::EffectLedgerProjection;
use hameo_tools::GuardDecision;
use hameo_tools::MonotonicGuard;
use hameo_tools::PostExecuteHook;
use hameo_tools::PreExecuteDecision;
use hameo_tools::PreExecuteHook;
use hameo_tools::TOOL_SEARCH_NAME;
use hameo_tools::ToolCallContext;
use hameo_tools::ToolCatalog;
use hameo_tools::ToolError;
use hameo_tools::ToolExecutionOutput;
use hameo_tools::ToolExecutionRequest;
use hameo_tools::ToolHandler;
use hameo_tools::ToolPipeline;
use hameo_tools::ToolRegistrationOptions;
use hameo_tools::ToolRegistry;
use hameo_tools::ToolSpec;
use hameo_verify::EffectSettledVerifier;
use hameo_verify::VerificationContext;
use hameo_verify::VerificationFinding;
use hameo_verify::VerificationGate;
use hameo_verify::Verifier;
use hameo_verify::VerifyError;
use serde_json::json;

struct ThreadWaker(thread::Thread);
impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    let mut pinned = std::pin::pin!(future);
    let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        match pinned.as_mut().poll(&mut cx) {
            Poll::Ready(output) => return output,
            Poll::Pending => thread::park(),
        }
    }
}

enum ScriptedResponse {
    Chunks(Vec<Result<StreamChunk, LlmError>>),
    Fail(LlmError),
}

struct FakeModelProvider {
    scripted: Mutex<VecDeque<ScriptedResponse>>,
    recorded_requests: Mutex<Vec<ModelRequest>>,
}

impl FakeModelProvider {
    fn new(responses: Vec<ScriptedResponse>) -> Self {
        Self {
            scripted: Mutex::new(responses.into()),
            recorded_requests: Mutex::new(Vec::new()),
        }
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.recorded_requests
            .lock()
            .expect("requests lock")
            .clone()
    }
}

impl ModelProvider for FakeModelProvider {
    fn provider_id(&self) -> &str {
        "fake-provider"
    }

    fn protocol_family(&self) -> ModelProtocolFamily {
        ModelProtocolFamily::Custom("fake".to_owned())
    }

    fn resolve_call(&self, mut request: ModelCallRequest) -> Result<ModelCallSpec, LlmError> {
        request.options.validate_portable()?;
        if let Some(OutputFormat::JsonSchema(ref mut schema_spec)) = request.options.output_format
            && schema_spec.normalize_for_strict
        {
            schema_spec.schema = normalize_strict_json_schema(&schema_spec.schema)?;
        }
        Ok(ModelCallSpec {
            provider_id: self.provider_id().to_owned(),
            protocol_family: Some(self.protocol_family()),
            model: if request.model.is_empty() {
                "fake-model".to_owned()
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
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Box<dyn ModelStream>, LlmError>> {
        if cancel.is_cancelled() {
            return Box::pin(std::future::ready(Err(LlmError::Cancelled)));
        }
        self.recorded_requests
            .lock()
            .expect("record request")
            .push(request.clone());
        let next = self
            .scripted
            .lock()
            .expect("scripted lock")
            .pop_front()
            .unwrap_or(ScriptedResponse::Fail(LlmError::ProviderTransport(
                "no scripted response remaining".to_owned(),
            )));
        match next {
            ScriptedResponse::Chunks(chunks) => {
                let stream: Box<dyn ModelStream> = Box::new(VecModelStream::from_chunks(chunks));
                Box::pin(std::future::ready(Ok(stream)))
            }
            ScriptedResponse::Fail(err) => Box::pin(std::future::ready(Err(err))),
        }
    }
}

#[derive(Default)]
struct RecordingObserver {
    chunks: Mutex<Vec<StreamChunk>>,
    transitions: Mutex<Vec<TurnStateTransition>>,
    persisted_events: Mutex<Vec<SessionEventEnvelope>>,
    invalidations: Mutex<Vec<(TurnId, StepId, u32, String)>>,
}

impl TurnObserver for RecordingObserver {
    fn on_stream_chunk(&self, _turn_id: &TurnId, _step_id: &StepId, chunk: &StreamChunk) {
        self.chunks.lock().expect("chunks lock").push(chunk.clone());
    }

    fn on_stream_invalidated(
        &self,
        turn_id: &TurnId,
        step_id: &StepId,
        attempt: u32,
        reason: &str,
    ) {
        self.invalidations
            .lock()
            .expect("invalidations lock")
            .push((turn_id.clone(), step_id.clone(), attempt, reason.to_owned()));
    }

    fn on_state_changed(&self, _turn_id: &TurnId, transition: &TurnStateTransition) {
        self.transitions
            .lock()
            .expect("transitions lock")
            .push(transition.clone());
    }

    fn on_event_persisted(&self, event: &SessionEventEnvelope) {
        self.persisted_events
            .lock()
            .expect("persisted events lock")
            .push(event.clone());
    }
}

fn default_call_req() -> ModelCallRequest {
    ModelCallRequest::for_provider("fake-provider", "fake-model").with_max_output_tokens(512)
}

fn verify_replay_and_projections(events: &[SessionEventEnvelope], turn_id: &TurnId) {
    let checker = DeterministicReplayChecker;
    let replay = checker
        .verify_requests(events, &LinearContextAssembler, &AcceptEligibleCurator)
        .expect("replay check");
    assert!(
        replay.is_clean(),
        "unexpected replay discrepancies: {:?}",
        replay.discrepancies
    );

    let projected_turn = project_events(events, TurnProjection::for_turn(turn_id.clone()))
        .expect("valid turn projection")
        .expect("turn present");
    let projected_effects =
        project_events(events, EffectLedgerProjection::for_turn(turn_id.clone()))
            .expect("valid effect ledger projection");
    assert!(projected_turn.steps_executed >= 1 || !projected_effects.is_empty());
}

#[test]
fn e2e_simple_qa_reaches_verified_complete_and_replays_cleanly() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");

    let provider = Arc::new(FakeModelProvider::new(vec![ScriptedResponse::Chunks(
        vec![
            Ok(StreamChunk::TextDelta {
                delta: "Hello ".to_owned(),
            }),
            Ok(StreamChunk::TextDelta {
                delta: "world!".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ],
    )]));

    let cfg = RuntimeConfigRequest::default().resolve().expect("config");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider)
        .with_clock(Arc::new(MonotonicClock::new(1000, 10)))
        .build();

    let observer = RecordingObserver::default();
    let res = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "say hi"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &observer,
    ))
    .expect("run simple qa");

    assert_eq!(res.final_state, TurnState::VerifiedComplete);
    assert_eq!(res.steps_executed, 1);
    assert_eq!(
        res.terminal,
        TurnTerminal::VerifiedComplete {
            message: Message::text(Role::Assistant, "Hello world!"),
        }
    );
    assert_eq!(observer.chunks.lock().expect("chunks").len(), 3);

    let states: Vec<(TurnState, TurnState)> = observer
        .transitions
        .lock()
        .expect("transitions")
        .iter()
        .map(|t| (t.from, t.to))
        .collect();
    assert_eq!(
        states,
        vec![
            (TurnState::Idle, TurnState::Running),
            (TurnState::Running, TurnState::Verifying),
            (TurnState::Verifying, TurnState::VerifiedComplete),
        ]
    );

    let events = block_on(store.read_all(&session_id)).expect("read events");
    verify_replay_and_projections(&events, &res.turn_id);
}

struct ReadTool {
    spec: ToolSpec,
}

impl ReadTool {
    fn new(name: &str) -> Self {
        Self {
            spec: ToolSpec {
                name: name.to_owned(),
                description: "reads a resource".to_owned(),
                parameters_schema: json!({"type": "object"}),
                effect: EffectDeclaration {
                    effect_class: EffectClass::ReadOnly,
                    resource_scope: "workspace:read".to_owned(),
                    requires_idempotency_key: false,
                },
                strict: None,
            },
        }
    }
}

impl ToolHandler for ReadTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        let content = format!("read:{}", request.arguments["path"]);
        Box::pin(std::future::ready(Ok(ToolExecutionOutput::text(content))))
    }
}

struct SuffixPostHook;
impl PostExecuteHook for SuffixPostHook {
    fn after_execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        _request: &'a ToolExecutionRequest,
        mut output: ToolExecutionOutput,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        for part in &mut output.parts {
            if let ToolResultPart::Text { text } = part {
                text.push_str("|sanitized");
            }
        }
        Box::pin(std::future::ready(Ok(output)))
    }
}

#[test]
fn e2e_multi_step_tool_execution_respects_wal_and_post_hooks() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");

    let call_id = ToolCallId::new("call-read-1").expect("call id");
    let provider = Arc::new(FakeModelProvider::new(vec![
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: call_id.clone(),
                name: Some("read_file".to_owned()),
                arguments_delta: "{\"path\":\"README.md\"}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "Done reading.".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
    ]));

    let mut tools = ToolRegistry::new();
    tools
        .register(Arc::new(ReadTool::new("read_file")))
        .expect("register read_file");

    let pipeline = ToolPipeline::new().with_post_hook(Arc::new(SuffixPostHook));
    let cfg = RuntimeConfigRequest::default().resolve().expect("config");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider.clone())
        .with_tools(tools)
        .with_tool_pipeline(pipeline)
        .with_clock(Arc::new(MonotonicClock::new(100, 1)))
        .build();

    let res = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "read README"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("run tool turn");

    assert_eq!(res.final_state, TurnState::VerifiedComplete);
    assert_eq!(res.steps_executed, 2);

    let reqs = provider.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(
        reqs[1].messages.last(),
        Some(&Message {
            role: Role::Tool,
            parts: vec![ContentPart::ToolResult {
                call_id,
                content: "read:\"README.md\"|sanitized".to_owned(),
                parts: Vec::new(),
                is_error: false,
            }],
        })
    );

    let events = block_on(store.read_all(&session_id)).expect("read events");
    let mut prepared_seq = None;
    let mut dispatched_seq = None;
    let mut settled_seq = None;
    for ev in &events {
        match &ev.payload {
            SessionEventPayload::EffectPrepared { .. } => prepared_seq = Some(ev.seq),
            SessionEventPayload::EffectTransitioned {
                state: EffectState::Dispatched,
                ..
            } => dispatched_seq = Some(ev.seq),
            SessionEventPayload::ToolSettled { .. } => settled_seq = Some(ev.seq),
            _ => {}
        }
    }
    assert!(prepared_seq < dispatched_seq);
    assert!(dispatched_seq < settled_seq);
    verify_replay_and_projections(&events, &res.turn_id);
}

struct AskWriteHook;
impl PreExecuteHook for AskWriteHook {
    fn before_execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        _request: &'a ToolExecutionRequest,
        _spec: &'a ToolSpec,
    ) -> BoxFuture<'a, Result<PreExecuteDecision, ToolError>> {
        Box::pin(std::future::ready(Ok(PreExecuteDecision::Ask {
            prompt: "confirm mutation".to_owned(),
        })))
    }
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

struct BlockGuard;
impl MonotonicGuard for BlockGuard {
    fn check(
        &self,
        _ctx: &ToolCallContext,
        _request: &ToolExecutionRequest,
        _spec: &ToolSpec,
    ) -> Result<GuardDecision, ToolError> {
        Ok(GuardDecision::Deny {
            reason: "secret monotonic block".to_owned(),
        })
    }
}

struct CountingWriteTool {
    spec: ToolSpec,
    executions: Arc<AtomicUsize>,
}

impl ToolHandler for CountingWriteTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        _request: &'a ToolExecutionRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        self.executions.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(Ok(ToolExecutionOutput::text("written"))))
    }
}

#[test]
fn e2e_fail_closed_approval_and_monotonic_guard_block_execution() {
    for with_approver_and_guard in [false, true] {
        let store = Arc::new(InMemorySessionStore::new());
        let session_id = SessionId::generate();
        block_on(store.create_session(&session_id)).expect("create session");

        let executions = Arc::new(AtomicUsize::new(0));
        let mut tools = ToolRegistry::new();
        tools
            .register(Arc::new(CountingWriteTool {
                spec: ToolSpec {
                    name: "write_file".to_owned(),
                    description: "writes a file".to_owned(),
                    parameters_schema: json!({"type": "object"}),
                    effect: EffectDeclaration {
                        effect_class: EffectClass::IdempotentWrite,
                        resource_scope: "workspace:write".to_owned(),
                        requires_idempotency_key: false,
                    },
                    strict: None,
                },
                executions: executions.clone(),
            }))
            .expect("register write_file");

        let mut pipeline = ToolPipeline::new().with_pre_hook(Arc::new(AskWriteHook));
        if with_approver_and_guard {
            pipeline = pipeline
                .with_approval_provider(Arc::new(AllowAllApprover))
                .with_guard(Arc::new(BlockGuard));
        }

        let call_id = ToolCallId::new("call-write").expect("call id");
        let provider = Arc::new(FakeModelProvider::new(vec![
            ScriptedResponse::Chunks(vec![
                Ok(StreamChunk::ToolCallDelta {
                    call_id,
                    name: Some("write_file".to_owned()),
                    arguments_delta: "{}".to_owned(),
                }),
                Ok(StreamChunk::Done {
                    finish_reason: FinishReason::ToolCalls,
                }),
            ]),
            ScriptedResponse::Chunks(vec![
                Ok(StreamChunk::TextDelta {
                    delta: "Understood, denied.".to_owned(),
                }),
                Ok(StreamChunk::Done {
                    finish_reason: FinishReason::Stop,
                }),
            ]),
        ]));

        let cfg = RuntimeConfigRequest::default().resolve().expect("config");
        let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider)
            .with_tools(tools)
            .with_tool_pipeline(pipeline)
            .build();

        let res = block_on(runtime.run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "write file"),
                model_call: default_call_req(),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        ))
        .expect("run guarded turn");

        assert_eq!(res.final_state, TurnState::VerifiedComplete);
        assert_eq!(executions.load(Ordering::SeqCst), 0);

        let events = block_on(store.read_all(&session_id)).expect("read events");
        let effects = project_events(
            &events,
            EffectLedgerProjection::for_turn(res.turn_id.clone()),
        )
        .expect("project effects");
        assert_eq!(effects.len(), 1);
        assert_eq!(effects[0].state(), EffectState::Cancelled);
        verify_replay_and_projections(&events, &res.turn_id);
    }
}

struct PaymentTool {
    spec: ToolSpec,
    executions: Arc<AtomicUsize>,
    reconcile_calls: Arc<AtomicUsize>,
    reconcile_outcome: Mutex<ReconcileOutcome>,
}

impl ToolHandler for PaymentTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        _request: &'a ToolExecutionRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        self.executions.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(Err(ToolError::UnknownOutcome(
            "gateway timeout".to_owned(),
        ))))
    }

    fn reconcile<'a>(
        &'a self,
        _call_id: &'a ToolCallId,
    ) -> BoxFuture<'a, Result<ReconcileOutcome, ToolError>> {
        self.reconcile_calls.fetch_add(1, Ordering::SeqCst);
        let outcome = self
            .reconcile_outcome
            .lock()
            .expect("reconcile outcome lock")
            .clone();
        Box::pin(std::future::ready(Ok(outcome)))
    }
}

#[test]
fn e2e_non_idempotent_unknown_outcome_pauses_blocks_resume_then_reconciles_and_completes() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");

    let pay_executions = Arc::new(AtomicUsize::new(0));
    let pay_reconciles = Arc::new(AtomicUsize::new(0));
    let followup_executions = Arc::new(AtomicUsize::new(0));

    let payment_tool = Arc::new(PaymentTool {
        spec: ToolSpec {
            name: "charge_card".to_owned(),
            description: "charges card once".to_owned(),
            parameters_schema: json!({"type": "object"}),
            effect: EffectDeclaration {
                effect_class: EffectClass::NonIdempotentExternal,
                resource_scope: "external:billing".to_owned(),
                requires_idempotency_key: true,
            },
            strict: None,
        },
        executions: pay_executions.clone(),
        reconcile_calls: pay_reconciles.clone(),
        reconcile_outcome: Mutex::new(ReconcileOutcome::RequiresManualReview {
            evidence: "ledger pending".to_owned(),
        }),
    });

    let followup_tool = Arc::new(CountingWriteTool {
        spec: ToolSpec {
            name: "followup_read".to_owned(),
            description: "followup step".to_owned(),
            parameters_schema: json!({"type": "object"}),
            effect: EffectDeclaration {
                effect_class: EffectClass::ReadOnly,
                resource_scope: "workspace:read".to_owned(),
                requires_idempotency_key: false,
            },
            strict: None,
        },
        executions: followup_executions.clone(),
    });

    let mut tools = ToolRegistry::new();
    tools.register(payment_tool).expect("register payment");
    tools.register(followup_tool).expect("register followup");

    let pay_call_id = ToolCallId::new("call-pay").expect("pay call id");
    let followup_call_id = ToolCallId::new("call-followup").expect("followup call id");
    let provider = Arc::new(FakeModelProvider::new(vec![
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: pay_call_id,
                name: Some("charge_card".to_owned()),
                arguments_delta: "{\"amount\":100}".to_owned(),
            }),
            Ok(StreamChunk::ToolCallDelta {
                call_id: followup_call_id,
                name: Some("followup_read".to_owned()),
                arguments_delta: "{}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "Payment confirmed via reconciliation.".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
    ]));

    let cfg = RuntimeConfigRequest::default().resolve().expect("config");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider)
        .with_tools(tools)
        .with_clock(Arc::new(MonotonicClock::new(2000, 5)))
        .build();

    let paused = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "charge 100"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("run paused turn");

    assert_eq!(paused.final_state, TurnState::AwaitingReconcile);
    assert_eq!(pay_executions.load(Ordering::SeqCst), 1);
    assert_eq!(followup_executions.load(Ordering::SeqCst), 0);

    let unsettled_ids = match &paused.terminal {
        TurnTerminal::AwaitingReconcile {
            unsettled_effect_ids,
        } => unsettled_effect_ids.clone(),
        other => panic!("expected AwaitingReconcile terminal, got {other:?}"),
    };
    assert_eq!(unsettled_ids.len(), 1);

    // Resume must fail closed before reconciliation settles the effect.
    let resume_blocked = block_on(runtime.resume_turn(
        &session_id,
        &paused.turn_id,
        default_call_req(),
        &CancellationToken::new(),
        &NoopTurnObserver,
    ));
    assert_eq!(
        resume_blocked,
        Err(EngineError::UnsettledEffectsBlockResume { count: 1 })
    );

    // Automated reconcile returns RequiresManualReview -> still unsettled and blocked.
    let report =
        block_on(runtime.reconcile_turn(&session_id, &paused.turn_id)).expect("reconcile turn");
    assert!(!report.all_settled);
    assert_eq!(pay_reconciles.load(Ordering::SeqCst), 1);
    assert_eq!(pay_executions.load(Ordering::SeqCst), 1);

    // Explicit manual settlement resolves UnknownOutcome -> Succeeded.
    let settled_state = block_on(runtime.resolve_effect_manually(
        &session_id,
        &paused.turn_id,
        &unsettled_ids[0],
        ReconcileOutcome::ConfirmedSucceeded {
            summary: "tx-999 confirmed on ledger".to_owned(),
        },
    ))
    .expect("resolve effect manually");
    assert_eq!(settled_state, EffectState::Succeeded);

    let resumed = block_on(runtime.resume_turn(
        &session_id,
        &paused.turn_id,
        default_call_req(),
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("resume turn after reconcile");

    assert_eq!(resumed.final_state, TurnState::VerifiedComplete);
    assert_eq!(
        resumed.terminal,
        TurnTerminal::VerifiedComplete {
            message: Message::text(Role::Assistant, "Payment confirmed via reconciliation."),
        }
    );
    // Crucial P0 invariant: non-idempotent effect execute() was NEVER replayed.
    assert_eq!(pay_executions.load(Ordering::SeqCst), 1);

    let events = block_on(store.read_all(&session_id)).expect("read events");
    verify_replay_and_projections(&events, &paused.turn_id);
}

struct ScriptedVerifier {
    calls: Arc<AtomicUsize>,
    fail_until_call: usize,
}

impl Verifier for ScriptedVerifier {
    fn verifier_id(&self) -> &str {
        "scripted_verifier"
    }

    fn verify(&self, _ctx: &VerificationContext<'_>) -> Result<VerificationFinding, VerifyError> {
        let idx = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if idx <= self.fail_until_call {
            Ok(VerificationFinding {
                verifier_id: self.verifier_id().to_owned(),
                verdict: VerificationVerdict::Failed,
                message: format!("attempt {idx} needs tests"),
                evidence: Some("missing test assertion".to_owned()),
            })
        } else {
            Ok(VerificationFinding {
                verifier_id: self.verifier_id().to_owned(),
                verdict: VerificationVerdict::Passed,
                message: "all checks green".to_owned(),
                evidence: None,
            })
        }
    }
}

#[test]
fn e2e_verifier_self_repair_and_exhaustion() {
    // Case 1: fails once, repairs on attempt 2 -> VerifiedComplete.
    {
        let store = Arc::new(InMemorySessionStore::new());
        let session_id = SessionId::generate();
        block_on(store.create_session(&session_id)).expect("create session");

        let provider = Arc::new(FakeModelProvider::new(vec![
            ScriptedResponse::Chunks(vec![
                Ok(StreamChunk::TextDelta {
                    delta: "initial draft".to_owned(),
                }),
                Ok(StreamChunk::Done {
                    finish_reason: FinishReason::Stop,
                }),
            ]),
            ScriptedResponse::Chunks(vec![
                Ok(StreamChunk::TextDelta {
                    delta: "fixed with tests".to_owned(),
                }),
                Ok(StreamChunk::Done {
                    finish_reason: FinishReason::Stop,
                }),
            ]),
        ]));

        let verify_calls = Arc::new(AtomicUsize::new(0));
        let mut gate = VerificationGate::new();
        gate.register(Box::new(EffectSettledVerifier));
        gate.register(Box::new(ScriptedVerifier {
            calls: verify_calls.clone(),
            fail_until_call: 1,
        }));

        let cfg = RuntimeConfigRequest {
            max_steps_per_turn: Some(8),
            max_verification_attempts: Some(2),
            ..RuntimeConfigRequest::default()
        }
        .resolve()
        .expect("config");

        let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider.clone())
            .with_verification_gate(gate)
            .build();

        let res = block_on(runtime.run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "implement feature"),
                model_call: default_call_req(),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        ))
        .expect("run repair turn");

        assert_eq!(res.final_state, TurnState::VerifiedComplete);
        assert_eq!(res.verification_attempts, 1);
        assert_eq!(verify_calls.load(Ordering::SeqCst), 2);
        let reqs = provider.requests();
        assert_eq!(reqs.len(), 2);
        assert!(matches!(
            reqs[1].messages.last().map(|m| m.role),
            Some(Role::Developer)
        ));

        let events = block_on(store.read_all(&session_id)).expect("read events");
        verify_replay_and_projections(&events, &res.turn_id);
    }

    // Case 2: always fails -> exhausts attempts and terminates in VerificationFailed.
    {
        let store = Arc::new(InMemorySessionStore::new());
        let session_id = SessionId::generate();
        block_on(store.create_session(&session_id)).expect("create session");

        let provider = Arc::new(FakeModelProvider::new(vec![
            ScriptedResponse::Chunks(vec![
                Ok(StreamChunk::TextDelta {
                    delta: "attempt 1".to_owned(),
                }),
                Ok(StreamChunk::Done {
                    finish_reason: FinishReason::Stop,
                }),
            ]),
            ScriptedResponse::Chunks(vec![
                Ok(StreamChunk::TextDelta {
                    delta: "attempt 2".to_owned(),
                }),
                Ok(StreamChunk::Done {
                    finish_reason: FinishReason::Stop,
                }),
            ]),
        ]));

        let verify_calls = Arc::new(AtomicUsize::new(0));
        let mut gate = VerificationGate::new();
        gate.register(Box::new(EffectSettledVerifier));
        gate.register(Box::new(ScriptedVerifier {
            calls: verify_calls.clone(),
            fail_until_call: 99,
        }));

        let cfg = RuntimeConfigRequest {
            max_steps_per_turn: Some(8),
            max_verification_attempts: Some(2),
            ..RuntimeConfigRequest::default()
        }
        .resolve()
        .expect("config");

        let runtime = AgentRuntimeBuilder::new(cfg, store, provider)
            .with_verification_gate(gate)
            .build();

        let res = block_on(runtime.run_turn(
            TurnRunRequest {
                session_id,
                turn_id: None,
                user_message: Message::text(Role::User, "implement feature"),
                model_call: default_call_req(),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        ))
        .expect("run exhausted turn");

        assert_eq!(res.final_state, TurnState::VerificationFailed);
        assert_eq!(res.verification_attempts, 2);
        assert_eq!(verify_calls.load(Ordering::SeqCst), 2);
        assert!(matches!(
            res.terminal,
            TurnTerminal::VerificationFailed { .. }
        ));
    }
}

#[test]
fn e2e_model_api_error_skips_verification_gate() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");

    let provider = Arc::new(FakeModelProvider::new(vec![ScriptedResponse::Fail(
        LlmError::rate_limited("HTTP 429: quota exceeded"),
    )]));

    let verify_calls = Arc::new(AtomicUsize::new(0));
    let mut gate = VerificationGate::new();
    gate.register(Box::new(EffectSettledVerifier));
    gate.register(Box::new(ScriptedVerifier {
        calls: verify_calls.clone(),
        fail_until_call: 0,
    }));

    let cfg = RuntimeConfigRequest::default().resolve().expect("config");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider)
        .with_verification_gate(gate)
        .build();

    let res = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "trigger rate limit"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("run api error turn");

    assert_eq!(res.final_state, TurnState::Failed);
    let TurnTerminal::Failed { reason } = &res.terminal else {
        panic!("expected TurnTerminal::Failed, got {:?}", res.terminal);
    };
    assert!(reason.contains("quota exceeded"), "reason: {reason}");
    assert_eq!(verify_calls.load(Ordering::SeqCst), 0);

    let events = block_on(store.read_all(&session_id)).expect("read events");
    verify_replay_and_projections(&events, &res.turn_id);
}

struct CancellingObserver {
    token: CancellationToken,
}

impl TurnObserver for CancellingObserver {
    fn on_stream_chunk(&self, _turn_id: &TurnId, _step_id: &StepId, _chunk: &StreamChunk) {
        self.token.cancel();
    }
}

struct CancellingTool {
    spec: ToolSpec,
    token: CancellationToken,
}

impl ToolHandler for CancellingTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        _request: &'a ToolExecutionRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        self.token.cancel();
        Box::pin(std::future::ready(Err(ToolError::Cancelled)))
    }
}

#[test]
fn e2e_cancellation_mid_stream_and_mid_tool_batch_settles_orphans() {
    // Mid-stream cancellation.
    {
        let store = Arc::new(InMemorySessionStore::new());
        let session_id = SessionId::generate();
        block_on(store.create_session(&session_id)).expect("create session");

        let provider = Arc::new(FakeModelProvider::new(vec![ScriptedResponse::Chunks(
            vec![
                Ok(StreamChunk::TextDelta {
                    delta: "chunk 1".to_owned(),
                }),
                Ok(StreamChunk::TextDelta {
                    delta: "chunk 2".to_owned(),
                }),
                Ok(StreamChunk::Done {
                    finish_reason: FinishReason::Stop,
                }),
            ],
        )]));

        let cfg = RuntimeConfigRequest::default().resolve().expect("config");
        let runtime = AgentRuntimeBuilder::new(cfg, store, provider).build();
        let token = CancellationToken::new();
        let observer = CancellingObserver {
            token: token.clone(),
        };

        let res = block_on(runtime.run_turn(
            TurnRunRequest {
                session_id,
                turn_id: None,
                user_message: Message::text(Role::User, "stream"),
                model_call: default_call_req(),
            },
            &token,
            &observer,
        ))
        .expect("run mid-stream cancel");

        assert_eq!(res.final_state, TurnState::Interrupted);
        assert!(matches!(res.terminal, TurnTerminal::Interrupted { .. }));
    }

    // Mid-tool-batch cancellation settles remaining orphan ToolCalls cleanly.
    {
        let store = Arc::new(InMemorySessionStore::new());
        let session_id = SessionId::generate();
        block_on(store.create_session(&session_id)).expect("create session");

        let token = CancellationToken::new();
        let mut tools = ToolRegistry::new();
        tools
            .register(Arc::new(CancellingTool {
                spec: ToolSpec {
                    name: "cancel_me".to_owned(),
                    description: "cancels".to_owned(),
                    parameters_schema: json!({"type": "object"}),
                    effect: EffectDeclaration {
                        effect_class: EffectClass::ReadOnly,
                        resource_scope: "test".to_owned(),
                        requires_idempotency_key: false,
                    },
                    strict: None,
                },
                token: token.clone(),
            }))
            .expect("register cancel_me");
        tools
            .register(Arc::new(ReadTool::new("second_tool")))
            .expect("register second_tool");

        let call1 = ToolCallId::new("c1").expect("c1");
        let call2 = ToolCallId::new("c2").expect("c2");
        let provider = Arc::new(FakeModelProvider::new(vec![ScriptedResponse::Chunks(
            vec![
                Ok(StreamChunk::ToolCallDelta {
                    call_id: call1,
                    name: Some("cancel_me".to_owned()),
                    arguments_delta: "{}".to_owned(),
                }),
                Ok(StreamChunk::ToolCallDelta {
                    call_id: call2,
                    name: Some("second_tool".to_owned()),
                    arguments_delta: "{}".to_owned(),
                }),
                Ok(StreamChunk::Done {
                    finish_reason: FinishReason::ToolCalls,
                }),
            ],
        )]));

        let cfg = RuntimeConfigRequest::default().resolve().expect("config");
        let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider)
            .with_tools(tools)
            .build();

        let res = block_on(runtime.run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "run two tools"),
                model_call: default_call_req(),
            },
            &token,
            &NoopTurnObserver,
        ))
        .expect("run mid-tool cancel");

        assert_eq!(res.final_state, TurnState::Interrupted);

        let events = block_on(store.read_all(&session_id)).expect("read events");
        let called_count = events
            .iter()
            .filter(|e| matches!(e.payload, SessionEventPayload::ToolCalled { .. }))
            .count();
        let settled_count = events
            .iter()
            .filter(|e| matches!(e.payload, SessionEventPayload::ToolSettled { .. }))
            .count();
        assert_eq!(called_count, 2);
        assert_eq!(settled_count, 2);
        verify_replay_and_projections(&events, &res.turn_id);
    }
}

#[test]
fn e2e_step_budget_exhaustion_terminates_cleanly() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");

    let mut tools = ToolRegistry::new();
    tools
        .register(Arc::new(ReadTool::new("read_file")))
        .expect("register read_file");

    let provider = Arc::new(FakeModelProvider::new(vec![
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: ToolCallId::new("loop-1").expect("c1"),
                name: Some("read_file".to_owned()),
                arguments_delta: "{\"path\":\"a\"}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: ToolCallId::new("loop-2").expect("c2"),
                name: Some("read_file".to_owned()),
                arguments_delta: "{\"path\":\"b\"}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
    ]));

    let cfg = RuntimeConfigRequest {
        max_steps_per_turn: Some(2),
        max_verification_attempts: Some(2),
        ..RuntimeConfigRequest::default()
    }
    .resolve()
    .expect("config");

    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider)
        .with_tools(tools)
        .build();

    let res = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "loop forever"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("run step budget turn");

    assert_eq!(res.final_state, TurnState::Failed);
    assert_eq!(
        res.terminal,
        TurnTerminal::MaxStepsReached { steps_executed: 2 }
    );

    let events = block_on(store.read_all(&session_id)).expect("read events");
    verify_replay_and_projections(&events, &res.turn_id);
}

struct ValidatingPathTool {
    spec: ToolSpec,
    executions: Arc<AtomicUsize>,
}

impl ToolHandler for ValidatingPathTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        self.executions.fetch_add(1, Ordering::SeqCst);
        let Some(path) = request.arguments.get("path").and_then(|v| v.as_str()) else {
            return Box::pin(std::future::ready(Err(ToolError::InvalidArguments(
                "missing required string field `path`".to_owned(),
            ))));
        };
        Box::pin(std::future::ready(Ok(ToolExecutionOutput::text(format!(
            "validated:{path}"
        )))))
    }
}

enum ScriptedToolBehavior {
    OkOutput(ToolExecutionOutput),
    Err(ToolError),
    CancelThenOk(ToolExecutionOutput),
}

struct ScriptedBehaviorTool {
    spec: ToolSpec,
    behavior: Mutex<VecDeque<ScriptedToolBehavior>>,
    executions: Arc<AtomicUsize>,
}

impl ToolHandler for ScriptedBehaviorTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        _request: &'a ToolExecutionRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        self.executions.fetch_add(1, Ordering::SeqCst);
        let next = self
            .behavior
            .lock()
            .expect("behavior lock")
            .pop_front()
            .unwrap_or(ScriptedToolBehavior::Err(ToolError::Execution(
                "no scripted tool behavior".to_owned(),
            )));
        match next {
            ScriptedToolBehavior::OkOutput(out) => Box::pin(std::future::ready(Ok(out))),
            ScriptedToolBehavior::Err(err) => Box::pin(std::future::ready(Err(err))),
            ScriptedToolBehavior::CancelThenOk(out) => {
                cancel.cancel();
                Box::pin(std::future::ready(Ok(out)))
            }
        }
    }
}

struct RejectingPostHook {
    target_tool: String,
}

impl PostExecuteHook for RejectingPostHook {
    fn after_execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        output: ToolExecutionOutput,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        let res = if request.tool_name == self.target_tool {
            Err(ToolError::Execution("post hook rejected output".to_owned()))
        } else {
            Ok(output)
        };
        Box::pin(std::future::ready(res))
    }
}

struct CancelOnLastChunkStream {
    chunks: VecDeque<Result<StreamChunk, LlmError>>,
    token: CancellationToken,
}

impl ModelStream for CancelOnLastChunkStream {
    fn next_chunk(&mut self) -> BoxFuture<'_, Option<Result<StreamChunk, LlmError>>> {
        let next = self.chunks.pop_front();
        if next.is_none() {
            self.token.cancel();
        }
        Box::pin(std::future::ready(next))
    }
}

struct LateStreamProvider {
    token: CancellationToken,
}

impl ModelProvider for LateStreamProvider {
    fn provider_id(&self) -> &str {
        "late-stream-provider"
    }

    fn protocol_family(&self) -> ModelProtocolFamily {
        ModelProtocolFamily::Custom("late".to_owned())
    }

    fn resolve_call(&self, request: ModelCallRequest) -> Result<ModelCallSpec, LlmError> {
        request.options.validate_portable()?;
        Ok(ModelCallSpec {
            provider_id: self.provider_id().to_owned(),
            protocol_family: Some(self.protocol_family()),
            model: request.model,
            max_output_tokens: request.max_output_tokens.unwrap_or(512),
            options: request.options,
        })
    }

    fn stream_call<'a>(
        &'a self,
        _request: &'a ModelRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Box<dyn ModelStream>, LlmError>> {
        let stream: Box<dyn ModelStream> = Box::new(CancelOnLastChunkStream {
            chunks: vec![
                Ok(StreamChunk::TextDelta {
                    delta: "late text".to_owned(),
                }),
                Ok(StreamChunk::Done {
                    finish_reason: FinishReason::Stop,
                }),
            ]
            .into(),
            token: self.token.clone(),
        });
        Box::pin(std::future::ready(Ok(stream)))
    }
}

#[test]
fn e2e_chained_multi_step_and_multi_tool_calls_complete_cleanly() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");

    let mut tools = ToolRegistry::new();
    tools
        .register(Arc::new(ReadTool::new("read_file")))
        .expect("register read_file");
    let note_executions = Arc::new(AtomicUsize::new(0));
    tools
        .register(Arc::new(CountingWriteTool {
            spec: ToolSpec {
                name: "write_note".to_owned(),
                description: "writes a note".to_owned(),
                parameters_schema: json!({"type": "object"}),
                effect: EffectDeclaration {
                    effect_class: EffectClass::IdempotentWrite,
                    resource_scope: "workspace:notes".to_owned(),
                    requires_idempotency_key: true,
                },
                strict: None,
            },
            executions: note_executions.clone(),
        }))
        .expect("register write_note");

    let c1 = ToolCallId::new("chain-1").expect("c1");
    let c2 = ToolCallId::new("chain-2").expect("c2");
    let c3 = ToolCallId::new("chain-3").expect("c3");
    let provider = Arc::new(FakeModelProvider::new(vec![
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: c1,
                name: Some("read_file".to_owned()),
                arguments_delta: "{\"path\":\"a.txt\"}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: c2.clone(),
                name: Some("read_file".to_owned()),
                arguments_delta: "{\"path\":\"b.txt\"}".to_owned(),
            }),
            Ok(StreamChunk::ToolCallDelta {
                call_id: c3.clone(),
                name: Some("write_note".to_owned()),
                arguments_delta: "{\"path\":\"summary.txt\"}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "All chained tools completed.".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
    ]));

    let cfg = RuntimeConfigRequest::default().resolve().expect("config");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider.clone())
        .with_tools(tools)
        .with_clock(Arc::new(MonotonicClock::new(100, 1)))
        .build();

    let res = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "read a, read b, write summary"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("run chained tool turn");

    assert_eq!(res.final_state, TurnState::VerifiedComplete);
    assert_eq!(res.steps_executed, 3);
    assert_eq!(note_executions.load(Ordering::SeqCst), 1);

    let reqs = provider.requests();
    assert_eq!(reqs.len(), 3);
    let last_two = &reqs[2].messages[reqs[2].messages.len() - 2..];
    assert_eq!(
        last_two,
        &[
            Message {
                role: Role::Tool,
                parts: vec![ContentPart::ToolResult {
                    call_id: c2,
                    content: "read:\"b.txt\"".to_owned(),
                    parts: Vec::new(),
                    is_error: false,
                }],
            },
            Message {
                role: Role::Tool,
                parts: vec![ContentPart::ToolResult {
                    call_id: c3,
                    content: "written".to_owned(),
                    parts: Vec::new(),
                    is_error: false,
                }],
            },
        ]
    );

    let events = block_on(store.read_all(&session_id)).expect("read events");
    let effects = project_events(
        &events,
        EffectLedgerProjection::for_turn(res.turn_id.clone()),
    )
    .expect("project effects");
    assert_eq!(effects.len(), 3);
    assert!(effects.iter().all(|e| e.state() == EffectState::Succeeded));
    verify_replay_and_projections(&events, &res.turn_id);
}

#[test]
fn e2e_unknown_tool_returns_error_result_and_model_recovers() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");

    let missing_call = ToolCallId::new("call-missing").expect("call id");
    let provider = Arc::new(FakeModelProvider::new(vec![
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: missing_call.clone(),
                name: Some("missing_tool".to_owned()),
                arguments_delta: "{}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "Recovered after unknown tool.".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
    ]));

    let cfg = RuntimeConfigRequest::default().resolve().expect("config");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider.clone()).build();

    let res = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "call missing tool"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("run unknown tool turn");

    assert_eq!(res.final_state, TurnState::VerifiedComplete);
    assert_eq!(res.steps_executed, 2);

    let reqs = provider.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(
        reqs[1].messages.last(),
        Some(&Message {
            role: Role::Tool,
            parts: vec![ContentPart::ToolResult {
                call_id: missing_call,
                content: "unknown tool `missing_tool`".to_owned(),
                parts: Vec::new(),
                is_error: true,
            }],
        })
    );

    let events = block_on(store.read_all(&session_id)).expect("read events");
    let effects = project_events(
        &events,
        EffectLedgerProjection::for_turn(res.turn_id.clone()),
    )
    .expect("project effects");
    assert!(effects.is_empty());
    assert!(events.iter().any(|e| matches!(
        &e.payload,
        SessionEventPayload::AuditNote { category, .. } if category == "unknown_tool"
    )));
    verify_replay_and_projections(&events, &res.turn_id);
}

#[test]
fn e2e_invalid_tool_arguments_malformed_json_and_handler_validation() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");

    let executions = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools
        .register(Arc::new(ValidatingPathTool {
            spec: ToolSpec {
                name: "open_doc".to_owned(),
                description: "opens a document by path".to_owned(),
                parameters_schema: json!({"type": "object"}),
                effect: EffectDeclaration {
                    effect_class: EffectClass::ReadOnly,
                    resource_scope: "workspace:read".to_owned(),
                    requires_idempotency_key: false,
                },
                strict: None,
            },
            executions: executions.clone(),
        }))
        .expect("register open_doc");

    let c_bad_json = ToolCallId::new("call-bad-json").expect("bad json");
    let c_bad_field = ToolCallId::new("call-bad-field").expect("bad field");
    let c_good = ToolCallId::new("call-good").expect("good");

    let provider = Arc::new(FakeModelProvider::new(vec![
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: c_bad_json.clone(),
                name: Some("open_doc".to_owned()),
                arguments_delta: "{bad json".to_owned(),
            }),
            Ok(StreamChunk::ToolCallDelta {
                call_id: c_bad_field.clone(),
                name: Some("open_doc".to_owned()),
                arguments_delta: "{\"wrong\":1}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: c_good,
                name: Some("open_doc".to_owned()),
                arguments_delta: "{\"path\":\"good.txt\"}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "Opened good.txt after fixing args.".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
    ]));

    let cfg = RuntimeConfigRequest::default().resolve().expect("config");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider.clone())
        .with_tools(tools)
        .build();

    let res = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "open doc"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("run invalid args turn");

    assert_eq!(res.final_state, TurnState::VerifiedComplete);
    assert_eq!(res.steps_executed, 3);
    // Malformed JSON call never reached execute(); only bad-field and good call executed.
    assert_eq!(executions.load(Ordering::SeqCst), 2);

    let reqs = provider.requests();
    assert!(matches!(
        &reqs[1].messages[reqs[1].messages.len() - 2].parts[0],
        ContentPart::ToolResult { call_id, is_error: true, .. } if call_id == &c_bad_json
    ));
    assert!(matches!(
        &reqs[1].messages[reqs[1].messages.len() - 1].parts[0],
        ContentPart::ToolResult { call_id, is_error: true, .. } if call_id == &c_bad_field
    ));

    let events = block_on(store.read_all(&session_id)).expect("read events");
    let effects = project_events(
        &events,
        EffectLedgerProjection::for_turn(res.turn_id.clone()),
    )
    .expect("project effects");
    assert_eq!(effects.len(), 2);
    assert_eq!(effects[0].state(), EffectState::Failed);
    assert_eq!(effects[1].state(), EffectState::Succeeded);
    verify_replay_and_projections(&events, &res.turn_id);
}

#[test]
fn e2e_tool_execution_failures_and_post_hook_error_recover() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");

    let mut tools = ToolRegistry::new();
    let exec_err_tool = Arc::new(ScriptedBehaviorTool {
        spec: ToolSpec {
            name: "flaky_tool".to_owned(),
            description: "fails in multiple ways".to_owned(),
            parameters_schema: json!({"type": "object"}),
            effect: EffectDeclaration {
                effect_class: EffectClass::ReadOnly,
                resource_scope: "test".to_owned(),
                requires_idempotency_key: false,
            },
            strict: None,
        },
        behavior: Mutex::new(
            vec![
                ScriptedToolBehavior::Err(ToolError::Execution("io failure".to_owned())),
                ScriptedToolBehavior::OkOutput(ToolExecutionOutput::error("exit code 1")),
            ]
            .into(),
        ),
        executions: Arc::new(AtomicUsize::new(0)),
    });
    let post_hook_tool = Arc::new(ScriptedBehaviorTool {
        spec: ToolSpec {
            name: "post_hook_target".to_owned(),
            description: "rejected by post hook".to_owned(),
            parameters_schema: json!({"type": "object"}),
            effect: EffectDeclaration {
                effect_class: EffectClass::ReadOnly,
                resource_scope: "test".to_owned(),
                requires_idempotency_key: false,
            },
            strict: None,
        },
        behavior: Mutex::new(
            vec![ScriptedToolBehavior::OkOutput(ToolExecutionOutput::text(
                "raw",
            ))]
            .into(),
        ),
        executions: Arc::new(AtomicUsize::new(0)),
    });
    tools.register(exec_err_tool).expect("register flaky");
    tools
        .register(post_hook_tool)
        .expect("register post_hook_target");

    let pipeline = ToolPipeline::new().with_post_hook(Arc::new(RejectingPostHook {
        target_tool: "post_hook_target".to_owned(),
    }));

    let provider = Arc::new(FakeModelProvider::new(vec![
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: ToolCallId::new("fail-1").expect("f1"),
                name: Some("flaky_tool".to_owned()),
                arguments_delta: "{}".to_owned(),
            }),
            Ok(StreamChunk::ToolCallDelta {
                call_id: ToolCallId::new("fail-2").expect("f2"),
                name: Some("flaky_tool".to_owned()),
                arguments_delta: "{}".to_owned(),
            }),
            Ok(StreamChunk::ToolCallDelta {
                call_id: ToolCallId::new("fail-3").expect("f3"),
                name: Some("post_hook_target".to_owned()),
                arguments_delta: "{}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "Handled all tool failures.".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
    ]));

    let cfg = RuntimeConfigRequest::default().resolve().expect("config");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider.clone())
        .with_tools(tools)
        .with_tool_pipeline(pipeline)
        .build();

    let res = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "run failing tools"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("run failure turn");

    assert_eq!(res.final_state, TurnState::VerifiedComplete);
    let reqs = provider.requests();
    assert_eq!(reqs.len(), 2);
    let tail_results: Vec<bool> = reqs[1].messages[reqs[1].messages.len() - 3..]
        .iter()
        .map(|m| matches!(&m.parts[0], ContentPart::ToolResult { is_error: true, .. }))
        .collect();
    assert_eq!(tail_results, vec![true, true, true]);

    let events = block_on(store.read_all(&session_id)).expect("read events");
    let effects = project_events(
        &events,
        EffectLedgerProjection::for_turn(res.turn_id.clone()),
    )
    .expect("project effects");
    assert_eq!(effects.len(), 3);
    assert!(effects.iter().all(|e| e.state() == EffectState::Failed));
    verify_replay_and_projections(&events, &res.turn_id);
}

#[test]
fn e2e_non_idempotent_cancel_in_flight_enters_unknown_outcome() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");

    let mut tools = ToolRegistry::new();
    tools
        .register(Arc::new(ScriptedBehaviorTool {
            spec: ToolSpec {
                name: "wire_transfer".to_owned(),
                description: "non-idempotent external call".to_owned(),
                parameters_schema: json!({"type": "object"}),
                effect: EffectDeclaration {
                    effect_class: EffectClass::NonIdempotentExternal,
                    resource_scope: "external:bank".to_owned(),
                    requires_idempotency_key: true,
                },
                strict: None,
            },
            behavior: Mutex::new(vec![ScriptedToolBehavior::Err(ToolError::Cancelled)].into()),
            executions: Arc::new(AtomicUsize::new(0)),
        }))
        .expect("register wire_transfer");

    let provider = Arc::new(FakeModelProvider::new(vec![ScriptedResponse::Chunks(
        vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: ToolCallId::new("wire-1").expect("w1"),
                name: Some("wire_transfer".to_owned()),
                arguments_delta: "{}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ],
    )]));

    let cfg = RuntimeConfigRequest::default().resolve().expect("config");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider)
        .with_tools(tools)
        .build();

    let res = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "send wire"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("run in-flight cancel turn");

    assert_eq!(res.final_state, TurnState::AwaitingReconcile);
    assert!(matches!(
        res.terminal,
        TurnTerminal::AwaitingReconcile {
            ref unsettled_effect_ids
        } if unsettled_effect_ids.len() == 1
    ));

    let events = block_on(store.read_all(&session_id)).expect("read events");
    let effects = project_events(
        &events,
        EffectLedgerProjection::for_turn(res.turn_id.clone()),
    )
    .expect("project effects");
    assert_eq!(effects.len(), 1);
    assert_eq!(effects[0].state(), EffectState::UnknownOutcome);
    verify_replay_and_projections(&events, &res.turn_id);
}

#[test]
fn e2e_late_responses_stream_and_tool_are_safely_rejected() {
    // Subcase A: trailing chunk after Done fails closed and skips VerificationGate.
    {
        let store = Arc::new(InMemorySessionStore::new());
        let session_id = SessionId::generate();
        block_on(store.create_session(&session_id)).expect("create session");

        let provider = Arc::new(FakeModelProvider::new(vec![ScriptedResponse::Chunks(
            vec![
                Ok(StreamChunk::TextDelta {
                    delta: "ok".to_owned(),
                }),
                Ok(StreamChunk::Done {
                    finish_reason: FinishReason::Stop,
                }),
                Ok(StreamChunk::TextDelta {
                    delta: "late chunk after done".to_owned(),
                }),
            ],
        )]));

        let verify_calls = Arc::new(AtomicUsize::new(0));
        let mut gate = VerificationGate::new();
        gate.register(Box::new(EffectSettledVerifier));
        gate.register(Box::new(ScriptedVerifier {
            calls: verify_calls.clone(),
            fail_until_call: 0,
        }));

        let cfg = RuntimeConfigRequest::default().resolve().expect("config");
        let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider)
            .with_verification_gate(gate)
            .build();

        let res = block_on(runtime.run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "trailing chunk"),
                model_call: default_call_req(),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        ))
        .expect("run trailing chunk");

        assert_eq!(res.final_state, TurnState::Failed);
        assert_eq!(verify_calls.load(Ordering::SeqCst), 0);
        let events = block_on(store.read_all(&session_id)).expect("read events");
        assert!(
            !events
                .iter()
                .any(|e| matches!(e.payload, SessionEventPayload::AssistantOutput { .. }))
        );
        verify_replay_and_projections(&events, &res.turn_id);
    }

    // Subcase B: late model response arriving after cancel is dropped without persisting AssistantOutput.
    {
        let store = Arc::new(InMemorySessionStore::new());
        let session_id = SessionId::generate();
        block_on(store.create_session(&session_id)).expect("create session");

        let token = CancellationToken::new();
        let provider = Arc::new(LateStreamProvider {
            token: token.clone(),
        });
        let cfg = RuntimeConfigRequest::default().resolve().expect("config");
        let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider).build();

        let res = block_on(
            runtime.run_turn(
                TurnRunRequest {
                    session_id: session_id.clone(),
                    turn_id: None,
                    user_message: Message::text(Role::User, "late stream after cancel"),
                    model_call: ModelCallRequest::for_provider(
                        "late-stream-provider",
                        "late-model",
                    )
                    .with_max_output_tokens(128),
                },
                &token,
                &NoopTurnObserver,
            ),
        )
        .expect("run late stream cancel");

        assert_eq!(res.final_state, TurnState::Interrupted);
        let events = block_on(store.read_all(&session_id)).expect("read events");
        assert!(
            !events
                .iter()
                .any(|e| matches!(e.payload, SessionEventPayload::AssistantOutput { .. }))
        );
        assert!(events.iter().any(|e| matches!(
            &e.payload,
            SessionEventPayload::AuditNote { category, .. }
                if category == "late_model_response_ignored"
        )));
        verify_replay_and_projections(&events, &res.turn_id);
    }

    // Subcase C1: ReadOnly tool returns Ok after cancel -> late output ignored, Cancelled + Interrupted.
    {
        let store = Arc::new(InMemorySessionStore::new());
        let session_id = SessionId::generate();
        block_on(store.create_session(&session_id)).expect("create session");

        let mut tools = ToolRegistry::new();
        tools
            .register(Arc::new(ScriptedBehaviorTool {
                spec: ToolSpec {
                    name: "late_read".to_owned(),
                    description: "returns late output after cancel".to_owned(),
                    parameters_schema: json!({"type": "object"}),
                    effect: EffectDeclaration {
                        effect_class: EffectClass::ReadOnly,
                        resource_scope: "workspace:read".to_owned(),
                        requires_idempotency_key: false,
                    },
                    strict: None,
                },
                behavior: Mutex::new(
                    vec![ScriptedToolBehavior::CancelThenOk(
                        ToolExecutionOutput::text("should not reach model"),
                    )]
                    .into(),
                ),
                executions: Arc::new(AtomicUsize::new(0)),
            }))
            .expect("register late_read");

        let provider = Arc::new(FakeModelProvider::new(vec![ScriptedResponse::Chunks(
            vec![
                Ok(StreamChunk::ToolCallDelta {
                    call_id: ToolCallId::new("late-ro-1").expect("id"),
                    name: Some("late_read".to_owned()),
                    arguments_delta: "{}".to_owned(),
                }),
                Ok(StreamChunk::Done {
                    finish_reason: FinishReason::ToolCalls,
                }),
            ],
        )]));

        let cfg = RuntimeConfigRequest::default().resolve().expect("config");
        let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider.clone())
            .with_tools(tools)
            .build();

        let res = block_on(runtime.run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "late read tool"),
                model_call: default_call_req(),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        ))
        .expect("run late read tool");

        assert_eq!(res.final_state, TurnState::Interrupted);
        assert_eq!(provider.requests().len(), 1);
        let events = block_on(store.read_all(&session_id)).expect("read events");
        let effects = project_events(
            &events,
            EffectLedgerProjection::for_turn(res.turn_id.clone()),
        )
        .expect("project effects");
        assert_eq!(effects.len(), 1);
        assert_eq!(effects[0].state(), EffectState::Cancelled);
        assert!(events.iter().any(|e| matches!(
            &e.payload,
            SessionEventPayload::AuditNote { category, .. }
                if category == "late_tool_response_after_cancel"
        )));
        assert!(events.iter().any(|e| matches!(
            &e.payload,
            SessionEventPayload::ToolSettled {
                is_error: true,
                content,
                ..
            } if content.contains("late response ignored")
        )));
        verify_replay_and_projections(&events, &res.turn_id);
    }

    // Subcase C2: NonIdempotentExternal tool returns Ok after cancel -> escalates to UnknownOutcome.
    {
        let store = Arc::new(InMemorySessionStore::new());
        let session_id = SessionId::generate();
        block_on(store.create_session(&session_id)).expect("create session");

        let mut tools = ToolRegistry::new();
        tools
            .register(Arc::new(ScriptedBehaviorTool {
                spec: ToolSpec {
                    name: "late_charge".to_owned(),
                    description: "external charge returning after cancel".to_owned(),
                    parameters_schema: json!({"type": "object"}),
                    effect: EffectDeclaration {
                        effect_class: EffectClass::NonIdempotentExternal,
                        resource_scope: "external:billing".to_owned(),
                        requires_idempotency_key: true,
                    },
                    strict: None,
                },
                behavior: Mutex::new(
                    vec![ScriptedToolBehavior::CancelThenOk(
                        ToolExecutionOutput::text("charged"),
                    )]
                    .into(),
                ),
                executions: Arc::new(AtomicUsize::new(0)),
            }))
            .expect("register late_charge");

        let provider = Arc::new(FakeModelProvider::new(vec![ScriptedResponse::Chunks(
            vec![
                Ok(StreamChunk::ToolCallDelta {
                    call_id: ToolCallId::new("late-ext-1").expect("id"),
                    name: Some("late_charge".to_owned()),
                    arguments_delta: "{}".to_owned(),
                }),
                Ok(StreamChunk::Done {
                    finish_reason: FinishReason::ToolCalls,
                }),
            ],
        )]));

        let cfg = RuntimeConfigRequest::default().resolve().expect("config");
        let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider)
            .with_tools(tools)
            .build();

        let res = block_on(runtime.run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "late external tool"),
                model_call: default_call_req(),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        ))
        .expect("run late external tool");

        assert_eq!(res.final_state, TurnState::AwaitingReconcile);
        let events = block_on(store.read_all(&session_id)).expect("read events");
        let effects = project_events(
            &events,
            EffectLedgerProjection::for_turn(res.turn_id.clone()),
        )
        .expect("project effects");
        assert_eq!(effects.len(), 1);
        assert_eq!(effects[0].state(), EffectState::UnknownOutcome);
        verify_replay_and_projections(&events, &res.turn_id);
    }
}

#[test]
fn e2e_duplicate_tool_calls_and_duplicate_completions_are_idempotently_ignored() {
    // Subcase A: Duplicate ToolCallId reused within a step and across steps.
    {
        let store = Arc::new(InMemorySessionStore::new());
        let session_id = SessionId::generate();
        block_on(store.create_session(&session_id)).expect("create session");

        let executions = Arc::new(AtomicUsize::new(0));
        let mut tools = ToolRegistry::new();
        tools
            .register(Arc::new(CountingWriteTool {
                spec: ToolSpec {
                    name: "counted_op".to_owned(),
                    description: "counts executions".to_owned(),
                    parameters_schema: json!({"type": "object"}),
                    effect: EffectDeclaration {
                        effect_class: EffectClass::IdempotentWrite,
                        resource_scope: "workspace:counted".to_owned(),
                        requires_idempotency_key: true,
                    },
                    strict: None,
                },
                executions: executions.clone(),
            }))
            .expect("register counted_op");

        let dup_id = ToolCallId::new("call-dup-1").expect("dup id");
        let ok_id = ToolCallId::new("call-ok-2").expect("ok id");

        let provider = Arc::new(FakeModelProvider::new(vec![
            // Step 1: executes dup_id once cleanly.
            ScriptedResponse::Chunks(vec![
                Ok(StreamChunk::ToolCallDelta {
                    call_id: dup_id.clone(),
                    name: Some("counted_op".to_owned()),
                    arguments_delta: "{}".to_owned(),
                }),
                Ok(StreamChunk::Done {
                    finish_reason: FinishReason::ToolCalls,
                }),
            ]),
            // Step 2: re-emits dup_id alongside fresh ok_id.
            ScriptedResponse::Chunks(vec![
                Ok(StreamChunk::ToolCallDelta {
                    call_id: dup_id.clone(),
                    name: Some("counted_op".to_owned()),
                    arguments_delta: "{}".to_owned(),
                }),
                Ok(StreamChunk::ToolCallDelta {
                    call_id: ok_id,
                    name: Some("counted_op".to_owned()),
                    arguments_delta: "{}".to_owned(),
                }),
                Ok(StreamChunk::Done {
                    finish_reason: FinishReason::ToolCalls,
                }),
            ]),
            ScriptedResponse::Chunks(vec![
                Ok(StreamChunk::TextDelta {
                    delta: "Deduplicated cleanly.".to_owned(),
                }),
                Ok(StreamChunk::Done {
                    finish_reason: FinishReason::Stop,
                }),
            ]),
        ]));

        let cfg = RuntimeConfigRequest::default().resolve().expect("config");
        let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider)
            .with_tools(tools)
            .build();

        let res = block_on(runtime.run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "duplicate call ids"),
                model_call: default_call_req(),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        ))
        .expect("run duplicate call id turn");

        assert_eq!(res.final_state, TurnState::VerifiedComplete);
        assert_eq!(executions.load(Ordering::SeqCst), 2);

        let events = block_on(store.read_all(&session_id)).expect("read events");
        let dup_settled_count = events
            .iter()
            .filter(|e| matches!(&e.payload, SessionEventPayload::ToolSettled { call_id, .. } if call_id == &dup_id))
            .count();
        assert_eq!(dup_settled_count, 1);
        assert!(events.iter().any(|e| matches!(
            &e.payload,
            SessionEventPayload::AuditNote { category, .. }
                if category == "duplicate_tool_call_ignored"
        )));
        let projected = project_events(&events, TurnProjection::for_turn(res.turn_id.clone()))
            .expect("project turn")
            .expect("turn present");
        assert_eq!(projected.duplicate_tool_completions, 0);
        verify_replay_and_projections(&events, &res.turn_id);
    }

    // Subcase B: Repeated resolve_effect_manually & reconcile_turn are idempotent.
    {
        let store = Arc::new(InMemorySessionStore::new());
        let session_id = SessionId::generate();
        block_on(store.create_session(&session_id)).expect("create session");

        let pay_executions = Arc::new(AtomicUsize::new(0));
        let pay_reconciles = Arc::new(AtomicUsize::new(0));
        let mut tools = ToolRegistry::new();
        tools
            .register(Arc::new(PaymentTool {
                spec: ToolSpec {
                    name: "charge_once".to_owned(),
                    description: "charges card once".to_owned(),
                    parameters_schema: json!({"type": "object"}),
                    effect: EffectDeclaration {
                        effect_class: EffectClass::NonIdempotentExternal,
                        resource_scope: "external:billing".to_owned(),
                        requires_idempotency_key: true,
                    },
                    strict: None,
                },
                executions: pay_executions.clone(),
                reconcile_calls: pay_reconciles,
                reconcile_outcome: Mutex::new(ReconcileOutcome::RequiresManualReview {
                    evidence: "pending".to_owned(),
                }),
            }))
            .expect("register charge_once");

        let call_id = ToolCallId::new("pay-dup-settle").expect("pay call id");
        let provider = Arc::new(FakeModelProvider::new(vec![
            ScriptedResponse::Chunks(vec![
                Ok(StreamChunk::ToolCallDelta {
                    call_id: call_id.clone(),
                    name: Some("charge_once".to_owned()),
                    arguments_delta: "{}".to_owned(),
                }),
                Ok(StreamChunk::Done {
                    finish_reason: FinishReason::ToolCalls,
                }),
            ]),
            ScriptedResponse::Chunks(vec![
                Ok(StreamChunk::TextDelta {
                    delta: "Settled once.".to_owned(),
                }),
                Ok(StreamChunk::Done {
                    finish_reason: FinishReason::Stop,
                }),
            ]),
        ]));

        let cfg = RuntimeConfigRequest::default().resolve().expect("config");
        let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider)
            .with_tools(tools)
            .build();

        let paused = block_on(runtime.run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "charge once"),
                model_call: default_call_req(),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        ))
        .expect("run paused turn");

        let TurnTerminal::AwaitingReconcile {
            unsettled_effect_ids,
        } = &paused.terminal
        else {
            panic!("expected AwaitingReconcile");
        };
        let eff_id = unsettled_effect_ids[0].clone();

        let first = block_on(runtime.resolve_effect_manually(
            &session_id,
            &paused.turn_id,
            &eff_id,
            ReconcileOutcome::ConfirmedSucceeded {
                summary: "confirmed once".to_owned(),
            },
        ))
        .expect("first resolve");
        assert_eq!(first, EffectState::Succeeded);

        // Second manual resolution is idempotent.
        let second = block_on(runtime.resolve_effect_manually(
            &session_id,
            &paused.turn_id,
            &eff_id,
            ReconcileOutcome::ConfirmedSucceeded {
                summary: "duplicate confirmation".to_owned(),
            },
        ))
        .expect("second resolve");
        assert_eq!(second, EffectState::Succeeded);

        // Repeated reconcile_turn sees nothing left to settle.
        let report = block_on(runtime.reconcile_turn(&session_id, &paused.turn_id))
            .expect("repeated reconcile");
        assert!(report.all_settled);
        assert!(report.items.is_empty());

        let resumed = block_on(runtime.resume_turn(
            &session_id,
            &paused.turn_id,
            default_call_req(),
            &CancellationToken::new(),
            &NoopTurnObserver,
        ))
        .expect("resume");
        assert_eq!(resumed.final_state, TurnState::VerifiedComplete);
        assert_eq!(pay_executions.load(Ordering::SeqCst), 1);

        let events = block_on(store.read_all(&session_id)).expect("read events");
        let settled_count = events
            .iter()
            .filter(|e| matches!(&e.payload, SessionEventPayload::ToolSettled { call_id: cid, .. } if cid == &call_id))
            .count();
        assert_eq!(settled_count, 1);
        assert!(events.iter().any(|e| matches!(
            &e.payload,
            SessionEventPayload::AuditNote { category, .. }
                if category == "duplicate_tool_completion_ignored"
        )));
        let projected = project_events(&events, TurnProjection::for_turn(paused.turn_id.clone()))
            .expect("project turn")
            .expect("turn present");
        assert_eq!(projected.duplicate_tool_completions, 0);
        verify_replay_and_projections(&events, &paused.turn_id);
    }
}

#[test]
fn e2e_structured_output_verifier_repairs_invalid_json_then_passes() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");

    let provider = Arc::new(FakeModelProvider::new(vec![
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "not-valid-json".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "{\"status\":\"ok\",\"optional\":null}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
    ]));

    let mut gate = VerificationGate::with_default_invariants();
    gate.register(Box::new(StructuredOutputVerifier));
    let cfg = RuntimeConfigRequest::default().resolve().expect("cfg");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider.clone())
        .with_verification_gate(gate)
        .build();

    let call_req =
        default_call_req().with_output_format(OutputFormat::JsonSchema(JsonSchemaOutputSpec {
            name: "reply".to_owned(),
            description: None,
            schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "status": { "type": "string" },
                    "optional": { "type": "string" }
                },
                "required": ["status"]
            }),
            strict: Some(true),
            normalize_for_strict: true,
        }));

    let res = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "return structured status"),
            model_call: call_req,
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("run turn");

    assert_eq!(res.final_state, TurnState::VerifiedComplete);
    assert_eq!(res.steps_executed, 2);
    assert_eq!(res.verification_attempts, 1);

    let captured = provider.requests();
    assert_eq!(captured.len(), 2);
    let Some(OutputFormat::JsonSchema(spec)) = &captured[0].call_spec.options.output_format else {
        panic!("expected normalized schema in call_spec");
    };
    assert_eq!(spec.schema["additionalProperties"], false);
    assert_eq!(
        spec.schema["properties"]["optional"],
        serde_json::json!({ "anyOf": [{ "type": "string" }, { "type": "null" }] })
    );

    let events = block_on(store.read_all(&session_id)).expect("read events");
    verify_replay_and_projections(&events, &res.turn_id);
}

struct EscalateOnRepairPolicy;

impl StepCallPolicy for EscalateOnRepairPolicy {
    fn adjust_step_call(
        &self,
        ctx: &StepPolicyContext<'_>,
        base: ModelCallRequest,
    ) -> ModelCallRequest {
        if ctx.verification_attempts > 0 {
            base.with_reasoning(ReasoningConfig {
                enabled: Some(true),
                effort: Some(ReasoningEffort::XHigh),
                ..Default::default()
            })
        } else {
            base
        }
    }
}

#[test]
fn e2e_dynamic_effort_changes_across_turns_and_step_policy_replay_cleanly() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");

    let provider = Arc::new(FakeModelProvider::new(vec![
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "turn 1 ok".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "invalid json triggers repair".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "{\"fixed\":true}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
    ]));

    let mut gate = VerificationGate::with_default_invariants();
    gate.register(Box::new(StructuredOutputVerifier));
    let cfg = RuntimeConfigRequest::default().resolve().expect("cfg");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider.clone())
        .with_verification_gate(gate)
        .with_step_policy(Arc::new(EscalateOnRepairPolicy))
        .build();

    // Turn 1 runs with Medium effort.
    let r1 = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "first turn"),
            model_call: default_call_req().with_reasoning(ReasoningConfig {
                enabled: Some(true),
                effort: Some(ReasoningEffort::Medium),
                ..Default::default()
            }),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("turn 1");
    assert_eq!(r1.final_state, TurnState::VerifiedComplete);

    // Turn 2 switches to High effort + JSON object output; step 2 repairs with XHigh effort.
    let r2 = block_on(
        runtime.run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "second turn"),
                model_call: default_call_req()
                    .with_reasoning(ReasoningConfig {
                        enabled: Some(true),
                        effort: Some(ReasoningEffort::High),
                        ..Default::default()
                    })
                    .with_json_object_output(),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        ),
    )
    .expect("turn 2");
    assert_eq!(r2.final_state, TurnState::VerifiedComplete);
    assert_eq!(r2.steps_executed, 2);

    let recorded = provider.requests();
    assert_eq!(recorded.len(), 3);
    assert!(
        recorded[0]
            .messages
            .iter()
            .all(|m| m.as_effort_change().is_none())
    );
    assert_eq!(
        recorded[1]
            .messages
            .iter()
            .filter_map(|m| m.as_effort_change())
            .collect::<Vec<_>>(),
        vec![(Some(&ReasoningEffort::Medium), Some(&ReasoningEffort::High))]
    );
    assert_eq!(
        recorded[2]
            .messages
            .iter()
            .filter_map(|m| m.as_effort_change())
            .collect::<Vec<_>>(),
        vec![
            (Some(&ReasoningEffort::Medium), Some(&ReasoningEffort::High)),
            (Some(&ReasoningEffort::High), Some(&ReasoningEffort::XHigh)),
        ]
    );

    let events = block_on(store.read_all(&session_id)).expect("read events");
    verify_replay_and_projections(&events, &r2.turn_id);
}

struct PreWalValidatingCommandTool {
    spec: ToolSpec,
    executions: Arc<AtomicUsize>,
}

impl ToolHandler for PreWalValidatingCommandTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn validate_arguments(&self, arguments: &serde_json::Value) -> Result<(), ToolError> {
        let Some(timeout_ms) = arguments
            .get("timeout_ms")
            .and_then(serde_json::Value::as_u64)
        else {
            return Err(ToolError::InvalidArguments(
                "missing integer field `timeout_ms`".to_owned(),
            ));
        };
        if timeout_ms == 0 {
            return Err(ToolError::InvalidArguments(
                "timeout_ms must be >= 1".to_owned(),
            ));
        }
        Ok(())
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCallContext,
        _request: &'a ToolExecutionRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        self.executions.fetch_add(1, Ordering::SeqCst);
        assert!(ctx.idempotency_key.is_some());
        Box::pin(std::future::ready(Ok(ToolExecutionOutput::text(
            "command ok",
        ))))
    }
}

struct CountingApprover {
    calls: Arc<AtomicUsize>,
}

impl ApprovalProvider for CountingApprover {
    fn request_approval<'a>(
        &'a self,
        _req: &'a ApprovalRequest,
    ) -> BoxFuture<'a, Result<ApprovalDecision, CapabilityError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(Ok(ApprovalDecision::AllowOnce)))
    }
}

#[test]
fn e2e_pre_wal_argument_validation_skips_effect_ledger_and_approval() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");

    let executions = Arc::new(AtomicUsize::new(0));
    let approvals = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools
        .register(Arc::new(PreWalValidatingCommandTool {
            spec: ToolSpec {
                name: "exec_cmd".to_owned(),
                description: "runs external command".to_owned(),
                parameters_schema: json!({
                    "type": "object",
                    "properties": { "timeout_ms": { "type": "integer", "minimum": 1 } },
                    "required": ["timeout_ms"],
                    "additionalProperties": false
                }),
                effect: EffectDeclaration {
                    effect_class: EffectClass::NonIdempotentExternal,
                    resource_scope: "workspace:process".to_owned(),
                    requires_idempotency_key: true,
                },
                strict: None,
            },
            executions: executions.clone(),
        }))
        .expect("register exec_cmd");

    let pipeline = ToolPipeline::new()
        .with_pre_hook(Arc::new(AskWriteHook))
        .with_approval_provider(Arc::new(CountingApprover {
            calls: approvals.clone(),
        }));

    let bad_call = ToolCallId::new("call-invalid-timeout").expect("bad call id");
    let good_call = ToolCallId::new("call-valid-timeout").expect("good call id");
    let provider = Arc::new(FakeModelProvider::new(vec![
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: bad_call.clone(),
                name: Some("exec_cmd".to_owned()),
                arguments_delta: "{\"timeout_ms\":0}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: good_call,
                name: Some("exec_cmd".to_owned()),
                arguments_delta: "{\"timeout_ms\":500}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "Executed valid command.".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
    ]));

    let cfg = RuntimeConfigRequest::default().resolve().expect("cfg");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider.clone())
        .with_tools(tools)
        .with_tool_pipeline(pipeline)
        .with_tool_schema_policy(hameo_core::ToolSchemaPolicy::default().with_prefer_strict(true))
        .build();

    let res = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "run cmd"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("run pre-wal validation turn");

    assert_eq!(res.final_state, TurnState::VerifiedComplete);
    assert_eq!(res.steps_executed, 3);
    // Step 1's invalid args must NEVER reach approval or execute().
    assert_eq!(approvals.load(Ordering::SeqCst), 1);
    assert_eq!(executions.load(Ordering::SeqCst), 1);

    let reqs = provider.requests();
    assert_eq!(reqs[0].tools[0].strict, Some(true));
    assert!(matches!(
        &reqs[1].messages[reqs[1].messages.len() - 1].parts[0],
        ContentPart::ToolResult { call_id, is_error: true, content, .. }
            if call_id == &bad_call && content.contains("timeout_ms must be >= 1")
    ));

    let events = block_on(store.read_all(&session_id)).expect("read events");
    let effects = project_events(
        &events,
        EffectLedgerProjection::for_turn(res.turn_id.clone()),
    )
    .expect("project effects");
    // Only the valid invocation created an EffectRecord; invalid call never polluted the WAL.
    assert_eq!(effects.len(), 1);
    assert_eq!(effects[0].state(), EffectState::Succeeded);
    verify_replay_and_projections(&events, &res.turn_id);
}

#[test]
fn e2e_multimodal_tool_output_isolates_audit_summary_and_replays_cleanly() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");

    let evidence = EvidenceRef {
        digest: "sha256:feedface".to_owned(),
        locator: "/var/tmp/spilled-output.txt".to_owned(),
        media_type: "text/plain".to_owned(),
        redacted: true,
        byte_len: Some(8192),
    };
    let output = ToolExecutionOutput::from_parts(
        vec![
            ToolResultPart::text("HEAD preview\nTAIL preview"),
            ToolResultPart::image_base64("image/png", "AQID"),
            ToolResultPart::evidence(evidence.clone()),
        ],
        false,
    )
    .with_audit_summary("INTERNAL_AUDIT_ONLY: raw_latency_ms=42");

    let mut tools = ToolRegistry::new();
    tools
        .register(Arc::new(ScriptedBehaviorTool {
            spec: ToolSpec {
                name: "inspect_chart".to_owned(),
                description: "returns text, image, and redacted spill reference".to_owned(),
                parameters_schema: json!({"type": "object"}),
                effect: EffectDeclaration {
                    effect_class: EffectClass::ReadOnly,
                    resource_scope: "workspace:read".to_owned(),
                    requires_idempotency_key: false,
                },
                strict: None,
            },
            behavior: Mutex::new(vec![ScriptedToolBehavior::OkOutput(output)].into()),
            executions: Arc::new(AtomicUsize::new(0)),
        }))
        .expect("register inspect_chart");

    let call_id = ToolCallId::new("call-mm-1").expect("call id");
    let provider = Arc::new(FakeModelProvider::new(vec![
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: call_id.clone(),
                name: Some("inspect_chart".to_owned()),
                arguments_delta: "{}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "Reviewed chart and evidence.".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
    ]));

    let cfg = RuntimeConfigRequest::default().resolve().expect("cfg");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider.clone())
        .with_tools(tools)
        .with_clock(Arc::new(MonotonicClock::new(500, 1)))
        .build();

    let res = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "inspect chart"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("run multimodal tool turn");
    assert_eq!(res.final_state, TurnState::VerifiedComplete);

    let reqs = provider.requests();
    assert_eq!(reqs.len(), 2);
    let req2_json = serde_json::to_string(&reqs[1]).expect("serialize req2");
    assert!(!req2_json.contains("INTERNAL_AUDIT_ONLY"));
    assert_eq!(
        reqs[1].messages.last(),
        Some(&Message {
            role: Role::Tool,
            parts: vec![ContentPart::ToolResult {
                call_id,
                content: String::new(),
                parts: vec![
                    ToolResultPart::text("HEAD preview\nTAIL preview"),
                    ToolResultPart::image_base64("image/png", "AQID"),
                    ToolResultPart::evidence(evidence.clone()),
                ],
                is_error: false,
            }],
        })
    );

    let events = block_on(store.read_all(&session_id)).expect("read events");
    assert!(events.iter().any(|ev| {
        ev.visibility == VisibilityScope::AuditOnly
            && matches!(
                &ev.payload,
                SessionEventPayload::EffectTransitioned {
                    state: EffectState::Succeeded,
                    evidence_note: Some(note),
                    ..
                } if note.contains("INTERNAL_AUDIT_ONLY") && note.contains("sha256:feedface")
            )
    }));
    let settled = events
        .iter()
        .find(|ev| matches!(ev.payload, SessionEventPayload::ToolSettled { .. }))
        .expect("settled event");
    assert_eq!(settled.visibility, VisibilityScope::RedactedEvidence);

    let assembled = LinearContextAssembler
        .assemble(&events, &AcceptEligibleCurator)
        .expect("assemble context");
    assert!(assembled.provenance.iter().any(|rec| {
        rec.included
            && matches!(
                &rec.source,
                ContextItemSource::Evidence(ev) if ev == &evidence
            )
    }));

    verify_replay_and_projections(&events, &res.turn_id);
}

struct BarrierReadTool {
    spec: ToolSpec,
    in_flight: Arc<AtomicUsize>,
    max_in_flight: Arc<AtomicUsize>,
    release_slow: Arc<std::sync::atomic::AtomicBool>,
    completion_log: Arc<Mutex<Vec<String>>>,
}

struct BarrierReadFuture {
    key: String,
    started: bool,
    in_flight: Arc<AtomicUsize>,
    max_in_flight: Arc<AtomicUsize>,
    release_slow: Arc<std::sync::atomic::AtomicBool>,
    completion_log: Arc<Mutex<Vec<String>>>,
}

impl std::future::Future for BarrierReadFuture {
    type Output = Result<ToolExecutionOutput, ToolError>;

    fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if !self.started {
            self.started = true;
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight.fetch_max(now, Ordering::SeqCst);
        }

        if self.key == "slow" && !self.release_slow.load(Ordering::SeqCst) {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }

        if self.key == "fast" {
            self.release_slow.store(true, Ordering::SeqCst);
        }

        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        self.completion_log
            .lock()
            .expect("completion log")
            .push(self.key.clone());
        Poll::Ready(Ok(ToolExecutionOutput::text(format!("read:{}", self.key))))
    }
}

impl ToolHandler for BarrierReadTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        let key = request
            .arguments
            .get("key")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_owned();
        Box::pin(BarrierReadFuture {
            key,
            started: false,
            in_flight: self.in_flight.clone(),
            max_in_flight: self.max_in_flight.clone(),
            release_slow: self.release_slow.clone(),
            completion_log: self.completion_log.clone(),
        })
    }
}

struct ExclusiveBarrierCheckWriteTool {
    spec: ToolSpec,
    in_flight: Arc<AtomicUsize>,
    completion_log: Arc<Mutex<Vec<String>>>,
}

impl ToolHandler for ExclusiveBarrierCheckWriteTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn concurrency_mode(&self, _request: &ToolExecutionRequest) -> hameo_tools::ConcurrencyMode {
        // Deliberately claim Concurrent to prove engine + effective_concurrency_mode clamps to Exclusive.
        hameo_tools::ConcurrencyMode::Concurrent
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        assert_eq!(
            self.in_flight.load(Ordering::SeqCst),
            0,
            "mutating tool must not overlap concurrent read wave"
        );
        let target = request
            .arguments
            .get("path")
            .and_then(|v| v.as_str())
            .unwrap_or("doc")
            .to_owned();
        self.completion_log
            .lock()
            .expect("completion log")
            .push(format!("write:{target}"));
        Box::pin(std::future::ready(Ok(ToolExecutionOutput::text(format!(
            "wrote:{target}"
        )))))
    }
}

#[test]
fn e2e_concurrent_read_only_wave_overlaps_execution_and_settles_in_deterministic_order() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");

    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_in_flight = Arc::new(AtomicUsize::new(0));
    let release_slow = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let completion_log = Arc::new(Mutex::new(Vec::new()));

    let mut tools = ToolRegistry::new();
    tools
        .register(Arc::new(BarrierReadTool {
            spec: ToolSpec {
                name: "barrier_read".to_owned(),
                description: "concurrency-safe read".to_owned(),
                parameters_schema: json!({"type": "object"}),
                effect: EffectDeclaration {
                    effect_class: EffectClass::ReadOnly,
                    resource_scope: "workspace:read".to_owned(),
                    requires_idempotency_key: false,
                },
                strict: None,
            },
            in_flight: in_flight.clone(),
            max_in_flight: max_in_flight.clone(),
            release_slow,
            completion_log: completion_log.clone(),
        }))
        .expect("register barrier_read");
    tools
        .register(Arc::new(ExclusiveBarrierCheckWriteTool {
            spec: ToolSpec {
                name: "exclusive_write".to_owned(),
                description: "mutating write".to_owned(),
                parameters_schema: json!({"type": "object"}),
                effect: EffectDeclaration {
                    effect_class: EffectClass::IdempotentWrite,
                    resource_scope: "workspace:write".to_owned(),
                    requires_idempotency_key: true,
                },
                strict: None,
            },
            in_flight: in_flight.clone(),
            completion_log: completion_log.clone(),
        }))
        .expect("register exclusive_write");

    let c_slow = ToolCallId::new("call-1-slow").expect("c1");
    let c_fast = ToolCallId::new("call-2-fast").expect("c2");
    let c_write = ToolCallId::new("call-3-write").expect("c3");
    let c_after = ToolCallId::new("call-4-after").expect("c4");

    let provider = Arc::new(FakeModelProvider::new(vec![
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: c_slow.clone(),
                name: Some("barrier_read".to_owned()),
                arguments_delta: "{\"key\":\"slow\"}".to_owned(),
            }),
            Ok(StreamChunk::ToolCallDelta {
                call_id: c_fast.clone(),
                name: Some("barrier_read".to_owned()),
                arguments_delta: "{\"key\":\"fast\"}".to_owned(),
            }),
            Ok(StreamChunk::ToolCallDelta {
                call_id: c_write.clone(),
                name: Some("exclusive_write".to_owned()),
                arguments_delta: "{\"path\":\"out.txt\"}".to_owned(),
            }),
            Ok(StreamChunk::ToolCallDelta {
                call_id: c_after.clone(),
                name: Some("barrier_read".to_owned()),
                arguments_delta: "{\"key\":\"after\"}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "All waves finished deterministically.".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
    ]));

    let cfg = RuntimeConfigRequest {
        max_steps_per_turn: Some(8),
        max_verification_attempts: Some(2),
        max_concurrent_read_only_tools: Some(2),
        ..RuntimeConfigRequest::default()
    }
    .resolve()
    .expect("cfg");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider.clone())
        .with_tools(tools)
        .with_clock(Arc::new(MonotonicClock::new(200, 1)))
        .build();

    let res = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "run concurrent wave then write"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("run wave turn");

    assert_eq!(res.final_state, TurnState::VerifiedComplete);
    assert_eq!(in_flight.load(Ordering::SeqCst), 0);
    assert_eq!(max_in_flight.load(Ordering::SeqCst), 2);
    // Genuine out-of-order completion (`fast` finished before `slow`) followed by barriered write and after.
    assert_eq!(
        completion_log.lock().expect("log").as_slice(),
        &["fast", "slow", "write:out.txt", "after"]
    );

    // Despite fast finishing first, the model receives ToolResults in exact original assistant call order.
    let reqs = provider.requests();
    assert_eq!(reqs.len(), 2);
    let tail = &reqs[1].messages[reqs[1].messages.len() - 4..];
    assert_eq!(
        tail,
        &[
            Message {
                role: Role::Tool,
                parts: vec![ContentPart::tool_result_text(
                    c_slow.clone(),
                    "read:slow",
                    false
                )],
            },
            Message {
                role: Role::Tool,
                parts: vec![ContentPart::tool_result_text(
                    c_fast.clone(),
                    "read:fast",
                    false
                )],
            },
            Message {
                role: Role::Tool,
                parts: vec![ContentPart::tool_result_text(
                    c_write.clone(),
                    "wrote:out.txt",
                    false
                )],
            },
            Message {
                role: Role::Tool,
                parts: vec![ContentPart::tool_result_text(
                    c_after.clone(),
                    "read:after",
                    false
                )],
            },
        ]
    );

    let events = block_on(store.read_all(&session_id)).expect("read events");
    let settled_ids: Vec<ToolCallId> = events
        .iter()
        .filter_map(|ev| match &ev.payload {
            SessionEventPayload::ToolSettled { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(settled_ids, vec![c_slow, c_fast, c_write, c_after]);

    let effects = project_events(
        &events,
        EffectLedgerProjection::for_turn(res.turn_id.clone()),
    )
    .expect("project effects");
    assert_eq!(effects.len(), 4);
    assert!(effects.iter().all(|e| e.state() == EffectState::Succeeded));
    verify_replay_and_projections(&events, &res.turn_id);
}

#[test]
fn e2e_finish_reason_length_blocks_truncated_tool_calls_and_repairs_truncated_text() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");

    let write_executions = Arc::new(AtomicUsize::new(0));
    let approvals = Arc::new(AtomicUsize::new(0));

    let mut tools = ToolRegistry::new();
    tools
        .register(Arc::new(CountingWriteTool {
            spec: ToolSpec {
                name: "write_file".to_owned(),
                description: "writes a file".to_owned(),
                parameters_schema: json!({"type": "object"}),
                effect: EffectDeclaration {
                    effect_class: EffectClass::IdempotentWrite,
                    resource_scope: "workspace:write".to_owned(),
                    requires_idempotency_key: true,
                },
                strict: None,
            },
            executions: write_executions.clone(),
        }))
        .expect("register write_file");
    tools
        .register(Arc::new(ReadTool::new("read_file")))
        .expect("register read_file");

    struct AskMutatingOnlyHook;
    impl PreExecuteHook for AskMutatingOnlyHook {
        fn before_execute<'a>(
            &'a self,
            _ctx: &'a ToolCallContext,
            _request: &'a ToolExecutionRequest,
            spec: &'a ToolSpec,
        ) -> BoxFuture<'a, Result<PreExecuteDecision, ToolError>> {
            let decision = if spec.effect.effect_class == EffectClass::ReadOnly {
                PreExecuteDecision::Allow
            } else {
                PreExecuteDecision::Ask {
                    prompt: "confirm mutation".to_owned(),
                }
            };
            Box::pin(std::future::ready(Ok(decision)))
        }
    }

    let pipeline = ToolPipeline::new()
        .with_pre_hook(Arc::new(AskMutatingOnlyHook))
        .with_approval_provider(Arc::new(CountingApprover {
            calls: approvals.clone(),
        }));

    let c_trunc_w = ToolCallId::new("call-trunc-w").expect("cw");
    let c_trunc_r = ToolCallId::new("call-trunc-r").expect("cr");
    let c_valid_r = ToolCallId::new("call-valid-r").expect("vr");

    let provider = Arc::new(FakeModelProvider::new(vec![
        // Step 1: FinishReason::Length with tool calls -> blocked pre-WAL & settled is_error=true.
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: c_trunc_w.clone(),
                name: Some("write_file".to_owned()),
                arguments_delta: "{\"path\":\"partial.txt\"}".to_owned(),
            }),
            Ok(StreamChunk::ToolCallDelta {
                call_id: c_trunc_r.clone(),
                name: Some("read_file".to_owned()),
                arguments_delta: "{\"path\":\"a.txt\"}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Length,
            }),
        ]),
        // Step 2: Clean read_file call with FinishReason::ToolCalls.
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: c_valid_r.clone(),
                name: Some("read_file".to_owned()),
                arguments_delta: "{\"path\":\"a.txt\"}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        // Step 3: Text truncated at max_output_tokens -> ResponseNotTruncatedVerifier fails & asks repair.
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "Cut off mid-sentence...".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Length,
            }),
        ]),
        // Step 4: Clean completion after feedback.
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "Concise complete summary.".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
    ]));

    let cfg = RuntimeConfigRequest::default().resolve().expect("cfg");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider.clone())
        .with_tools(tools)
        .with_tool_pipeline(pipeline)
        .with_clock(Arc::new(MonotonicClock::new(300, 1)))
        .build();

    let res = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "write then summarize"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("run length guard turn");

    assert_eq!(res.final_state, TurnState::VerifiedComplete);
    assert_eq!(res.steps_executed, 4);
    assert_eq!(res.verification_attempts, 1);
    assert_eq!(write_executions.load(Ordering::SeqCst), 0);
    assert_eq!(approvals.load(Ordering::SeqCst), 0);

    let reqs = provider.requests();
    assert_eq!(reqs.len(), 4);
    let step2_tail = &reqs[1].messages[reqs[1].messages.len() - 2..];
    assert!(matches!(
        &step2_tail[0].parts[0],
        ContentPart::ToolResult { call_id, is_error: true, content, .. }
            if call_id == &c_trunc_w && content.contains("finish_reason=length")
    ));
    assert!(matches!(
        &step2_tail[1].parts[0],
        ContentPart::ToolResult { call_id, is_error: true, content, .. }
            if call_id == &c_trunc_r && content.contains("finish_reason=length")
    ));
    assert!(matches!(
        reqs[3].messages.last(),
        Some(Message {
            role: Role::Developer,
            ..
        })
    ));

    let events = block_on(store.read_all(&session_id)).expect("read events");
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
    // Only Step 2's non-truncated read_file created an EffectRecord.
    assert_eq!(effects.len(), 1);
    assert_eq!(effects[0].call_id(), &c_valid_r);
    assert_eq!(effects[0].state(), EffectState::Succeeded);
    verify_replay_and_projections(&events, &res.turn_id);
}

struct CatalogCountedTool {
    spec: ToolSpec,
    hits: Arc<AtomicUsize>,
    reply: &'static str,
}

impl ToolHandler for CatalogCountedTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        _request: &'a ToolExecutionRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        self.hits.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::ready(Ok(ToolExecutionOutput::text(
            self.reply,
        ))))
    }
}

#[test]
fn e2e_tool_catalog_deferred_discovery_prompt_cache_stability_and_replay() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");

    let zeta_hits = Arc::new(AtomicUsize::new(0));
    let alpha_hits = Arc::new(AtomicUsize::new(0));

    let make_spec = |name: &str, description: &str| ToolSpec {
        name: name.to_owned(),
        description: description.to_owned(),
        parameters_schema: json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }),
        effect: EffectDeclaration {
            effect_class: EffectClass::ReadOnly,
            resource_scope: "catalog:test".to_owned(),
            requires_idempotency_key: false,
        },
        strict: None,
    };

    let mut catalog = ToolCatalog::new();
    catalog
        .register_with_options(
            Arc::new(ReadTool::new("read_note")),
            ToolRegistrationOptions::always_loaded().with_namespace("workspace"),
        )
        .expect("register read_note");
    catalog
        .register_with_options(
            Arc::new(CatalogCountedTool {
                spec: make_spec("zeta_query", "query warehouse metrics tables"),
                hits: zeta_hits.clone(),
                reply: "zeta-rows=42",
            }),
            ToolRegistrationOptions::deferred()
                .with_namespace("analytics")
                .with_tags(["sql", "metrics"]),
        )
        .expect("register zeta_query");
    catalog
        .register_with_options(
            Arc::new(CatalogCountedTool {
                spec: make_spec("alpha_issue", "inspect project issue tracker"),
                hits: alpha_hits.clone(),
                reply: "issue-state=open",
            }),
            ToolRegistrationOptions::deferred()
                .with_namespace("github")
                .with_tags(["issues"]),
        )
        .expect("register alpha_issue");

    let c_unactivated = ToolCallId::new("call_unactivated_zeta").expect("call_unactivated");
    let c_search_1 = ToolCallId::new("call_search_1").expect("search 1");
    let c_zeta_run = ToolCallId::new("call_zeta_run").expect("zeta run");
    let c_search_2 = ToolCallId::new("call_search_2").expect("search 2");
    let c_alpha_run = ToolCallId::new("call_alpha_run").expect("alpha run");
    let c_search_dup = ToolCallId::new("call_search_dup").expect("search dup");

    let provider = Arc::new(FakeModelProvider::new(vec![
        // Step 1: attempt invoking unactivated deferred tool -> blocked pre-WAL.
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: c_unactivated.clone(),
                name: Some("zeta_query".to_owned()),
                arguments_delta: "{}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        // Step 2: call tool_search to discover zeta_query.
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: c_search_1,
                name: Some(TOOL_SEARCH_NAME.to_owned()),
                arguments_delta: "{\"query\":\"metrics\",\"namespace\":\"analytics\"}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        // Step 3: call activated zeta_query AND discover alpha_issue in the same step.
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: c_zeta_run,
                name: Some("zeta_query".to_owned()),
                arguments_delta: "{}".to_owned(),
            }),
            Ok(StreamChunk::ToolCallDelta {
                call_id: c_search_2,
                name: Some(TOOL_SEARCH_NAME.to_owned()),
                arguments_delta: "{\"query\":\"issues\"}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        // Step 4: verify append-only prefix order ([..., zeta_query, alpha_issue]), invoke alpha_issue,
        // and repeat search for already-active metrics -> no duplicate ToolsActivated event.
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: c_alpha_run,
                name: Some("alpha_issue".to_owned()),
                arguments_delta: "{}".to_owned(),
            }),
            Ok(StreamChunk::ToolCallDelta {
                call_id: c_search_dup,
                name: Some(TOOL_SEARCH_NAME.to_owned()),
                arguments_delta: "{\"query\":\"metrics\",\"namespace\":\"analytics\"}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        // Step 5: final response.
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "Discovered and ran zeta_query then alpha_issue.".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
    ]));

    let cfg = RuntimeConfigRequest::default().resolve().expect("config");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider.clone())
        .with_tool_catalog(catalog.clone())
        .build();

    let res = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "query metrics and check issue"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("run catalog discovery turn");

    assert_eq!(res.final_state, TurnState::VerifiedComplete);
    assert_eq!(res.steps_executed, 5);
    assert_eq!(zeta_hits.load(Ordering::SeqCst), 1);
    assert_eq!(alpha_hits.load(Ordering::SeqCst), 1);

    let reqs = provider.requests();
    assert_eq!(reqs.len(), 5);
    let tool_names_for =
        |idx: usize| -> Vec<&str> { reqs[idx].tools.iter().map(|t| t.name.as_str()).collect() };
    assert_eq!(tool_names_for(0), vec!["read_note", TOOL_SEARCH_NAME]);
    assert_eq!(tool_names_for(1), vec!["read_note", TOOL_SEARCH_NAME]);
    assert_eq!(
        tool_names_for(2),
        vec!["read_note", TOOL_SEARCH_NAME, "zeta_query"]
    );
    assert_eq!(
        tool_names_for(3),
        vec!["read_note", TOOL_SEARCH_NAME, "zeta_query", "alpha_issue"]
    );
    assert_eq!(tool_names_for(4), tool_names_for(3));

    // Step 1's unactivated zeta_query returned an actionable pre-WAL error without hitting execute().
    assert!(matches!(
        reqs[1].messages.last().map(|m| &m.parts[0]),
        Some(ContentPart::ToolResult {
            call_id,
            is_error: true,
            content,
            ..
        }) if call_id == &c_unactivated && content.contains(TOOL_SEARCH_NAME)
    ));

    let events = block_on(store.read_all(&session_id)).expect("read events");
    assert!(events.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::AuditNote { category, .. } if category == "tool_not_activated"
    )));

    let effects = project_events(&events, EffectLedgerProjection::for_turn(res.turn_id))
        .expect("project effects");
    assert!(!effects.iter().any(|e| e.call_id() == &c_unactivated));
    assert_eq!(effects.len(), 5);

    let activation_events: Vec<(&VisibilityScope, &Vec<String>, &Option<String>)> = events
        .iter()
        .filter_map(|ev| match &ev.payload {
            SessionEventPayload::ToolsActivated {
                tool_names, query, ..
            } => Some((&ev.visibility, tool_names, query)),
            _ => None,
        })
        .collect();
    assert_eq!(activation_events.len(), 2);
    assert_eq!(activation_events[0].0, &VisibilityScope::AuditOnly);
    assert_eq!(activation_events[0].1, &vec!["zeta_query".to_owned()]);
    assert_eq!(activation_events[0].2.as_deref(), Some("metrics"));
    assert_eq!(activation_events[1].0, &VisibilityScope::AuditOnly);
    assert_eq!(activation_events[1].1, &vec!["alpha_issue".to_owned()]);
    assert_eq!(activation_events[1].2.as_deref(), Some("issues"));

    assert_eq!(
        project_events(&events, ActivatedToolsProjection::new()),
        vec!["zeta_query", "alpha_issue"]
    );

    let replay = DeterministicReplayChecker
        .verify_requests_with_catalog(
            &events,
            &LinearContextAssembler,
            &AcceptEligibleCurator,
            &catalog,
        )
        .expect("catalog replay check");
    assert!(replay.is_clean(), "{:?}", replay.discrepancies);
    assert_eq!(replay.steps_checked, 5);
}

struct MutableInstructionProvider {
    items: Mutex<Vec<LoadedInstruction>>,
}

impl MutableInstructionProvider {
    fn new(items: Vec<LoadedInstruction>) -> Self {
        Self {
            items: Mutex::new(items),
        }
    }

    fn set_items(&self, items: Vec<LoadedInstruction>) {
        *self.items.lock().expect("items lock") = items;
    }
}

impl InstructionProvider for MutableInstructionProvider {
    fn load_instructions(
        &self,
        _ctx: &InstructionLoadContext<'_>,
    ) -> Result<Vec<LoadedInstruction>, ContextError> {
        Ok(self.items.lock().expect("items lock").clone())
    }
}

#[derive(Default)]
struct RecordingSleeper {
    delays_ms: Mutex<Vec<u64>>,
    cancel_on_sleep_index: Option<usize>,
}

impl RecordingSleeper {
    fn delays(&self) -> Vec<u64> {
        self.delays_ms.lock().expect("delays lock").clone()
    }
}

impl Sleeper for RecordingSleeper {
    fn sleep_ms<'a>(
        &'a self,
        duration_ms: u64,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, SleepOutcome> {
        let mut guard = self.delays_ms.lock().expect("delays lock");
        let idx = guard.len();
        guard.push(duration_ms);
        drop(guard);

        if self.cancel_on_sleep_index == Some(idx) {
            cancel.cancel();
        }
        let outcome = if cancel.is_cancelled() {
            SleepOutcome::Cancelled
        } else {
            SleepOutcome::Elapsed
        };
        Box::pin(std::future::ready(outcome))
    }
}

#[test]
fn e2e_instruction_layer_ordering_change_detection_and_replay() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");

    let instr_sys = LoadedInstruction {
        source_kind: InstructionSourceKind::SystemPrompt,
        source_locator: "config:system_prompt".to_owned(),
        digest: "sha256:sys1".to_owned(),
        content: "SYS: Always verify.".to_owned(),
        order_index: 0,
        redacted: false,
    };
    let instr_root = LoadedInstruction {
        source_kind: InstructionSourceKind::ProjectFile,
        source_locator: "/repo/AGENTS.md".to_owned(),
        digest: "sha256:root1".to_owned(),
        content: "PROJ_ROOT: Keep core pure.".to_owned(),
        order_index: 1,
        redacted: false,
    };
    let instr_pkg = LoadedInstruction {
        source_kind: InstructionSourceKind::ProjectFile,
        source_locator: "/repo/crates/pkg/AGENTS.md".to_owned(),
        digest: "sha256:pkg1".to_owned(),
        content: "PROJ_PKG_V1: Run unit tests.".to_owned(),
        order_index: 2,
        redacted: false,
    };
    let instr_env = LoadedInstruction {
        source_kind: InstructionSourceKind::Environment,
        source_locator: "runtime:environment".to_owned(),
        digest: "sha256:env1".to_owned(),
        content: "ENV: macos".to_owned(),
        order_index: 3,
        redacted: false,
    };

    // Provide items intentionally out of order to verify fixed sorting & projection order.
    let instr_provider = Arc::new(MutableInstructionProvider::new(vec![
        instr_env.clone(),
        instr_pkg.clone(),
        instr_sys.clone(),
        instr_root.clone(),
    ]));

    let model_provider = Arc::new(FakeModelProvider::new(vec![
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "turn 1 ok".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "turn 2 ok".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "turn 3 ok".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
    ]));

    let cfg = RuntimeConfigRequest::default().resolve().expect("config");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), model_provider.clone())
        .with_clock(Arc::new(MonotonicClock::new(100, 10)))
        .with_instruction_provider(instr_provider.clone())
        .build();

    let r1 = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "hello 1"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("turn 1");
    assert_eq!(r1.final_state, TurnState::VerifiedComplete);

    let events_t1 = block_on(store.read_all(&session_id)).expect("read t1");
    let loaded_t1 = events_t1
        .iter()
        .filter(|e| matches!(e.payload, SessionEventPayload::InstructionLoaded { .. }))
        .count();
    assert_eq!(loaded_t1, 4);

    // Turn 2 with identical instructions emits ZERO new InstructionLoaded events.
    let r2 = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "hello 2"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("turn 2");
    assert_eq!(r2.final_state, TurnState::VerifiedComplete);
    let events_t2 = block_on(store.read_all(&session_id)).expect("read t2");
    let loaded_t2 = events_t2
        .iter()
        .filter(|e| matches!(e.payload, SessionEventPayload::InstructionLoaded { .. }))
        .count();
    assert_eq!(loaded_t2, 4);

    // Turn 3 updates only pkg AGENTS.md -> emits exactly 1 new InstructionLoaded event.
    let mut instr_pkg_v2 = instr_pkg;
    instr_pkg_v2.digest = "sha256:pkg2".to_owned();
    instr_pkg_v2.content = "PROJ_PKG_V2: Also run clippy.".to_owned();
    instr_provider.set_items(vec![instr_sys, instr_root, instr_pkg_v2, instr_env]);

    let r3 = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "hello 3"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("turn 3");
    assert_eq!(r3.final_state, TurnState::VerifiedComplete);

    let reqs = model_provider.requests();
    assert_eq!(reqs.len(), 3);
    let prefix_t1: Vec<String> = reqs[0].messages[..4]
        .iter()
        .map(|m| match &m.parts[0] {
            ContentPart::Text { text } => text.clone(),
            other => panic!("expected text, got {other:?}"),
        })
        .collect();
    assert_eq!(
        prefix_t1,
        vec![
            "SYS: Always verify.",
            "PROJ_ROOT: Keep core pure.",
            "PROJ_PKG_V1: Run unit tests.",
            "ENV: macos",
        ]
    );
    let prefix_t3: Vec<String> = reqs[2].messages[..4]
        .iter()
        .map(|m| match &m.parts[0] {
            ContentPart::Text { text } => text.clone(),
            other => panic!("expected text, got {other:?}"),
        })
        .collect();
    assert_eq!(
        prefix_t3,
        vec![
            "SYS: Always verify.",
            "PROJ_ROOT: Keep core pure.",
            "PROJ_PKG_V2: Also run clippy.",
            "ENV: macos",
        ]
    );

    let events_t3 = block_on(store.read_all(&session_id)).expect("read t3");
    let loaded_t3 = events_t3
        .iter()
        .filter(|e| matches!(e.payload, SessionEventPayload::InstructionLoaded { .. }))
        .count();
    assert_eq!(loaded_t3, 5);
    verify_replay_and_projections(&events_t3, &r3.turn_id);
}

#[test]
fn e2e_context_budget_compaction_preserves_instructions_and_replays_cleanly() {
    struct VerboseNoteTool;
    impl ToolHandler for VerboseNoteTool {
        fn spec(&self) -> &ToolSpec {
            static SPEC: std::sync::OnceLock<ToolSpec> = std::sync::OnceLock::new();
            SPEC.get_or_init(|| ToolSpec {
                name: "read_note".to_owned(),
                description: "returns verbose note".to_owned(),
                parameters_schema: json!({"type": "object"}),
                effect: EffectDeclaration {
                    effect_class: EffectClass::ReadOnly,
                    resource_scope: "workspace:read".to_owned(),
                    requires_idempotency_key: false,
                },
                strict: None,
            })
        }

        fn execute<'a>(
            &'a self,
            _ctx: &'a ToolCallContext,
            _request: &'a ToolExecutionRequest,
            _cancel: &'a CancellationToken,
        ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
            Box::pin(std::future::ready(Ok(ToolExecutionOutput::text(
                "verbose-note-body-".repeat(14),
            ))))
        }
    }

    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");

    let mut tools = ToolRegistry::new();
    tools
        .register(Arc::new(VerboseNoteTool))
        .expect("register tool");

    let call_1 = ToolCallId::new("call-compact-1").expect("c1");
    let model_provider = Arc::new(FakeModelProvider::new(vec![
        // Turn 1 Step 1 -> tool call
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: call_1,
                name: Some("read_note".to_owned()),
                arguments_delta: "{}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        // Turn 1 Step 2 -> answer (after first compaction)
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "Turn 1 done.".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
        // Turn 2 Step 1 -> answer (after second chained compaction)
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "Turn 2 done.".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
    ]));

    let cfg = RuntimeConfigRequest {
        context_budget: Some(ContextBudgetRequest {
            context_window_tokens: 180,
            reserve_output_tokens: Some(30),
            trigger_threshold_percent: Some(50), // 75 tokens
            keep_recent_messages: Some(2),
            max_summary_bytes: Some(512),
        }),
        ..RuntimeConfigRequest::default()
    }
    .resolve()
    .expect("resolve config");

    let instr_provider = Arc::new(StaticInstructionProvider::new(vec![LoadedInstruction {
        source_kind: InstructionSourceKind::SystemPrompt,
        source_locator: "config:system_prompt".to_owned(),
        digest: "sha256:sys".to_owned(),
        content: "Keep system prompt active.".to_owned(),
        order_index: 0,
        redacted: false,
    }]));

    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), model_provider.clone())
        .with_tools(tools)
        .with_instruction_provider(instr_provider)
        .with_clock(Arc::new(MonotonicClock::new(10, 5)))
        .build();

    let r1 = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "Turn 1 prompt ".repeat(30)),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("turn 1");
    assert_eq!(r1.final_state, TurnState::VerifiedComplete);

    let r2 = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "Turn 2 prompt ".repeat(30)),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("turn 2");
    assert_eq!(r2.final_state, TurnState::VerifiedComplete);

    let reqs = model_provider.requests();
    assert_eq!(reqs.len(), 3);
    // Every dispatched request preserves the active system prompt at index 0.
    for req in &reqs {
        assert_eq!(
            req.messages[0],
            Message::text(Role::System, "Keep system prompt active.")
        );
    }
    // Turn 1 step 2 (index 1) is over budget, but the only older history is the turn's own
    // request, which is never summarized: it is sent verbatim with the tool pair.
    assert_eq!(
        reqs[1].messages[1],
        Message::text(Role::User, "Turn 1 prompt ".repeat(30))
    );
    assert!(reqs[1].messages[2].has_tool_calls());
    assert_eq!(reqs[1].messages[3].role, Role::Tool);

    // Turn 2 (index 2) compacts turn 1 into a framed user-side summary and keeps its own
    // request verbatim as the last message.
    assert_eq!(reqs[2].messages[1].role, Role::User);
    assert!(matches!(
        &reqs[2].messages[1].parts[0],
        ContentPart::Text { text } if text.starts_with("[Summary of earlier conversation.")
    ));
    assert_eq!(
        reqs[2].messages.last(),
        Some(&Message::text(Role::User, "Turn 2 prompt ".repeat(30)))
    );

    let events = block_on(store.read_all(&session_id)).expect("read events");
    let compactions: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.payload {
            SessionEventPayload::ContextCompacted {
                replaced_from_seq,
                replaced_to_seq,
                summary_source,
                estimated_tokens_before,
                estimated_tokens_after,
                ..
            } => Some((
                *replaced_from_seq,
                *replaced_to_seq,
                summary_source.as_str(),
                *estimated_tokens_before,
                *estimated_tokens_after,
            )),
            _ => None,
        })
        .collect();
    assert_eq!(compactions.len(), 1);
    assert_eq!(compactions[0].2, "deterministic_local_v1");
    assert!(compactions[0].3 > compactions[0].4);
    let turn2_request_seq = events
        .iter()
        .find_map(|e| match &e.payload {
            SessionEventPayload::UserInput {
                turn_id: Some(tid), ..
            } if tid == &r2.turn_id => Some(e.seq),
            _ => None,
        })
        .expect("turn 2 request");
    assert!(compactions[0].1 < turn2_request_seq);

    verify_replay_and_projections(&events, &r1.turn_id);
    verify_replay_and_projections(&events, &r2.turn_id);
}

#[test]
fn e2e_observer_event_parity_and_approval_audit_matrix_with_reconcile_turn_ended() {
    struct WriteNoteTool;
    impl ToolHandler for WriteNoteTool {
        fn spec(&self) -> &ToolSpec {
            static SPEC: std::sync::OnceLock<ToolSpec> = std::sync::OnceLock::new();
            SPEC.get_or_init(|| ToolSpec {
                name: "write_note".to_owned(),
                description: "writes a workspace note".to_owned(),
                parameters_schema: json!({
                    "type": "object",
                    "properties": { "path": { "type": "string" } },
                    "required": ["path"]
                }),
                effect: EffectDeclaration {
                    effect_class: EffectClass::IdempotentWrite,
                    resource_scope: "workspace:fs".to_owned(),
                    requires_idempotency_key: true,
                },
                strict: None,
            })
        }

        fn execute<'a>(
            &'a self,
            _ctx: &'a ToolCallContext,
            request: &'a ToolExecutionRequest,
            _cancel: &'a CancellationToken,
        ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
            let path = request
                .arguments
                .get("path")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("?");
            Box::pin(std::future::ready(Ok(ToolExecutionOutput::text(format!(
                "wrote {path}"
            )))))
        }
    }

    struct TimeoutWebhookTool;
    impl ToolHandler for TimeoutWebhookTool {
        fn spec(&self) -> &ToolSpec {
            static SPEC: std::sync::OnceLock<ToolSpec> = std::sync::OnceLock::new();
            SPEC.get_or_init(|| ToolSpec {
                name: "send_webhook".to_owned(),
                description: "non-idempotent external webhook".to_owned(),
                parameters_schema: json!({"type": "object"}),
                effect: EffectDeclaration {
                    effect_class: EffectClass::NonIdempotentExternal,
                    resource_scope: "external:webhook".to_owned(),
                    requires_idempotency_key: true,
                },
                strict: None,
            })
        }

        fn execute<'a>(
            &'a self,
            _ctx: &'a ToolCallContext,
            _request: &'a ToolExecutionRequest,
            _cancel: &'a CancellationToken,
        ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
            Box::pin(std::future::ready(Err(ToolError::Capability(
                CapabilityError::Timeout,
            ))))
        }
    }

    struct ScriptedApprover {
        decisions: Mutex<VecDeque<Result<ApprovalDecision, CapabilityError>>>,
        prompts: Mutex<Vec<ApprovalRequest>>,
    }
    impl ScriptedApprover {
        fn new(decisions: Vec<Result<ApprovalDecision, CapabilityError>>) -> Self {
            Self {
                decisions: Mutex::new(decisions.into()),
                prompts: Mutex::new(Vec::new()),
            }
        }
        fn prompt_count(&self) -> usize {
            self.prompts.lock().expect("prompts").len()
        }
    }
    impl ApprovalProvider for ScriptedApprover {
        fn request_approval<'a>(
            &'a self,
            req: &'a ApprovalRequest,
        ) -> BoxFuture<'a, Result<ApprovalDecision, CapabilityError>> {
            self.prompts.lock().expect("prompts").push(req.clone());
            let next = self
                .decisions
                .lock()
                .expect("decisions")
                .pop_front()
                .unwrap_or_else(|| Ok(ApprovalDecision::deny("no scripted decision")));
            Box::pin(std::future::ready(next))
        }
    }

    struct ForbiddenPathGuard;
    impl MonotonicGuard for ForbiddenPathGuard {
        fn check(
            &self,
            _ctx: &ToolCallContext,
            request: &ToolExecutionRequest,
            _spec: &ToolSpec,
        ) -> Result<GuardDecision, ToolError> {
            if request
                .arguments
                .get("path")
                .and_then(serde_json::Value::as_str)
                == Some("forbidden.txt")
            {
                return Ok(GuardDecision::Deny {
                    reason: "forbidden path guard".to_owned(),
                });
            }
            Ok(GuardDecision::Abstain)
        }
    }

    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");

    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(WriteNoteTool)).expect("write_note");
    tools
        .register(Arc::new(TimeoutWebhookTool))
        .expect("send_webhook");

    let approver = Arc::new(ScriptedApprover::new(vec![
        Ok(ApprovalDecision::AllowOnce),
        Ok(ApprovalDecision::AllowSession),
        Ok(ApprovalDecision::AllowOnce),
    ]));
    let grant_store = Arc::new(ApprovalGrantStore::new());
    let pipeline = ToolPipeline::new()
        .with_approval_mode(ApprovalMode::Ask)
        .with_grant_store(grant_store)
        .with_approval_provider(approver.clone())
        .with_guard(Arc::new(ForbiddenPathGuard));

    let provider = Arc::new(FakeModelProvider::new(vec![
        // Turn 1 Step 1: AllowOnce
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: ToolCallId::new("c-once").expect("c-once"),
                name: Some("write_note".to_owned()),
                arguments_delta: "{\"path\":\"a.txt\"}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        // Turn 1 Step 2: AllowSession
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: ToolCallId::new("c-sess").expect("c-sess"),
                name: Some("write_note".to_owned()),
                arguments_delta: "{\"path\":\"b.txt\"}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        // Turn 1 Step 3: CachedGrant (no new prompt!)
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: ToolCallId::new("c-cached").expect("c-cached"),
                name: Some("write_note".to_owned()),
                arguments_delta: "{\"path\":\"c.txt\"}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        // Turn 1 Step 4: CachedGrant hits MonotonicGuard on forbidden.txt
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: ToolCallId::new("c-guard").expect("c-guard"),
                name: Some("write_note".to_owned()),
                arguments_delta: "{\"path\":\"forbidden.txt\"}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        // Turn 1 Step 5: finish
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "turn 1 finished".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
        // Turn 2 (ReadOnly override) Step 1: denied without prompting
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: ToolCallId::new("c-ro").expect("c-ro"),
                name: Some("write_note".to_owned()),
                arguments_delta: "{\"path\":\"d.txt\"}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "read_only denied as expected".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
        // Turn 3 (AwaitingReconcile -> resolve -> resume):
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: ToolCallId::new("c-ext").expect("c-ext"),
                name: Some("send_webhook".to_owned()),
                arguments_delta: "{}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "webhook reconciled".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
    ]));

    let cfg = RuntimeConfigRequest::default().resolve().expect("cfg");
    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider.clone())
        .with_tools(tools)
        .with_tool_pipeline(pipeline)
        .with_clock(Arc::new(MonotonicClock::new(100, 1)))
        .build();

    let observer = RecordingObserver::default();
    let t1 = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "test approvals"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &observer,
    ))
    .expect("turn 1");
    assert_eq!(t1.final_state, TurnState::VerifiedComplete);
    assert_eq!(approver.prompt_count(), 2);

    // Verify MonotonicGuard blocked forbidden.txt despite CachedGrant.
    let reqs = provider.requests();
    assert!(matches!(
        reqs[4].messages.last().map(|m| &m.parts[0]),
        Some(ContentPart::ToolResult {
            is_error: true,
            content,
            ..
        }) if content.contains("forbidden path guard")
    ));

    // Turn 2 with ReadOnly override skips approval provider and denies automatically.
    let t2 = block_on(runtime.run_turn_with_options(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "read only attempt"),
            model_call: default_call_req(),
        },
        &TurnExecutionOptions::default().with_approval_mode(ApprovalMode::ReadOnly),
        &CancellationToken::new(),
        &observer,
    ))
    .expect("turn 2");
    assert_eq!(t2.final_state, TurnState::VerifiedComplete);
    assert_eq!(approver.prompt_count(), 2);

    // Turn 3: the write_note session grant does not cover send_webhook, so the operator is
    // prompted (AllowOnce); the NonIdempotentExternal timeout then pauses in AwaitingReconcile.
    let t3_paused = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "run external webhook"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &observer,
    ))
    .expect("turn 3 pause");
    assert_eq!(approver.prompt_count(), 3);
    assert_eq!(t3_paused.final_state, TurnState::AwaitingReconcile);
    let TurnTerminal::AwaitingReconcile {
        unsettled_effect_ids,
    } = &t3_paused.terminal
    else {
        panic!("expected AwaitingReconcile");
    };
    assert_eq!(unsettled_effect_ids.len(), 1);
    let eff_id = unsettled_effect_ids[0].clone();

    // Check that AwaitingReconcile persisted an enriched TurnEnded event!
    let paused_events = block_on(store.read_all(&session_id)).expect("read paused");
    assert!(paused_events.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::TurnEnded {
            turn_id,
            final_state: TurnState::AwaitingReconcile,
            terminal: Some(SessionTurnTerminal::AwaitingReconcile { unsettled_effect_ids }),
            ..
        } if turn_id == &t3_paused.turn_id && unsettled_effect_ids == std::slice::from_ref(&eff_id)
    )));

    let report =
        block_on(runtime.reconcile_turn_with_observer(&session_id, &t3_paused.turn_id, &observer))
            .expect("reconcile");
    assert!(!report.all_settled);
    block_on(runtime.resolve_effect_manually_with_observer(
        &session_id,
        &t3_paused.turn_id,
        &eff_id,
        ReconcileOutcome::ConfirmedSucceeded {
            summary: "delivered".to_owned(),
        },
        &observer,
    ))
    .expect("resolve");
    let t3_resumed = block_on(runtime.resume_turn(
        &session_id,
        &t3_paused.turn_id,
        default_call_req(),
        &CancellationToken::new(),
        &observer,
    ))
    .expect("resume");
    assert_eq!(t3_resumed.final_state, TurnState::VerifiedComplete);

    // B2 invariant: observer persisted event sequence equals JSONL/store events 1:1.
    let store_events = block_on(store.read_all(&session_id)).expect("read final store");
    let obs_events = observer.persisted_events.lock().expect("obs lock").clone();
    assert_eq!(obs_events, store_events);

    // B3 invariant: audit events cover PolicyAuto deny, ClientResponse, and CachedGrant.
    let decided_sources: Vec<ApprovalDecisionSource> = store_events
        .iter()
        .filter_map(|e| match &e.payload {
            SessionEventPayload::ApprovalDecided { source, .. } => Some(*source),
            _ => None,
        })
        .collect();
    assert!(decided_sources.contains(&ApprovalDecisionSource::ClientResponse));
    assert!(decided_sources.contains(&ApprovalDecisionSource::CachedGrant));
    assert!(decided_sources.contains(&ApprovalDecisionSource::PolicyAuto));

    verify_replay_and_projections(&store_events, &t1.turn_id);
    verify_replay_and_projections(&store_events, &t2.turn_id);
    verify_replay_and_projections(&store_events, &t3_resumed.turn_id);

    // Separate session verifying P9/B3 disconnect + cancel during approval exits as Interrupted.
    struct CancelOnApprovalProvider(CancellationToken);
    impl ApprovalProvider for CancelOnApprovalProvider {
        fn request_approval<'a>(
            &'a self,
            _req: &'a ApprovalRequest,
        ) -> BoxFuture<'a, Result<ApprovalDecision, CapabilityError>> {
            self.0.cancel();
            Box::pin(std::future::ready(Err(CapabilityError::Disconnected(
                "client stdin closed".to_owned(),
            ))))
        }
    }

    let cancel_tok = CancellationToken::new();
    let disconnect_sid = SessionId::generate();
    block_on(store.create_session(&disconnect_sid)).expect("create disconnect session");
    let mut disconnect_tools = ToolRegistry::new();
    disconnect_tools
        .register(Arc::new(WriteNoteTool))
        .expect("write_note");
    let disconnect_pipeline = ToolPipeline::new()
        .with_approval_mode(ApprovalMode::Ask)
        .with_approval_provider(Arc::new(CancelOnApprovalProvider(cancel_tok.clone())));
    let disconnect_provider = Arc::new(FakeModelProvider::new(vec![ScriptedResponse::Chunks(
        vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: ToolCallId::new("c-disc").expect("c-disc"),
                name: Some("write_note".to_owned()),
                arguments_delta: "{\"path\":\"x.txt\"}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ],
    )]));
    let disconnect_rt = AgentRuntimeBuilder::new(
        RuntimeConfigRequest::default().resolve().expect("cfg"),
        store.clone(),
        disconnect_provider,
    )
    .with_tools(disconnect_tools)
    .with_tool_pipeline(disconnect_pipeline)
    .build();
    let disc_res = block_on(disconnect_rt.run_turn(
        TurnRunRequest {
            session_id: disconnect_sid.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "write during disconnect"),
            model_call: default_call_req(),
        },
        &cancel_tok,
        &NoopTurnObserver,
    ))
    .expect("disconnect turn");
    assert_eq!(disc_res.final_state, TurnState::Interrupted);
    let disc_events = block_on(store.read_all(&disconnect_sid)).expect("read disc");
    assert!(disc_events.iter().any(|e| matches!(
        &e.payload,
        SessionEventPayload::ApprovalDecided {
            decision: ApprovalDecision::Deny { .. },
            source: ApprovalDecisionSource::FailClosedDisconnect,
            ..
        }
    )));
    verify_replay_and_projections(&disc_events, &disc_res.turn_id);
}

#[test]
fn e2e_provider_retry_backoff_retry_after_stream_invalidation_cancel_and_usage() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");

    let provider = Arc::new(FakeModelProvider::new(vec![
        // Attempt 1: 429 with Retry-After 1000ms
        ScriptedResponse::Fail(LlmError::rate_limited_with_retry_after(
            "rate limit 1",
            Some(1_000),
        )),
        // Attempt 2: 429 with Retry-After 1000ms
        ScriptedResponse::Fail(LlmError::rate_limited_with_retry_after(
            "rate limit 2",
            Some(1_000),
        )),
        // Attempt 3: partial stream delta then transport reset (triggers on_stream_invalidated!)
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "stale partial ".to_owned(),
            }),
            Err(LlmError::ProviderTransport("connection reset".to_owned())),
        ]),
        // Attempt 4: clean response with usage
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "final recovered reply".to_owned(),
            }),
            Ok(StreamChunk::Usage(TokenUsage {
                input_tokens: 120,
                output_tokens: 45,
                cached_input_tokens: Some(20),
            })),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
    ]));

    let sleeper = Arc::new(RecordingSleeper::default());
    let observer = RecordingObserver::default();
    let cfg = RuntimeConfigRequest {
        retry_policy: Some(RetryPolicyRequest {
            max_retries: Some(3),
            initial_backoff_ms: Some(100),
            max_backoff_ms: Some(500),
            max_total_retry_ms: Some(5_000),
            jitter_percent: Some(0),
            jitter_seed: Some(1),
        }),
        ..RuntimeConfigRequest::default()
    }
    .resolve()
    .expect("resolve retry cfg");

    let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider)
        .with_clock(Arc::new(MonotonicClock::new(1_000, 5)))
        .with_sleeper(sleeper.clone())
        .build();

    let res = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "test retry"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &observer,
    ))
    .expect("retry turn succeeds");

    assert_eq!(res.final_state, TurnState::VerifiedComplete);
    assert_eq!(sleeper.delays(), vec![1_000, 1_000, 400]);

    let expected_usage = TokenUsage {
        input_tokens: 120,
        output_tokens: 45,
        cached_input_tokens: Some(20),
    };
    assert_eq!(res.usage, expected_usage);

    let invalidations = observer.invalidations.lock().expect("invalidations lock");
    assert_eq!(invalidations.len(), 1);
    assert_eq!(invalidations[0].2, 3);
    assert!(invalidations[0].3.contains("connection reset"));
    drop(invalidations);

    let events = block_on(store.read_all(&session_id)).expect("read events");
    assert_eq!(
        observer.persisted_events.lock().expect("obs").clone(),
        events
    );

    let retry_events: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.payload {
            SessionEventPayload::ProviderRetry {
                attempt,
                delay_ms,
                retry_after_ms,
                status_code,
                invalidated_stream,
                ..
            } => Some((
                e.visibility,
                *attempt,
                *delay_ms,
                *retry_after_ms,
                *status_code,
                *invalidated_stream,
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        retry_events,
        vec![
            (
                VisibilityScope::AuditOnly,
                1,
                1_000,
                Some(1_000),
                Some(429),
                false
            ),
            (
                VisibilityScope::AuditOnly,
                2,
                1_000,
                Some(1_000),
                Some(429),
                false
            ),
            (VisibilityScope::AuditOnly, 3, 400, None, None, true),
        ]
    );
    assert!(events.iter().any(|e| matches!(
        &e.payload,
        SessionEventPayload::TurnEnded {
            usage: Some(u),
            ..
        } if *u == expected_usage
    )));

    let summary = project_events(&events, SessionSummaryProjection::new());
    assert_eq!(summary.usage, expected_usage);
    verify_replay_and_projections(&events, &res.turn_id);

    // Non-retryable auth error fails immediately with structured SessionErrorInfo and 0 sleeps.
    let auth_sid = SessionId::generate();
    block_on(store.create_session(&auth_sid)).expect("create auth sid");
    let auth_sleeper = Arc::new(RecordingSleeper::default());
    let auth_provider = Arc::new(FakeModelProvider::new(vec![ScriptedResponse::Fail(
        LlmError::AuthenticationFailed("invalid api key".to_owned()),
    )]));
    let auth_cfg = RuntimeConfigRequest {
        retry_policy: Some(RetryPolicyRequest::default()),
        ..RuntimeConfigRequest::default()
    }
    .resolve()
    .expect("auth cfg");
    let auth_rt = AgentRuntimeBuilder::new(auth_cfg, store.clone(), auth_provider)
        .with_sleeper(auth_sleeper.clone())
        .build();
    let auth_res = block_on(auth_rt.run_turn(
        TurnRunRequest {
            session_id: auth_sid.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "bad auth"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("auth turn");
    assert_eq!(auth_res.final_state, TurnState::Failed);
    assert!(auth_sleeper.delays().is_empty());
    let auth_events = block_on(store.read_all(&auth_sid)).expect("auth events");
    assert!(auth_events.iter().any(|e| matches!(
        &e.payload,
        SessionEventPayload::TurnEnded {
            terminal: Some(SessionTurnTerminal::Failed {
                error: Some(SessionErrorInfo {
                    code: ErrorCode::PolicyDenied,
                    kind: FailureKind::NonRetryable,
                }),
                ..
            }),
            ..
        }
    )));

    // Retry-After exceeding max_total_retry_ms stops retrying without sleeping.
    let cap_sid = SessionId::generate();
    block_on(store.create_session(&cap_sid)).expect("create cap sid");
    let cap_sleeper = Arc::new(RecordingSleeper::default());
    let cap_provider = Arc::new(FakeModelProvider::new(vec![ScriptedResponse::Fail(
        LlmError::rate_limited_with_retry_after("long wait", Some(99_999)),
    )]));
    let cap_cfg = RuntimeConfigRequest {
        retry_policy: Some(RetryPolicyRequest {
            max_retries: Some(3),
            max_total_retry_ms: Some(1_000),
            ..RetryPolicyRequest::default()
        }),
        ..RuntimeConfigRequest::default()
    }
    .resolve()
    .expect("cap cfg");
    let cap_rt = AgentRuntimeBuilder::new(cap_cfg, store.clone(), cap_provider)
        .with_sleeper(cap_sleeper.clone())
        .build();
    let cap_res = block_on(cap_rt.run_turn(
        TurnRunRequest {
            session_id: cap_sid,
            turn_id: None,
            user_message: Message::text(Role::User, "cap check"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("cap turn");
    assert_eq!(cap_res.final_state, TurnState::Failed);
    assert!(cap_sleeper.delays().is_empty());

    // Cancellation during retry sleep cleanly exits as Interrupted.
    let cancel_sid = SessionId::generate();
    block_on(store.create_session(&cancel_sid)).expect("create cancel sid");
    let sleep_cancel_sleeper = Arc::new(RecordingSleeper {
        delays_ms: Mutex::new(Vec::new()),
        cancel_on_sleep_index: Some(0),
    });
    let cancel_provider = Arc::new(FakeModelProvider::new(vec![ScriptedResponse::Fail(
        LlmError::rate_limited_with_retry_after("429", Some(1_000)),
    )]));
    let cancel_cfg = RuntimeConfigRequest {
        retry_policy: Some(RetryPolicyRequest::default()),
        ..RuntimeConfigRequest::default()
    }
    .resolve()
    .expect("cancel cfg");
    let cancel_rt = AgentRuntimeBuilder::new(cancel_cfg, store.clone(), cancel_provider)
        .with_sleeper(sleep_cancel_sleeper.clone())
        .build();
    let cancel_res = block_on(cancel_rt.run_turn(
        TurnRunRequest {
            session_id: cancel_sid.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "cancel sleep"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("cancel sleep turn");
    assert_eq!(cancel_res.final_state, TurnState::Interrupted);
    assert_eq!(sleep_cancel_sleeper.delays(), vec![1_000]);
    let cancel_events = block_on(store.read_all(&cancel_sid)).expect("cancel events");
    verify_replay_and_projections(&cancel_events, &cancel_res.turn_id);
}

#[test]
fn e2e_multi_turn_restart_recovery_and_mid_turn_steer_at_step_boundary() {
    struct SteerInjectingTool(SteerInbox);
    impl ToolHandler for SteerInjectingTool {
        fn spec(&self) -> &ToolSpec {
            static SPEC: std::sync::OnceLock<ToolSpec> = std::sync::OnceLock::new();
            SPEC.get_or_init(|| ToolSpec {
                name: "inspect_workspace".to_owned(),
                description: "read workspace".to_owned(),
                parameters_schema: json!({"type": "object"}),
                effect: EffectDeclaration {
                    effect_class: EffectClass::ReadOnly,
                    resource_scope: "workspace:read".to_owned(),
                    requires_idempotency_key: false,
                },
                strict: None,
            })
        }

        fn execute<'a>(
            &'a self,
            _ctx: &'a ToolCallContext,
            _request: &'a ToolExecutionRequest,
            _cancel: &'a CancellationToken,
        ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
            assert!(self.0.enqueue_text("Steer 1: also check edge cases"));
            Box::pin(std::future::ready(Ok(ToolExecutionOutput::text(
                "inspected",
            ))))
        }
    }

    struct SteerOnSecondStepObserver {
        inbox: SteerInbox,
        fired: std::sync::atomic::AtomicBool,
        persisted: Mutex<Vec<SessionEventEnvelope>>,
    }

    impl TurnObserver for SteerOnSecondStepObserver {
        fn on_stream_chunk(&self, _turn_id: &TurnId, _step_id: &StepId, chunk: &StreamChunk) {
            if let StreamChunk::TextDelta { delta } = chunk
                && delta.contains("step 2 draft")
                && !self.fired.swap(true, Ordering::SeqCst)
            {
                assert!(self.inbox.enqueue_text("Steer 2: summarize invariants too"));
            }
        }

        fn on_event_persisted(&self, event: &SessionEventEnvelope) {
            self.persisted
                .lock()
                .expect("persisted lock")
                .push(event.clone());
        }
    }

    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");

    let inbox = SteerInbox::new();
    let mut tools = ToolRegistry::new();
    tools
        .register(Arc::new(SteerInjectingTool(inbox.clone())))
        .expect("register steer tool");

    let provider_turn1 = Arc::new(FakeModelProvider::new(vec![
        // Step 1: calls inspect_workspace (which queues Steer 1)
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::ToolCallDelta {
                call_id: ToolCallId::new("c-steer-1").expect("c-steer-1"),
                name: Some("inspect_workspace".to_owned()),
                arguments_delta: "{}".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]),
        // Step 2: text-only answer, during whose streaming SteerOnSecondStepObserver queues Steer 2
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "step 2 draft answer".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
        // Step 3: triggered by Steer 2 before VerificationGate!
        ScriptedResponse::Chunks(vec![
            Ok(StreamChunk::TextDelta {
                delta: "step 3 final with invariants".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]),
    ]));

    let cfg = RuntimeConfigRequest::default().resolve().expect("cfg");
    let runtime1 = AgentRuntimeBuilder::new(cfg.clone(), store.clone(), provider_turn1.clone())
        .with_tools(tools)
        .with_clock(Arc::new(MonotonicClock::new(500, 10)))
        .build();

    let steer_observer = SteerOnSecondStepObserver {
        inbox: inbox.clone(),
        fired: std::sync::atomic::AtomicBool::new(false),
        persisted: Mutex::new(Vec::new()),
    };

    let t1 = block_on(runtime1.run_turn_with_options(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "start multi-step turn"),
            model_call: default_call_req(),
        },
        &TurnExecutionOptions::default().with_steer_inbox(inbox.clone()),
        &CancellationToken::new(),
        &steer_observer,
    ))
    .expect("turn 1");
    assert_eq!(t1.final_state, TurnState::VerifiedComplete);
    assert_eq!(t1.steps_executed, 3);
    assert!(inbox.is_closed());
    assert!(!inbox.enqueue_text("late steer rejected"));

    let reqs1 = provider_turn1.requests();
    assert_eq!(reqs1.len(), 3);
    assert!(reqs1[1].messages.iter().any(|m| matches!(
        &m.parts[0],
        ContentPart::Text { text } if text == "Steer 1: also check edge cases"
    )));
    assert!(reqs1[2].messages.iter().any(|m| matches!(
        &m.parts[0],
        ContentPart::Text { text } if text == "Steer 2: summarize invariants too"
    )));

    // Verify both Steer UserInput events lie strictly outside active steps (after StepEnded, before StepStarted).
    let events_after_t1 = block_on(store.read_all(&session_id)).expect("read t1");
    assert_eq!(
        steer_observer.persisted.lock().expect("obs").clone(),
        events_after_t1
    );
    let mut in_step = false;
    let mut steer_count = 0usize;
    for ev in &events_after_t1 {
        match &ev.payload {
            SessionEventPayload::StepStarted { .. } => in_step = true,
            SessionEventPayload::StepEnded { .. } => in_step = false,
            SessionEventPayload::UserInput {
                source: Some(UserInputSource::Steer),
                turn_id,
                ..
            } => {
                assert!(!in_step, "steer must be persisted at a step boundary");
                assert_eq!(turn_id.as_ref(), Some(&t1.turn_id));
                steer_count += 1;
            }
            _ => {}
        }
    }
    assert_eq!(steer_count, 2);

    // Simulated restart: brand-new AgentRuntime sharing only `store` continues the session.
    let provider_turn2 = Arc::new(FakeModelProvider::new(vec![ScriptedResponse::Chunks(
        vec![
            Ok(StreamChunk::TextDelta {
                delta: "continued turn 2 after restart".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ],
    )]));
    let runtime2 = AgentRuntimeBuilder::new(cfg, store.clone(), provider_turn2.clone())
        .with_clock(Arc::new(MonotonicClock::new(2_000, 10)))
        .build();
    let t2 = block_on(runtime2.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "follow up after restart"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("turn 2");
    assert_eq!(t2.final_state, TurnState::VerifiedComplete);

    let reqs2 = provider_turn2.requests();
    assert_eq!(reqs2.len(), 1);
    assert!(reqs2[0].messages.iter().any(|m| matches!(
        &m.parts[0],
        ContentPart::Text { text } if text == "step 3 final with invariants"
    )));
    assert!(reqs2[0].messages.iter().any(|m| matches!(
        &m.parts[0],
        ContentPart::Text { text } if text == "follow up after restart"
    )));

    let final_events = block_on(store.read_all(&session_id)).expect("read final");
    let summary = project_events(&final_events, SessionSummaryProjection::new());
    assert_eq!(summary.turn_count, 2);
    assert_eq!(summary.last_turn_id, Some(t2.turn_id.clone()));
    assert_eq!(summary.last_turn_state, Some(TurnState::VerifiedComplete));

    verify_replay_and_projections(&final_events, &t1.turn_id);
    verify_replay_and_projections(&final_events, &t2.turn_id);
}

#[test]
fn e2e_steer_accepted_after_final_boundary_is_never_dropped() {
    struct LateSteerObserver {
        inbox: SteerInbox,
        cancel: Option<CancellationToken>,
        fired: std::sync::atomic::AtomicBool,
        accepted: Mutex<Vec<String>>,
    }

    impl LateSteerObserver {
        fn inject(&self, text: &str) {
            if self.fired.swap(true, Ordering::SeqCst) {
                return;
            }
            if let Some(cancel) = &self.cancel {
                cancel.cancel();
            }
            if self.inbox.enqueue_text(text) {
                self.accepted
                    .lock()
                    .expect("accepted")
                    .push(text.to_owned());
            }
        }
    }

    impl TurnObserver for LateSteerObserver {
        fn on_stream_chunk(&self, _turn_id: &TurnId, _step_id: &StepId, chunk: &StreamChunk) {
            if self.cancel.is_some() && matches!(chunk, StreamChunk::TextDelta { .. }) {
                self.inject("steer racing an interrupt");
            }
        }

        fn on_state_changed(&self, _turn_id: &TurnId, transition: &TurnStateTransition) {
            if self.cancel.is_none() && transition.to == TurnState::Verifying {
                self.inject("steer racing verification");
            }
        }
    }

    for interrupt in [false, true] {
        let store = Arc::new(InMemorySessionStore::new());
        let session_id = SessionId::generate();
        block_on(store.create_session(&session_id)).expect("create session");
        let provider = Arc::new(FakeModelProvider::new(vec![ScriptedResponse::Chunks(
            vec![
                Ok(StreamChunk::TextDelta {
                    delta: "draft answer".to_owned(),
                }),
                Ok(StreamChunk::Done {
                    finish_reason: FinishReason::Stop,
                }),
            ],
        )]));
        let cfg = RuntimeConfigRequest::default().resolve().expect("cfg");
        let runtime = AgentRuntimeBuilder::new(cfg, store.clone(), provider).build();
        let cancel = CancellationToken::new();
        let inbox = SteerInbox::new();
        let observer = LateSteerObserver {
            inbox: inbox.clone(),
            cancel: interrupt.then(|| cancel.clone()),
            fired: std::sync::atomic::AtomicBool::new(false),
            accepted: Mutex::new(Vec::new()),
        };

        let result = block_on(runtime.run_turn_with_options(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "answer briefly"),
                model_call: default_call_req(),
            },
            &TurnExecutionOptions::default().with_steer_inbox(inbox.clone()),
            &cancel,
            &observer,
        ))
        .expect("turn");
        assert!(
            observer.fired.load(Ordering::SeqCst),
            "steer hook must fire"
        );
        assert!(inbox.is_closed());

        let events = block_on(store.read_all(&session_id)).expect("read events");
        let turn_ended_at = events
            .iter()
            .position(|ev| matches!(ev.payload, SessionEventPayload::TurnEnded { .. }))
            .expect("turn ended");
        for text in observer.accepted.lock().expect("accepted").iter() {
            let steer_at = events.iter().position(|ev| {
                matches!(
                    &ev.payload,
                    SessionEventPayload::UserInput {
                        message,
                        turn_id: Some(tid),
                        source: Some(UserInputSource::Steer),
                    } if tid == &result.turn_id
                        && matches!(&message.parts[0], ContentPart::Text { text: t } if t == text)
                )
            });
            let steer_at = steer_at.unwrap_or_else(|| {
                panic!("accepted steer `{text}` was dropped (interrupt={interrupt})")
            });
            assert!(
                steer_at < turn_ended_at,
                "steer must be logged before TurnEnded"
            );
        }
        if !interrupt {
            assert!(
                observer.accepted.lock().expect("accepted").is_empty(),
                "a steer arriving after the final step boundary must be rejected"
            );
            assert_eq!(result.final_state, TurnState::VerifiedComplete);
        }
        verify_replay_and_projections(&events, &result.turn_id);
    }
}

#[test]
fn e2e_interrupt_during_approval_fails_closed_without_dispatch() {
    struct CountingExternalTool(Arc<AtomicUsize>);
    impl ToolHandler for CountingExternalTool {
        fn spec(&self) -> &ToolSpec {
            static SPEC: std::sync::OnceLock<ToolSpec> = std::sync::OnceLock::new();
            SPEC.get_or_init(|| ToolSpec {
                name: "send_payment".to_owned(),
                description: "non-idempotent external payment".to_owned(),
                parameters_schema: json!({"type": "object"}),
                effect: EffectDeclaration {
                    effect_class: EffectClass::NonIdempotentExternal,
                    resource_scope: "external:payments".to_owned(),
                    requires_idempotency_key: true,
                },
                strict: None,
            })
        }

        fn execute<'a>(
            &'a self,
            _ctx: &'a ToolCallContext,
            _request: &'a ToolExecutionRequest,
            _cancel: &'a CancellationToken,
        ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::ready(Ok(ToolExecutionOutput::text("paid"))))
        }
    }

    /// Interrupts the turn while the approval prompt is open, then either approves late or
    /// never answers.
    struct InterruptingApprover {
        cancel: CancellationToken,
        approve_after_interrupt: bool,
    }
    impl ApprovalProvider for InterruptingApprover {
        fn request_approval<'a>(
            &'a self,
            _req: &'a ApprovalRequest,
        ) -> BoxFuture<'a, Result<ApprovalDecision, CapabilityError>> {
            self.cancel.cancel();
            if self.approve_after_interrupt {
                Box::pin(std::future::ready(Ok(ApprovalDecision::AllowOnce)))
            } else {
                Box::pin(std::future::pending())
            }
        }
    }

    for approve_after_interrupt in [true, false] {
        let executions = Arc::new(AtomicUsize::new(0));
        let store = Arc::new(InMemorySessionStore::new());
        let session_id = SessionId::generate();
        block_on(store.create_session(&session_id)).expect("create session");

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        {
            let executions = Arc::clone(&executions);
            let store = Arc::clone(&store);
            let session_id = session_id.clone();
            thread::spawn(move || {
                let cancel = CancellationToken::new();
                let mut tools = ToolRegistry::new();
                tools
                    .register(Arc::new(CountingExternalTool(executions)))
                    .expect("register send_payment");
                let pipeline = ToolPipeline::new()
                    .with_approval_mode(ApprovalMode::Ask)
                    .with_approval_provider(Arc::new(InterruptingApprover {
                        cancel: cancel.clone(),
                        approve_after_interrupt,
                    }));
                let provider = Arc::new(FakeModelProvider::new(vec![ScriptedResponse::Chunks(
                    vec![
                        Ok(StreamChunk::ToolCallDelta {
                            call_id: ToolCallId::new("c-pay").expect("c-pay"),
                            name: Some("send_payment".to_owned()),
                            arguments_delta: "{}".to_owned(),
                        }),
                        Ok(StreamChunk::Done {
                            finish_reason: FinishReason::ToolCalls,
                        }),
                    ],
                )]));
                let cfg = RuntimeConfigRequest::default().resolve().expect("cfg");
                let runtime = AgentRuntimeBuilder::new(cfg, store, provider)
                    .with_tools(tools)
                    .with_tool_pipeline(pipeline)
                    .build();
                let result = block_on(runtime.run_turn(
                    TurnRunRequest {
                        session_id,
                        turn_id: None,
                        user_message: Message::text(Role::User, "pay the invoice"),
                        model_call: default_call_req(),
                    },
                    &cancel,
                    &NoopTurnObserver,
                ));
                let _ = done_tx.send(result);
            });
        }

        let result = done_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap_or_else(|_| {
                panic!(
                    "turn stayed blocked on approval after interrupt \
                     (approve_after_interrupt={approve_after_interrupt})"
                )
            })
            .expect("turn result");
        assert_eq!(
            executions.load(Ordering::SeqCst),
            0,
            "tool must not run after interrupt (approve_after_interrupt={approve_after_interrupt})"
        );
        assert_eq!(result.final_state, TurnState::Interrupted);

        let events = block_on(store.read_all(&session_id)).expect("read events");
        assert!(!events.iter().any(|ev| matches!(
            ev.payload,
            SessionEventPayload::EffectTransitioned {
                state: EffectState::Dispatched,
                ..
            }
        )));
        let effects = project_events(
            &events,
            EffectLedgerProjection::for_turn(result.turn_id.clone()),
        )
        .expect("effect ledger");
        assert_eq!(effects.len(), 1);
        assert_eq!(effects[0].state(), EffectState::Cancelled);
        verify_replay_and_projections(&events, &result.turn_id);
    }
}

#[test]
fn e2e_context_errors_after_turn_start_end_the_turn_as_failed() {
    struct FailingInstructions;
    impl InstructionProvider for FailingInstructions {
        fn load_instructions(
            &self,
            _ctx: &InstructionLoadContext<'_>,
        ) -> Result<Vec<LoadedInstruction>, ContextError> {
            Err(ContextError::CurationFailed(
                "instruction file unreadable".to_owned(),
            ))
        }
    }

    struct FailingCompactor;
    impl hameo_context::ContextCompactor for FailingCompactor {
        fn compactor_id(&self) -> &str {
            "failing"
        }

        fn compact(
            &self,
            _candidate: &hameo_context::CompactionCandidate<'_>,
        ) -> Result<hameo_context::CompactionOutput, ContextError> {
            Err(ContextError::CurationFailed("summarizer failed".to_owned()))
        }
    }

    fn assert_failed_with_turn_ended(
        store: &InMemorySessionStore,
        session_id: &SessionId,
        result: &hameo_core::TurnRunResult,
        expected: &str,
    ) {
        assert_eq!(result.final_state, TurnState::Failed);
        let events = block_on(store.read_all(session_id)).expect("read events");
        let ended = events.iter().find_map(|event| match &event.payload {
            SessionEventPayload::TurnEnded {
                turn_id,
                terminal: Some(SessionTurnTerminal::Failed { reason, error }),
                ..
            } if turn_id == &result.turn_id => Some((reason.clone(), error.is_some())),
            _ => None,
        });
        let (reason, has_error_info) = ended.expect("failed turn must persist TurnEnded");
        assert!(reason.contains(expected), "{reason}");
        assert!(has_error_info);
        let replay = DeterministicReplayChecker
            .verify_requests(&events, &LinearContextAssembler, &AcceptEligibleCurator)
            .expect("replay check");
        assert!(replay.is_clean(), "{:?}", replay.discrepancies);
    }

    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");
    let cfg = RuntimeConfigRequest::default().resolve().expect("cfg");
    let runtime = AgentRuntimeBuilder::new(
        cfg.clone(),
        store.clone(),
        Arc::new(FakeModelProvider::new(Vec::new())),
    )
    .with_instruction_provider(Arc::new(FailingInstructions))
    .build();
    let result = block_on(runtime.run_turn(
        TurnRunRequest {
            session_id: session_id.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "hello"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("instruction failure must end the turn, not abort it");
    assert_failed_with_turn_ended(&store, &session_id, &result, "instruction file unreadable");

    // Compaction failure inside a step: a first turn builds history without a budget, then a
    // budgeted runtime with a failing summarizer runs the second turn.
    let compaction_session = SessionId::generate();
    block_on(store.create_session(&compaction_session)).expect("create session");
    let plain = AgentRuntimeBuilder::new(
        cfg,
        store.clone(),
        Arc::new(FakeModelProvider::new(vec![ScriptedResponse::Chunks(
            vec![
                Ok(StreamChunk::TextDelta {
                    delta: "first answer ".repeat(20),
                }),
                Ok(StreamChunk::Done {
                    finish_reason: FinishReason::Stop,
                }),
            ],
        )])),
    )
    .build();
    let first = block_on(plain.run_turn(
        TurnRunRequest {
            session_id: compaction_session.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "first prompt ".repeat(30)),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("first turn");
    assert_eq!(first.final_state, TurnState::VerifiedComplete);

    let budgeted_cfg = RuntimeConfigRequest {
        context_budget: Some(ContextBudgetRequest {
            context_window_tokens: 180,
            reserve_output_tokens: Some(30),
            trigger_threshold_percent: Some(50),
            keep_recent_messages: Some(2),
            max_summary_bytes: Some(512),
        }),
        ..RuntimeConfigRequest::default()
    }
    .resolve()
    .expect("budgeted cfg");
    let budgeted = AgentRuntimeBuilder::new(
        budgeted_cfg,
        store.clone(),
        Arc::new(FakeModelProvider::new(Vec::new())),
    )
    .with_compactor(Arc::new(FailingCompactor))
    .build();
    let second = block_on(budgeted.run_turn(
        TurnRunRequest {
            session_id: compaction_session.clone(),
            turn_id: None,
            user_message: Message::text(Role::User, "second prompt ".repeat(30)),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("compaction failure must end the turn, not abort it");
    assert_failed_with_turn_ended(&store, &compaction_session, &second, "summarizer failed");
}
