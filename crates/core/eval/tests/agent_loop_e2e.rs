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
use hameo_context::ContextItemSource;
use hameo_context::LinearContextAssembler;
use hameo_core::AgentRuntimeBuilder;
use hameo_core::EngineError;
use hameo_core::NoopTurnObserver;
use hameo_core::RuntimeConfigRequest;
use hameo_core::StepCallPolicy;
use hameo_core::StepPolicyContext;
use hameo_core::StructuredOutputVerifier;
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
use hameo_llm::ToolResultPart;
use hameo_llm::VecModelStream;
use hameo_llm::normalize_strict_json_schema;
use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_protocol::EffectClass;
use hameo_protocol::EffectDeclaration;
use hameo_protocol::EffectState;
use hameo_protocol::MonotonicClock;
use hameo_protocol::ReconcileOutcome;
use hameo_protocol::SessionId;
use hameo_protocol::StepId;
use hameo_protocol::ToolCallId;
use hameo_protocol::TurnId;
use hameo_protocol::VerificationVerdict;
use hameo_session::InMemorySessionStore;
use hameo_session::SessionEventEnvelope;
use hameo_session::SessionEventPayload;
use hameo_session::SessionStore;
use hameo_session::VisibilityScope;
use hameo_session::project_events;
use hameo_tools::ActivatedToolsProjection;
use hameo_tools::ApprovalDecision;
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
}

impl TurnObserver for RecordingObserver {
    fn on_stream_chunk(&self, _turn_id: &TurnId, _step_id: &StepId, chunk: &StreamChunk) {
        self.chunks.lock().expect("chunks lock").push(chunk.clone());
    }

    fn on_state_changed(&self, _turn_id: &TurnId, transition: &TurnStateTransition) {
        self.transitions
            .lock()
            .expect("transitions lock")
            .push(transition.clone());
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
        Box::pin(std::future::ready(Ok(ApprovalDecision::AllowedOnce)))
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
            cross_model_reasoning: None,
            max_concurrent_read_only_tools: None,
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
            cross_model_reasoning: None,
            max_concurrent_read_only_tools: None,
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
        LlmError::RateLimited("HTTP 429: quota exceeded".to_owned()),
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
        cross_model_reasoning: None,
        max_concurrent_read_only_tools: None,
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
        Box::pin(std::future::ready(Ok(ApprovalDecision::AllowedOnce)))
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
        cross_model_reasoning: None,
        max_concurrent_read_only_tools: Some(2),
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
