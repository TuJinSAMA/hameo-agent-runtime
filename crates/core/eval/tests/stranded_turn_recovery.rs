//! Offline deterministic coverage for `AgentRuntime::recover_stranded_turn`: a session log
//! abandoned mid-turn by a crashed host process must converge to `AwaitingReconcile` (or
//! `Interrupted` when no effects are pending) without ever re-executing an effect.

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
use hameo_context::LinearContextAssembler;
use hameo_core::AgentRuntime;
use hameo_core::AgentRuntimeBuilder;
use hameo_core::NoopTurnObserver;
use hameo_core::RuntimeConfigRequest;
use hameo_core::TurnObserver;
use hameo_core::TurnState;
use hameo_eval::DeterministicReplayChecker;
use hameo_llm::FinishReason;
use hameo_llm::LlmError;
use hameo_llm::Message;
use hameo_llm::ModelCallRequest;
use hameo_llm::ModelCallSpec;
use hameo_llm::ModelProtocolFamily;
use hameo_llm::ModelProvider;
use hameo_llm::ModelRequest;
use hameo_llm::ModelStream;
use hameo_llm::Role;
use hameo_llm::StreamChunk;
use hameo_llm::VecModelStream;
use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_protocol::EffectClass;
use hameo_protocol::EffectDeclaration;
use hameo_protocol::EffectId;
use hameo_protocol::EffectState;
use hameo_protocol::EventSeq;
use hameo_protocol::MonotonicClock;
use hameo_protocol::ReconcileOutcome;
use hameo_protocol::SessionId;
use hameo_protocol::StepId;
use hameo_protocol::ToolCallId;
use hameo_protocol::TurnId;
use hameo_session::InMemorySessionStore;
use hameo_session::SchemaVersion;
use hameo_session::SessionEventEnvelope;
use hameo_session::SessionEventPayload;
use hameo_session::SessionStore;
use hameo_session::SessionTurnTerminal;
use hameo_session::UserInputSource;
use hameo_session::VisibilityScope;
use hameo_session::project_events;
use hameo_tools::EffectLedgerProjection;
use hameo_tools::ToolCallContext;
use hameo_tools::ToolError;
use hameo_tools::ToolExecutionOutput;
use hameo_tools::ToolExecutionRequest;
use hameo_tools::ToolHandler;
use hameo_tools::ToolRegistry;
use hameo_tools::ToolSpec;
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

struct FakeModelProvider {
    scripted: Mutex<VecDeque<Vec<StreamChunk>>>,
}

impl FakeModelProvider {
    fn new(responses: Vec<Vec<StreamChunk>>) -> Self {
        Self {
            scripted: Mutex::new(responses.into()),
        }
    }
}

impl ModelProvider for FakeModelProvider {
    fn provider_id(&self) -> &str {
        "fake-provider"
    }

    fn protocol_family(&self) -> ModelProtocolFamily {
        ModelProtocolFamily::Custom("fake".to_owned())
    }

    fn resolve_call(&self, request: ModelCallRequest) -> Result<ModelCallSpec, LlmError> {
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
        _request: &'a ModelRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<Box<dyn ModelStream>, LlmError>> {
        let chunks = self
            .scripted
            .lock()
            .expect("scripted lock")
            .pop_front()
            .expect("scripted response");
        let stream: Box<dyn ModelStream> = Box::new(VecModelStream::from_chunks(
            chunks.into_iter().map(Ok::<_, LlmError>),
        ));
        Box::pin(std::future::ready(Ok(stream)))
    }
}

/// Non-idempotent tool whose `execute` must never be replayed during crash recovery.
struct PaymentTool {
    spec: hameo_tools::ToolSpec,
    executions: Arc<AtomicUsize>,
    reconcile_calls: Arc<AtomicUsize>,
}

impl ToolHandler for PaymentTool {
    fn spec(&self) -> &hameo_tools::ToolSpec {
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
        Box::pin(std::future::ready(Ok(
            ReconcileOutcome::ConfirmedSucceeded {
                summary: "tx-999 confirmed on ledger".to_owned(),
            },
        )))
    }
}

#[derive(Default)]
struct PersistedEventObserver {
    events: Mutex<Vec<SessionEventEnvelope>>,
}

impl TurnObserver for PersistedEventObserver {
    fn on_event_persisted(&self, event: &SessionEventEnvelope) {
        self.events.lock().expect("events lock").push(event.clone());
    }
}

fn payment_tool(
    executions: Arc<AtomicUsize>,
    reconcile_calls: Arc<AtomicUsize>,
) -> Arc<PaymentTool> {
    Arc::new(PaymentTool {
        spec: ToolSpec {
            name: "charge_card".to_owned(),
            description: "charges card once".to_owned(),
            parameters_schema: json!({"type": "object"}),
            effect: EffectDeclaration {
                effect_class: EffectClass::NonIdempotentExternal,
                resource_scope: "external:billing".to_owned(),
                requires_idempotency_key: false,
            },
            strict: None,
        },
        executions,
        reconcile_calls,
    })
}

fn default_call_req() -> ModelCallRequest {
    ModelCallRequest::for_provider("fake-provider", "fake-model").with_max_output_tokens(512)
}

fn envelope(
    seq: u64,
    visibility: VisibilityScope,
    payload: SessionEventPayload,
) -> SessionEventEnvelope {
    SessionEventEnvelope {
        seq: EventSeq::new(seq),
        timestamp_ms: 1_000 + seq,
        schema_version: SchemaVersion::CURRENT,
        visibility,
        ignorable: false,
        payload,
    }
}

fn append_all(
    store: &InMemorySessionStore,
    session_id: &SessionId,
    events: Vec<SessionEventEnvelope>,
) {
    for event in events {
        block_on(store.append(session_id, event)).expect("append fabricated event");
    }
}

fn assert_replay_clean(events: &[SessionEventEnvelope]) {
    let checker = DeterministicReplayChecker;
    let replay = checker
        .verify_requests(events, &LinearContextAssembler, &AcceptEligibleCurator)
        .expect("replay check");
    assert!(
        replay.is_clean(),
        "unexpected replay discrepancies: {:?}",
        replay.discrepancies
    );
}

fn build_runtime(
    store: Arc<InMemorySessionStore>,
    provider: Arc<FakeModelProvider>,
    tools: Option<ToolRegistry>,
) -> AgentRuntime {
    let cfg = RuntimeConfigRequest::default().resolve().expect("config");
    let builder = AgentRuntimeBuilder::new(cfg, store, provider)
        .with_clock(Arc::new(MonotonicClock::new(2000, 5)));
    match tools {
        Some(tools) => builder.with_tools(tools).build(),
        None => builder.build(),
    }
}

fn base_crash_log(session_id: &SessionId, turn_id: &TurnId) -> Vec<SessionEventEnvelope> {
    vec![
        envelope(
            0,
            VisibilityScope::AuditOnly,
            SessionEventPayload::SessionCreated {
                session_id: session_id.clone(),
                approval_mode: None,
            },
        ),
        envelope(
            1,
            VisibilityScope::AuditOnly,
            SessionEventPayload::TurnStarted {
                turn_id: turn_id.clone(),
            },
        ),
        envelope(
            2,
            VisibilityScope::AuditOnly,
            SessionEventPayload::TurnStateChanged {
                turn_id: turn_id.clone(),
                from: TurnState::Idle,
                to: TurnState::Running,
                reason: "start".to_owned(),
            },
        ),
        envelope(
            3,
            VisibilityScope::ModelEligible,
            SessionEventPayload::UserInput {
                message: Message::text(Role::User, "charge 100"),
                turn_id: Some(turn_id.clone()),
                source: Some(UserInputSource::Initial),
            },
        ),
    ]
}

#[test]
fn recover_stranded_dispatched_effect_pauses_then_reconcile_resolve_resume_completes() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");

    let turn_id = TurnId::generate();
    let step_id = StepId::generate();
    let effect_id = EffectId::generate();
    let call_id = ToolCallId::new("call-pay").expect("call id");

    let mut log = base_crash_log(&session_id, &turn_id);
    log.extend([
        envelope(
            4,
            VisibilityScope::AuditOnly,
            SessionEventPayload::StepStarted {
                turn_id: turn_id.clone(),
                step_id: step_id.clone(),
                step_index: 1,
            },
        ),
        envelope(
            5,
            VisibilityScope::AuditOnly,
            SessionEventPayload::ToolCalled {
                turn_id: turn_id.clone(),
                step_id: step_id.clone(),
                call_id: call_id.clone(),
                name: "charge_card".to_owned(),
                arguments_json: "{\"amount\":100}".to_owned(),
            },
        ),
        envelope(
            6,
            VisibilityScope::AuditOnly,
            SessionEventPayload::EffectPrepared {
                turn_id: turn_id.clone(),
                step_id,
                effect_id: effect_id.clone(),
                call_id: call_id.clone(),
                declaration: payment_tool(
                    Arc::new(AtomicUsize::new(0)),
                    Arc::new(AtomicUsize::new(0)),
                )
                .spec()
                .effect
                .clone(),
                idempotency_key: None,
            },
        ),
        envelope(
            7,
            VisibilityScope::AuditOnly,
            SessionEventPayload::EffectTransitioned {
                turn_id: turn_id.clone(),
                effect_id: effect_id.clone(),
                call_id,
                state: EffectState::Dispatched,
                evidence_note: None,
            },
        ),
    ]);
    append_all(&store, &session_id, log);

    let executions = Arc::new(AtomicUsize::new(0));
    let reconcile_calls = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools
        .register(payment_tool(executions.clone(), reconcile_calls.clone()))
        .expect("register payment tool");
    let provider = Arc::new(FakeModelProvider::new(vec![vec![
        StreamChunk::TextDelta {
            delta: "Payment confirmed via reconciliation.".to_owned(),
        },
        StreamChunk::Done {
            finish_reason: FinishReason::Stop,
        },
    ]]));
    let runtime = build_runtime(store.clone(), provider, Some(tools));

    let observer = PersistedEventObserver::default();
    let recovery = block_on(runtime.recover_stranded_turn(&session_id, &observer))
        .expect("recover stranded turn")
        .expect("turn is stranded");
    assert_eq!(recovery.turn_id, turn_id);
    assert_eq!(recovery.previous_state, TurnState::Running);
    assert_eq!(recovery.recovered_state, TurnState::AwaitingReconcile);
    assert_eq!(recovery.unsettled_effect_ids, vec![effect_id]);

    // The recovery transition and terminal event were persisted through the observer.
    let observed = observer.events.lock().expect("events lock").clone();
    assert_eq!(observed.len(), 2);
    assert!(matches!(
        &observed[0].payload,
        SessionEventPayload::TurnStateChanged {
            to: TurnState::AwaitingReconcile,
            ..
        }
    ));
    assert!(matches!(
        &observed[1].payload,
        SessionEventPayload::TurnEnded {
            final_state: TurnState::AwaitingReconcile,
            terminal: Some(SessionTurnTerminal::AwaitingReconcile { .. }),
            ..
        }
    ));

    // Recovery is idempotent: the turn is already paused, so nothing more happens.
    let second = block_on(runtime.recover_stranded_turn(&session_id, &NoopTurnObserver))
        .expect("second recovery");
    assert_eq!(second, None);

    // The stranded effect was never re-executed during recovery.
    assert_eq!(executions.load(Ordering::SeqCst), 0);

    // Automated reconcile probes the tool's reconcile hook and settles the effect.
    let report = block_on(runtime.reconcile_turn(&session_id, &turn_id)).expect("reconcile");
    assert!(report.all_settled);
    assert_eq!(reconcile_calls.load(Ordering::SeqCst), 1);
    assert_eq!(executions.load(Ordering::SeqCst), 0);
    assert_eq!(report.items.len(), 1);
    assert_eq!(report.items[0].resulting_state, EffectState::Succeeded);

    // Resume drives the turn through the verification gate to completion.
    let resumed = block_on(runtime.resume_turn(
        &session_id,
        &turn_id,
        default_call_req(),
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("resume turn");
    assert_eq!(resumed.final_state, TurnState::VerifiedComplete);
    assert_eq!(executions.load(Ordering::SeqCst), 0);

    let events = block_on(store.read_all(&session_id)).expect("read events");
    let ledger = project_events(&events, EffectLedgerProjection::for_turn(turn_id))
        .expect("ledger projection");
    assert!(ledger.iter().all(|effect| effect.state().is_settled()));
    assert_replay_clean(&events);
}

#[test]
fn recover_stranded_running_turn_without_effects_marks_interrupted() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");
    let turn_id = TurnId::generate();
    append_all(&store, &session_id, base_crash_log(&session_id, &turn_id));

    let runtime = build_runtime(
        store.clone(),
        Arc::new(FakeModelProvider::new(vec![])),
        None,
    );
    let recovery = block_on(runtime.recover_stranded_turn(&session_id, &NoopTurnObserver))
        .expect("recover")
        .expect("turn is stranded");
    assert_eq!(recovery.previous_state, TurnState::Running);
    assert_eq!(recovery.recovered_state, TurnState::Interrupted);
    assert!(recovery.unsettled_effect_ids.is_empty());

    let events = block_on(store.read_all(&session_id)).expect("read events");
    assert!(events.iter().any(|event| matches!(
        &event.payload,
        SessionEventPayload::TurnEnded {
            final_state: TurnState::Interrupted,
            terminal: Some(SessionTurnTerminal::Interrupted { .. }),
            ..
        }
    )));
    assert_replay_clean(&events);
}

#[test]
fn recover_stranded_idle_turn_replays_start_edge_before_interrupting() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");
    let turn_id = TurnId::generate();
    // Crash landed between `TurnStarted` and the start transition: the turn is still `Idle`.
    append_all(
        &store,
        &session_id,
        vec![
            envelope(
                0,
                VisibilityScope::AuditOnly,
                SessionEventPayload::SessionCreated {
                    session_id: session_id.clone(),
                    approval_mode: None,
                },
            ),
            envelope(
                1,
                VisibilityScope::AuditOnly,
                SessionEventPayload::TurnStarted { turn_id },
            ),
        ],
    );

    let runtime = build_runtime(
        store.clone(),
        Arc::new(FakeModelProvider::new(vec![])),
        None,
    );
    let recovery = block_on(runtime.recover_stranded_turn(&session_id, &NoopTurnObserver))
        .expect("recover")
        .expect("turn is stranded");
    assert_eq!(recovery.previous_state, TurnState::Idle);
    assert_eq!(recovery.recovered_state, TurnState::Interrupted);

    let events = block_on(store.read_all(&session_id)).expect("read events");
    let transitions: Vec<(TurnState, TurnState)> = events
        .iter()
        .filter_map(|event| match &event.payload {
            SessionEventPayload::TurnStateChanged { from, to, .. } => Some((*from, *to)),
            _ => None,
        })
        .collect();
    assert_eq!(
        transitions,
        vec![
            (TurnState::Idle, TurnState::Running),
            (TurnState::Running, TurnState::Interrupted),
        ],
        "Idle has no direct edge to a paused state; the start edge must be replayed first"
    );
    assert_replay_clean(&events);
}

#[test]
fn recover_stranded_verifying_turn_with_unsettled_effects_pauses() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");
    let turn_id = TurnId::generate();
    let step_id = StepId::generate();
    let effect_id = EffectId::generate();
    let call_id = ToolCallId::new("call-pay").expect("call id");

    let mut log = base_crash_log(&session_id, &turn_id);
    log.extend([
        envelope(
            4,
            VisibilityScope::AuditOnly,
            SessionEventPayload::EffectPrepared {
                turn_id: turn_id.clone(),
                step_id,
                effect_id: effect_id.clone(),
                call_id: call_id.clone(),
                declaration: EffectDeclaration {
                    effect_class: EffectClass::NonIdempotentExternal,
                    resource_scope: "external:billing".to_owned(),
                    requires_idempotency_key: false,
                },
                idempotency_key: None,
            },
        ),
        envelope(
            5,
            VisibilityScope::AuditOnly,
            SessionEventPayload::EffectTransitioned {
                turn_id: turn_id.clone(),
                effect_id: effect_id.clone(),
                call_id,
                state: EffectState::Dispatched,
                evidence_note: None,
            },
        ),
        envelope(
            6,
            VisibilityScope::AuditOnly,
            SessionEventPayload::TurnStateChanged {
                turn_id,
                from: TurnState::Running,
                to: TurnState::Verifying,
                reason: "model stopped".to_owned(),
            },
        ),
    ]);
    append_all(&store, &session_id, log);

    let runtime = build_runtime(
        store.clone(),
        Arc::new(FakeModelProvider::new(vec![])),
        None,
    );
    let recovery = block_on(runtime.recover_stranded_turn(&session_id, &NoopTurnObserver))
        .expect("recover")
        .expect("turn is stranded");
    assert_eq!(recovery.previous_state, TurnState::Verifying);
    assert_eq!(recovery.recovered_state, TurnState::AwaitingReconcile);
    assert_eq!(recovery.unsettled_effect_ids, vec![effect_id]);
    assert_replay_clean(&block_on(store.read_all(&session_id)).expect("read events"));
}

#[test]
fn recover_returns_none_for_turnless_terminal_and_paused_sessions() {
    let store = Arc::new(InMemorySessionStore::new());
    let runtime = build_runtime(
        store.clone(),
        Arc::new(FakeModelProvider::new(vec![])),
        None,
    );

    // (a) Session without any turn.
    let empty_session = SessionId::generate();
    block_on(store.create_session(&empty_session)).expect("create empty session");
    append_all(
        &store,
        &empty_session,
        vec![envelope(
            0,
            VisibilityScope::AuditOnly,
            SessionEventPayload::SessionCreated {
                session_id: empty_session.clone(),
                approval_mode: None,
            },
        )],
    );
    assert_eq!(
        block_on(runtime.recover_stranded_turn(&empty_session, &NoopTurnObserver))
            .expect("recover empty"),
        None
    );

    // (b) Session whose latest turn already reached a terminal state.
    let done_session = SessionId::generate();
    block_on(store.create_session(&done_session)).expect("create done session");
    let done_turn = TurnId::generate();
    let mut done_log = base_crash_log(&done_session, &done_turn);
    done_log.extend([
        envelope(
            4,
            VisibilityScope::AuditOnly,
            SessionEventPayload::TurnStateChanged {
                turn_id: done_turn.clone(),
                from: TurnState::Running,
                to: TurnState::Verifying,
                reason: "model stopped".to_owned(),
            },
        ),
        envelope(
            5,
            VisibilityScope::AuditOnly,
            SessionEventPayload::TurnStateChanged {
                turn_id: done_turn.clone(),
                from: TurnState::Verifying,
                to: TurnState::VerifiedComplete,
                reason: "verified".to_owned(),
            },
        ),
        envelope(
            6,
            VisibilityScope::AuditOnly,
            SessionEventPayload::TurnEnded {
                turn_id: done_turn,
                final_state: TurnState::VerifiedComplete,
                reason: "verified".to_owned(),
                terminal: Some(SessionTurnTerminal::VerifiedComplete { message: None }),
                steps_executed: Some(1),
                verification_attempts: Some(1),
                usage: None,
            },
        ),
    ]);
    append_all(&store, &done_session, done_log);
    assert_eq!(
        block_on(runtime.recover_stranded_turn(&done_session, &NoopTurnObserver))
            .expect("recover terminal"),
        None
    );
    assert_eq!(
        block_on(store.read_all(&done_session))
            .expect("read terminal session")
            .len(),
        7,
        "no recovery events may be appended to a terminal turn"
    );

    // (c) Session whose latest turn is already paused for reconciliation.
    let paused_session = SessionId::generate();
    block_on(store.create_session(&paused_session)).expect("create paused session");
    let paused_turn = TurnId::generate();
    let mut paused_log = base_crash_log(&paused_session, &paused_turn);
    paused_log.extend([
        envelope(
            4,
            VisibilityScope::AuditOnly,
            SessionEventPayload::TurnStateChanged {
                turn_id: paused_turn.clone(),
                from: TurnState::Running,
                to: TurnState::AwaitingReconcile,
                reason: "pause".to_owned(),
            },
        ),
        envelope(
            5,
            VisibilityScope::AuditOnly,
            SessionEventPayload::TurnEnded {
                turn_id: paused_turn,
                final_state: TurnState::AwaitingReconcile,
                reason: "pause".to_owned(),
                terminal: Some(SessionTurnTerminal::AwaitingReconcile {
                    unsettled_effect_ids: vec![EffectId::generate()],
                }),
                steps_executed: Some(1),
                verification_attempts: Some(0),
                usage: None,
            },
        ),
    ]);
    append_all(&store, &paused_session, paused_log);
    assert_eq!(
        block_on(runtime.recover_stranded_turn(&paused_session, &NoopTurnObserver))
            .expect("recover paused"),
        None
    );
    assert_replay_clean(&block_on(store.read_all(&paused_session)).expect("read paused session"));
}

fn assistant_with_tool_calls(
    turn_id: &TurnId,
    step_id: &StepId,
    calls: &[(&ToolCallId, &str)],
) -> SessionEventPayload {
    SessionEventPayload::AssistantOutput {
        turn_id: turn_id.clone(),
        step_id: step_id.clone(),
        message: Message {
            role: Role::Assistant,
            parts: calls
                .iter()
                .map(|(call_id, name)| hameo_llm::ContentPart::ToolCall {
                    call_id: (*call_id).clone(),
                    name: (*name).to_owned(),
                    arguments_json: "{}".to_owned(),
                })
                .collect(),
        },
        reasoning: None,
        reasoning_meta: None,
        origin: None,
        refusal: None,
        provider_response_id: None,
        usage: None,
        finish_reason: FinishReason::ToolCalls,
    }
}

#[test]
fn recover_cancels_never_dispatched_effects_and_settles_orphan_tool_calls() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");
    let turn_id = TurnId::generate();
    let step_id = StepId::generate();
    let effect_id = EffectId::generate();
    let awaiting_approval = ToolCallId::new("call-awaiting-approval").expect("call id");
    let never_registered = ToolCallId::new("call-never-registered").expect("call id");

    // Crash while the first call waited for approval (Prepared, never Dispatched) and before the
    // second call was even registered.
    let mut log = base_crash_log(&session_id, &turn_id);
    log.extend([
        envelope(
            4,
            VisibilityScope::AuditOnly,
            SessionEventPayload::StepStarted {
                turn_id: turn_id.clone(),
                step_id: step_id.clone(),
                step_index: 1,
            },
        ),
        envelope(
            5,
            VisibilityScope::ModelEligible,
            assistant_with_tool_calls(
                &turn_id,
                &step_id,
                &[
                    (&awaiting_approval, "charge_card"),
                    (&never_registered, "charge_card"),
                ],
            ),
        ),
        envelope(
            6,
            VisibilityScope::AuditOnly,
            SessionEventPayload::ToolCalled {
                turn_id: turn_id.clone(),
                step_id: step_id.clone(),
                call_id: awaiting_approval.clone(),
                name: "charge_card".to_owned(),
                arguments_json: "{}".to_owned(),
            },
        ),
        envelope(
            7,
            VisibilityScope::AuditOnly,
            SessionEventPayload::EffectPrepared {
                turn_id: turn_id.clone(),
                step_id: step_id.clone(),
                effect_id,
                call_id: awaiting_approval.clone(),
                declaration: payment_tool(
                    Arc::new(AtomicUsize::new(0)),
                    Arc::new(AtomicUsize::new(0)),
                )
                .spec()
                .effect
                .clone(),
                idempotency_key: None,
            },
        ),
    ]);
    append_all(&store, &session_id, log);

    let executions = Arc::new(AtomicUsize::new(0));
    let mut tools = ToolRegistry::new();
    tools
        .register(payment_tool(
            executions.clone(),
            Arc::new(AtomicUsize::new(0)),
        ))
        .expect("register payment tool");
    let provider = Arc::new(FakeModelProvider::new(vec![vec![
        StreamChunk::TextDelta {
            delta: "Nothing was charged.".to_owned(),
        },
        StreamChunk::Done {
            finish_reason: FinishReason::Stop,
        },
    ]]));
    let runtime = build_runtime(store.clone(), provider, Some(tools));

    let recovery = block_on(runtime.recover_stranded_turn(&session_id, &NoopTurnObserver))
        .expect("recover")
        .expect("turn is stranded");
    assert_eq!(recovery.recovered_state, TurnState::Interrupted);
    assert!(recovery.unsettled_effect_ids.is_empty());
    assert_eq!(executions.load(Ordering::SeqCst), 0);

    let events = block_on(store.read_all(&session_id)).expect("read events");
    let ledger = project_events(&events, EffectLedgerProjection::for_turn(turn_id))
        .expect("ledger projection");
    assert_eq!(ledger.len(), 1);
    assert_eq!(ledger[0].state(), EffectState::Cancelled);
    for call_id in [&awaiting_approval, &never_registered] {
        assert!(
            events.iter().any(|event| matches!(
                &event.payload,
                SessionEventPayload::ToolSettled { call_id: settled, is_error: true, .. }
                    if settled == call_id
            )),
            "tool call `{call_id}` must get a result so the next request is valid"
        );
    }
    assert_replay_clean(&events);

    // The session is usable again: a new turn starts and completes normally.
    let next = block_on(runtime.run_turn(
        hameo_core::TurnRunRequest {
            session_id,
            turn_id: None,
            user_message: Message::text(Role::User, "status?"),
            model_call: default_call_req(),
        },
        &CancellationToken::new(),
        &NoopTurnObserver,
    ))
    .expect("next turn");
    assert_eq!(next.final_state, TurnState::VerifiedComplete);
    assert_eq!(executions.load(Ordering::SeqCst), 0);
}

#[test]
fn recover_closes_turn_stranded_mid_verification_repair() {
    let store = Arc::new(InMemorySessionStore::new());
    let session_id = SessionId::generate();
    block_on(store.create_session(&session_id)).expect("create session");
    let turn_id = TurnId::generate();
    let mut log = base_crash_log(&session_id, &turn_id);
    log.extend([
        envelope(
            4,
            VisibilityScope::AuditOnly,
            SessionEventPayload::TurnStateChanged {
                turn_id: turn_id.clone(),
                from: TurnState::Running,
                to: TurnState::Verifying,
                reason: "verify".to_owned(),
            },
        ),
        envelope(
            5,
            VisibilityScope::AuditOnly,
            SessionEventPayload::TurnStateChanged {
                turn_id,
                from: TurnState::Verifying,
                to: TurnState::VerificationFailed,
                reason: "verification failed (attempt 1/2)".to_owned(),
            },
        ),
    ]);
    append_all(&store, &session_id, log);

    let runtime = build_runtime(
        store.clone(),
        Arc::new(FakeModelProvider::new(vec![])),
        None,
    );
    let recovery = block_on(runtime.recover_stranded_turn(&session_id, &NoopTurnObserver))
        .expect("recover")
        .expect("turn stranded in VerificationFailed must be recovered");
    assert_eq!(recovery.previous_state, TurnState::VerificationFailed);
    assert_eq!(recovery.recovered_state, TurnState::Failed);

    let events = block_on(store.read_all(&session_id)).expect("read events");
    assert!(events.iter().any(|event| matches!(
        &event.payload,
        SessionEventPayload::TurnEnded {
            final_state: TurnState::Failed,
            ..
        }
    )));
    assert_eq!(
        block_on(runtime.recover_stranded_turn(&session_id, &NoopTurnObserver))
            .expect("second recovery"),
        None
    );
}
