//! Protocol v1 JSON-RPC method dispatch for one connected client.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use hameo_core::EngineError;
use hameo_core::NoopTurnObserver;
use hameo_core::ReconcileItem;
use hameo_core::SteerInbox;
use hameo_core::TurnExecutionOptions;
use hameo_core::TurnProjection;
use hameo_core::TurnRunRequest;
use hameo_core::TurnRunResult;
use hameo_core::TurnState;
use hameo_llm::ContentPart;
use hameo_llm::EvidenceRef;
use hameo_llm::LlmError;
use hameo_llm::Message;
use hameo_llm::ModelCallRequest;
use hameo_llm::ReasoningConfig;
use hameo_llm::ReasoningEffort;
use hameo_llm::Role;
use hameo_llm::TokenUsage;
use hameo_llm::ToolResultPart;
use hameo_protocol::ApprovalMode;
use hameo_protocol::CancellationToken;
use hameo_protocol::Clock;
use hameo_protocol::ErrorCode;
use hameo_protocol::EventSeq;
use hameo_protocol::FailureKind;
use hameo_protocol::JSON_RPC_INVALID_PARAMS;
use hameo_protocol::JSON_RPC_METHOD_NOT_FOUND;
use hameo_protocol::ProtocolError;
use hameo_protocol::RpcId;
use hameo_protocol::RpcNotification;
use hameo_protocol::RpcRequest;
use hameo_protocol::RpcResponse;
use hameo_protocol::SessionId;
use hameo_protocol::SystemClock;
use hameo_protocol::TurnId;
use hameo_protocol::wire::v1::EffectResolveParams;
use hameo_protocol::wire::v1::EffectResolveResult;
use hameo_protocol::wire::v1::InitializeParams;
use hameo_protocol::wire::v1::InitializeResult;
use hameo_protocol::wire::v1::PROTOCOL_VERSION_V1;
use hameo_protocol::wire::v1::PingParams;
use hameo_protocol::wire::v1::PingResult;
use hameo_protocol::wire::v1::ServerCapabilities;
use hameo_protocol::wire::v1::ServerInfo;
use hameo_protocol::wire::v1::SessionCreateParams;
use hameo_protocol::wire::v1::SessionCreateResult;
use hameo_protocol::wire::v1::SessionListParams;
use hameo_protocol::wire::v1::SessionListResult;
use hameo_protocol::wire::v1::SessionLoadParams;
use hameo_protocol::wire::v1::SessionLoadResult;
use hameo_protocol::wire::v1::TurnInterruptParams;
use hameo_protocol::wire::v1::TurnInterruptResult;
use hameo_protocol::wire::v1::TurnReconcileParams;
use hameo_protocol::wire::v1::TurnReconcileResult;
use hameo_protocol::wire::v1::TurnResumeParams;
use hameo_protocol::wire::v1::TurnResumeResult;
use hameo_protocol::wire::v1::TurnStartParams;
use hameo_protocol::wire::v1::TurnStartResult;
use hameo_protocol::wire::v1::TurnSteerParams;
use hameo_protocol::wire::v1::TurnSteerResult;
use hameo_protocol::wire::v1::WireApprovalMode;
use hameo_protocol::wire::v1::WireContentPart;
use hameo_protocol::wire::v1::WireEvidenceRef;
use hameo_protocol::wire::v1::WireModelOverride;
use hameo_protocol::wire::v1::WireReconcileItem;
use hameo_protocol::wire::v1::WireSessionSummary;
use hameo_protocol::wire::v1::WireTokenUsage;
use hameo_protocol::wire::v1::WireToolResultPart;
use hameo_protocol::wire::v1::WireUnsettledEffectSummary;
use hameo_protocol::wire::v1::methods;
use hameo_protocol::wire::v1::negotiate_v1;
use hameo_protocol::wire::v1::rpc_error_from_protocol;
use hameo_protocol::wire::v1::rpc_error_with_data;
use hameo_session::SchemaVersion;
use hameo_session::SessionError;
use hameo_session::SessionEventEnvelope;
use hameo_session::SessionEventPayload;
use hameo_session::SessionSummary;
use hameo_session::SessionSummaryProjection;
use hameo_session::UnsettledEffectSummary;
use hameo_session::VisibilityScope;
use hameo_session::project_events;
use hameo_tools::EffectLedgerProjection;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;

use crate::assembly::AssembledRuntime;
use crate::config::SERVER_VERSION;
use crate::notify::SessionEventForwarder;
use crate::transport::ClientPeer;

const SERVER_NAME: &str = "hameo-server";
const PROTOCOL_FAMILIES: [&str; 3] = [
    "openai_responses",
    "openai_chat_completions",
    "anthropic_messages",
];

/// Protocol v1 JSON-RPC dispatcher bound to one client connection.
///
/// Every method except `runtime/initialize` fails with `-32002` until the handshake
/// succeeds. Each session runs at most one turn at a time: `turn/start` and `turn/resume`
/// reply immediately and then drive the turn inside the same request task, so callers must
/// run [`Self::handle_request`] concurrently (one task per request) to keep
/// `turn/interrupt` and `turn/steer` responsive. Mutating session operations take an
/// exclusive per-session claim, and any turn of the latest session log that a previous
/// process left running is closed first through
/// [`hameo_core::AgentRuntime::recover_stranded_turn`], so effects are never re-executed.
///
/// Session titles and per-session approval modes from `session/create` are held in memory
/// only and are not restored after a restart.
#[derive(Clone)]
pub struct RpcRouter {
    inner: Arc<RouterInner>,
}

struct RouterInner {
    runtime: Arc<AssembledRuntime>,
    peer: ClientPeer,
    initialized: AtomicBool,
    shutting_down: AtomicBool,
    slots: Mutex<HashMap<SessionId, SessionSlot>>,
    sessions: Mutex<HashMap<SessionId, SessionMeta>>,
}

enum SessionSlot {
    Busy,
    Turn(ActiveTurn),
}

#[derive(Clone)]
struct ActiveTurn {
    turn_id: TurnId,
    cancel: CancellationToken,
    steer: SteerInbox,
}

#[derive(Clone, Default)]
struct SessionMeta {
    title: Option<String>,
    approval_mode: Option<ApprovalMode>,
}

/// Exclusive right to mutate one session's log, released on drop.
struct SessionClaim {
    inner: Arc<RouterInner>,
    session_id: SessionId,
}

enum ClaimConflict {
    ActiveTurn(TurnId),
    Busy,
}

enum TurnJobKind {
    Start(TurnRunRequest),
    Resume {
        turn_id: TurnId,
        model_call: ModelCallRequest,
    },
}

/// A turn admitted by `turn/start` or `turn/resume`, executed after the reply is sent.
struct TurnJob {
    claim: SessionClaim,
    forwarder: SessionEventForwarder,
    cancel: CancellationToken,
    options: TurnExecutionOptions,
    kind: TurnJobKind,
}

enum Outcome {
    Reply(Value),
    Turn(Value, Box<TurnJob>),
}

enum MethodError {
    InvalidParams(String),
    MethodNotFound(String),
    Protocol(ProtocolError),
}

impl fmt::Debug for RpcRouter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RpcRouter")
            .field(
                "initialized",
                &self.inner.initialized.load(Ordering::SeqCst),
            )
            .field(
                "shutting_down",
                &self.inner.shutting_down.load(Ordering::SeqCst),
            )
            .field("claimed_sessions", &self.inner.lock_slots().len())
            .finish_non_exhaustive()
    }
}

impl RpcRouter {
    /// Creates a router serving `runtime` to the client behind `peer`.
    #[must_use]
    pub fn new(runtime: Arc<AssembledRuntime>, peer: ClientPeer) -> Self {
        Self {
            inner: Arc::new(RouterInner {
                runtime,
                peer,
                initialized: AtomicBool::new(false),
                shutting_down: AtomicBool::new(false),
                slots: Mutex::new(HashMap::new()),
                sessions: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Returns the client handle every response and notification is sent through.
    #[must_use]
    pub fn peer(&self) -> &ClientPeer {
        &self.inner.peer
    }

    /// Returns whether a transport must finish `method` before reading the next frame.
    ///
    /// Only `runtime/initialize` qualifies, so requests pipelined behind the handshake
    /// observe its outcome.
    #[must_use]
    pub fn dispatches_inline(method: &str) -> bool {
        method == methods::RUNTIME_INITIALIZE
    }

    /// Handles one request and sends its response through [`Self::peer`].
    ///
    /// For `turn/start` and `turn/resume` the future resolves only after the admitted turn
    /// settles; its progress is streamed as `session/event` notifications.
    pub async fn handle_request(&self, request: RpcRequest) {
        let RpcRequest {
            id, method, params, ..
        } = request;
        if method != methods::RUNTIME_INITIALIZE && !self.inner.initialized.load(Ordering::SeqCst) {
            self.inner.peer.send_response(&rpc_error_with_data(
                Some(id),
                ErrorCode::NotInitialized,
                FailureKind::InvalidInput,
                format!("`{method}` requires a successful `runtime/initialize` first"),
                Some(json!({ "method": method })),
            ));
            return;
        }
        match self.dispatch(&method, params).await {
            Ok(Outcome::Reply(result)) => {
                self.inner.peer.send_response(&RpcResponse::ok(id, result));
            }
            Ok(Outcome::Turn(result, job)) => {
                self.inner.peer.send_response(&RpcResponse::ok(id, result));
                self.drive(*job).await;
            }
            Err(err) => {
                self.inner.peer.send_response(&err.into_response(id));
            }
        }
    }

    /// Handles an inbound notification; protocol v1 defines none, so it is only logged.
    pub fn handle_notification(&self, notification: &RpcNotification) {
        tracing::debug!(
            method = %notification.method,
            "ignoring client notification without protocol v1 semantics"
        );
    }

    /// Routes a client response to the pending server-initiated request with the same id.
    pub fn handle_response(&self, response: RpcResponse) {
        if !self.inner.peer.deliver_response(response) {
            tracing::warn!("client response does not match any pending server request");
        }
    }

    /// Starts connection shutdown after inbound EOF or a transport failure.
    ///
    /// Pending and future `approval/request` / `input/request` calls fail closed, and every
    /// active turn (including turns admitted after this call) is cancelled so it converges
    /// to `Interrupted` at its next step boundary.
    pub fn begin_shutdown(&self) {
        {
            let slots = self.inner.lock_slots();
            self.inner.shutting_down.store(true, Ordering::SeqCst);
            for slot in slots.values() {
                if let SessionSlot::Turn(active) = slot {
                    active.cancel.cancel();
                }
            }
        }
        self.inner.peer.disconnect();
    }

    async fn dispatch(&self, method: &str, params: Option<Value>) -> Result<Outcome, MethodError> {
        let reply = match method {
            methods::RUNTIME_INITIALIZE => self.initialize(parse_params(params)?)?,
            methods::RUNTIME_PING => {
                let _: PingParams = parse_params(params)?;
                encode(&PingResult {
                    status: "ok".to_owned(),
                    protocol_version: PROTOCOL_VERSION_V1.to_owned(),
                    server_version: SERVER_VERSION.to_owned(),
                })?
            }
            methods::SESSION_CREATE => self.session_create(parse_params(params)?).await?,
            methods::SESSION_LIST => self.session_list(parse_params(params)?).await?,
            methods::SESSION_LOAD => self.session_load(parse_params(params)?).await?,
            methods::TURN_START => {
                let (result, job) = self.turn_start(parse_params(params)?).await?;
                return Ok(Outcome::Turn(result, Box::new(job)));
            }
            methods::TURN_INTERRUPT => self.turn_interrupt(parse_params(params)?).await?,
            methods::TURN_STEER => self.turn_steer(parse_params(params)?).await?,
            methods::TURN_RECONCILE => self.turn_reconcile(parse_params(params)?).await?,
            methods::EFFECT_RESOLVE => self.effect_resolve(parse_params(params)?).await?,
            methods::TURN_RESUME => {
                let (result, job) = self.turn_resume(parse_params(params)?).await?;
                return Ok(Outcome::Turn(result, Box::new(job)));
            }
            other => return Err(MethodError::MethodNotFound(other.to_owned())),
        };
        Ok(Outcome::Reply(reply))
    }

    fn initialize(&self, params: InitializeParams) -> Result<Value, MethodError> {
        if self.inner.initialized.load(Ordering::SeqCst) {
            return Err(conflict(
                "`runtime/initialize` was already called on this connection",
            ));
        }
        let protocol_version = negotiate_v1(&params.protocol_version)?;
        if self
            .inner
            .initialized
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(conflict(
                "`runtime/initialize` was already called on this connection",
            ));
        }
        self.inner.peer.set_client_capabilities(params.capabilities);
        tracing::info!(
            client = %params.client.name,
            client_version = %params.client.version,
            protocol_version = %protocol_version,
            "client initialized"
        );
        encode(&InitializeResult {
            server: ServerInfo {
                name: SERVER_NAME.to_owned(),
                version: SERVER_VERSION.to_owned(),
            },
            protocol_version,
            capabilities: ServerCapabilities {
                protocol_families: PROTOCOL_FAMILIES.iter().map(|f| (*f).to_owned()).collect(),
                transports: vec!["stdio".to_owned()],
                supports_approval_modes: vec![
                    WireApprovalMode::ReadOnly,
                    WireApprovalMode::Ask,
                    WireApprovalMode::AutoEdit,
                    WireApprovalMode::FullAuto,
                ],
                supports_steer: true,
                supports_reconcile: true,
                supports_resume: true,
                supports_session_replay: true,
                verification_first: true,
                effect_first: true,
            },
        })
    }

    async fn session_create(&self, params: SessionCreateParams) -> Result<Value, MethodError> {
        let session_id = params.session_id.unwrap_or_else(SessionId::generate);
        let _claim = self
            .inner
            .try_claim(&session_id)
            .map_err(|_| conflict(format!("session `{session_id}` already exists")))?;
        let store = self.inner.runtime.store();
        store.create_session(&session_id).await?;
        let approval_mode = params
            .approval_mode
            .map_or(self.inner.runtime.spec().approval.mode, domain_mode);
        let created_at_ms = SystemClock.now_ms();
        let created = SessionEventEnvelope {
            seq: EventSeq::ZERO,
            timestamp_ms: created_at_ms,
            schema_version: SchemaVersion::CURRENT,
            visibility: VisibilityScope::AuditOnly,
            ignorable: false,
            payload: SessionEventPayload::SessionCreated {
                session_id: session_id.clone(),
                approval_mode: Some(approval_mode),
            },
        };
        store.append(&session_id, created.clone()).await?;

        self.inner.lock_sessions().insert(
            session_id.clone(),
            SessionMeta {
                title: params.title,
                approval_mode: Some(approval_mode),
            },
        );
        self.inner
            .forwarder(&session_id)
            .forward_persisted(&created);
        tracing::info!(session_id = %session_id, "session created");
        encode(&SessionCreateResult {
            session_id,
            created_at_ms,
            approval_mode: wire_mode(approval_mode),
        })
    }

    async fn session_list(&self, params: SessionListParams) -> Result<Value, MethodError> {
        let store = self.inner.runtime.store();
        let ids = store.list_sessions().await?;
        let mut sessions = Vec::with_capacity(ids.len());
        for session_id in ids {
            match store.read_all(&session_id).await {
                Ok(events) => {
                    let summary = project_events(&events, SessionSummaryProjection::new());
                    sessions.push(self.inner.wire_summary(&session_id, &summary));
                }
                Err(err) => {
                    tracing::warn!(session_id = %session_id, error = %err, "skipping unreadable session");
                }
            }
        }
        sessions.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| a.session_id.cmp(&b.session_id))
        });
        if let Some(limit) = params.limit {
            sessions.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        }
        encode(&SessionListResult { sessions })
    }

    async fn session_load(&self, params: SessionLoadParams) -> Result<Value, MethodError> {
        let session_id = params.session_id;
        let store = self.inner.runtime.store();
        // The claim is taken before the lock so dropping it releases the lock again; with an
        // active turn in this process the turn already owns the lock.
        if let Ok(claim) = self.inner.try_claim(&session_id) {
            store.acquire_write_lock(&session_id).await?;
            // Recovery output is not streamed live: the replay below reads the log after it.
            self.inner
                .runtime
                .runtime()
                .recover_stranded_turn(&session_id, &NoopTurnObserver)
                .await?;
            drop(claim);
        }

        let events = store.read_all(&session_id).await?;
        let summary = project_events(&events, SessionSummaryProjection::new());
        let mut replayed_count = 0_u64;
        if let Some(from_seq) = params.from_seq {
            let forwarder = self.inner.forwarder(&session_id);
            for event in events.iter().filter(|event| event.seq >= from_seq) {
                forwarder.forward_persisted(event);
                replayed_count += 1;
            }
        }
        let active_turn_id = self.inner.active_turn_id(&session_id).or_else(|| {
            (summary.last_turn_state == Some(TurnState::AwaitingReconcile))
                .then(|| summary.last_turn_id.clone())
                .flatten()
        });
        tracing::info!(session_id = %session_id, replayed_count, "session loaded");
        encode(&SessionLoadResult {
            session: self.inner.wire_summary(&session_id, &summary),
            head_seq: summary.head_seq,
            replayed_count,
            active_turn_id,
            unsettled_effects: summary
                .unsettled_effects
                .into_iter()
                .map(wire_unsettled_effect)
                .collect(),
        })
    }

    async fn turn_start(&self, params: TurnStartParams) -> Result<(Value, TurnJob), MethodError> {
        let user_message = user_message(params.input)?;
        let session_id = params.session_id;
        let claim =
            self.inner
                .try_claim(&session_id)
                .map_err(|conflict_kind| match conflict_kind {
                    ClaimConflict::ActiveTurn(turn_id) => conflict(format!(
                        "session `{session_id}` already has active turn `{turn_id}`"
                    )),
                    ClaimConflict::Busy => session_busy(&session_id),
                })?;
        let requested_turn_id = params.turn_id.clone();
        let active = self.inner.expose_admitting_turn(
            &session_id,
            requested_turn_id.clone().unwrap_or_else(TurnId::generate),
        );
        self.inner
            .runtime
            .store()
            .acquire_write_lock(&session_id)
            .await?;
        let forwarder = self.inner.forwarder(&session_id);
        let runtime = self.inner.runtime.runtime();
        runtime
            .recover_stranded_turn(&session_id, &forwarder)
            .await?;

        let events = self.inner.runtime.store().read_all(&session_id).await?;
        let summary = project_events(&events, SessionSummaryProjection::new());
        if !summary.unsettled_effects.is_empty() {
            return Err(unsettled(format!(
                "session `{session_id}` has {} unsettled effect(s); reconcile and resolve them \
                 before starting a new turn",
                summary.unsettled_effects.len()
            )));
        }
        let turn_id = active.turn_id.clone();
        if requested_turn_id.is_some() && turn_started(&events, &turn_id) {
            return Err(conflict(format!(
                "turn `{turn_id}` already exists in session `{session_id}`"
            )));
        }
        let model_call = self.inner.model_call(params.model_override.as_ref())?;
        let approval_mode = params.approval_mode.map_or_else(
            || self.inner.session_approval_mode(&session_id, &events),
            domain_mode,
        );

        let result = encode(&TurnStartResult {
            session_id: session_id.clone(),
            turn_id: turn_id.clone(),
        })?;
        let job = self.inner.admit_turn(
            claim,
            forwarder,
            active,
            approval_mode,
            TurnJobKind::Start(TurnRunRequest {
                session_id,
                turn_id: Some(turn_id),
                user_message,
                model_call,
            }),
        );
        Ok((result, job))
    }

    async fn turn_interrupt(&self, params: TurnInterruptParams) -> Result<Value, MethodError> {
        let TurnInterruptParams {
            session_id,
            turn_id,
            reason,
        } = params;
        let accepted = self
            .inner
            .with_active_turn(&session_id, &turn_id, |active| active.cancel.cancel())
            .is_some();
        if !accepted {
            let events = self.inner.runtime.store().read_all(&session_id).await?;
            if !turn_started(&events, &turn_id) {
                return Err(turn_not_found(&session_id, &turn_id));
            }
        }
        tracing::info!(
            session_id = %session_id,
            turn_id = %turn_id,
            accepted,
            reason = reason.as_deref().unwrap_or(""),
            "turn interrupt requested"
        );
        encode(&TurnInterruptResult {
            session_id,
            turn_id,
            accepted,
        })
    }

    async fn turn_steer(&self, params: TurnSteerParams) -> Result<Value, MethodError> {
        let TurnSteerParams {
            session_id,
            turn_id,
            input,
        } = params;
        let message = user_message(input)?;
        let inbox = self
            .inner
            .with_active_turn(&session_id, &turn_id, |active| active.steer.clone());
        match inbox {
            Some(inbox) => {
                if !inbox.enqueue(message) {
                    return Err(invalid_state(format!(
                        "turn `{turn_id}` is finishing and no longer accepts steering"
                    )));
                }
            }
            None => {
                let events = self.inner.runtime.store().read_all(&session_id).await?;
                if !turn_started(&events, &turn_id) {
                    return Err(turn_not_found(&session_id, &turn_id));
                }
                return Err(invalid_state(format!(
                    "turn `{turn_id}` is not running and cannot be steered"
                )));
            }
        }
        encode(&TurnSteerResult {
            session_id,
            turn_id,
            accepted: true,
        })
    }

    async fn turn_reconcile(&self, params: TurnReconcileParams) -> Result<Value, MethodError> {
        let TurnReconcileParams {
            session_id,
            turn_id,
        } = params;
        let claim = self.inner.claim_for_maintenance(&session_id)?;
        self.inner
            .runtime
            .store()
            .acquire_write_lock(&session_id)
            .await?;
        let forwarder = self.inner.forwarder(&session_id);
        let runtime = self.inner.runtime.runtime();
        runtime
            .recover_stranded_turn(&session_id, &forwarder)
            .await?;
        let report = runtime
            .reconcile_turn_with_observer(&session_id, &turn_id, &forwarder)
            .await?;
        drop(claim);
        encode(&TurnReconcileResult {
            session_id,
            turn_id,
            items: report.items.into_iter().map(wire_reconcile_item).collect(),
            all_settled: report.all_settled,
        })
    }

    async fn effect_resolve(&self, params: EffectResolveParams) -> Result<Value, MethodError> {
        let EffectResolveParams {
            session_id,
            turn_id,
            effect_id,
            outcome,
        } = params;
        let claim = self.inner.claim_for_maintenance(&session_id)?;
        self.inner
            .runtime
            .store()
            .acquire_write_lock(&session_id)
            .await?;
        let forwarder = self.inner.forwarder(&session_id);
        let runtime = self.inner.runtime.runtime();
        runtime
            .recover_stranded_turn(&session_id, &forwarder)
            .await?;
        let resulting_state = runtime
            .resolve_effect_manually_with_observer(
                &session_id,
                &turn_id,
                &effect_id,
                outcome,
                &forwarder,
            )
            .await?;
        let events = self.inner.runtime.store().read_all(&session_id).await?;
        let all_settled = unsettled_effect_count(&events, &turn_id)? == 0;
        drop(claim);
        encode(&EffectResolveResult {
            session_id,
            turn_id,
            effect_id,
            resulting_state,
            all_settled,
        })
    }

    async fn turn_resume(&self, params: TurnResumeParams) -> Result<(Value, TurnJob), MethodError> {
        let TurnResumeParams {
            session_id,
            turn_id,
            approval_mode,
            model_override,
        } = params;
        let claim =
            self.inner
                .try_claim(&session_id)
                .map_err(|conflict_kind| match conflict_kind {
                    ClaimConflict::ActiveTurn(active) if active == turn_id => {
                        invalid_state(format!("turn `{turn_id}` is already running"))
                    }
                    ClaimConflict::ActiveTurn(active) => conflict(format!(
                        "session `{session_id}` already has active turn `{active}`"
                    )),
                    ClaimConflict::Busy => session_busy(&session_id),
                })?;
        let active = self
            .inner
            .expose_admitting_turn(&session_id, turn_id.clone());
        self.inner
            .runtime
            .store()
            .acquire_write_lock(&session_id)
            .await?;
        let forwarder = self.inner.forwarder(&session_id);
        self.inner
            .runtime
            .runtime()
            .recover_stranded_turn(&session_id, &forwarder)
            .await?;

        let events = self.inner.runtime.store().read_all(&session_id).await?;
        let projected = project_events(&events, TurnProjection::for_turn(turn_id.clone()))
            .map_err(EngineError::from)?
            .ok_or_else(|| turn_not_found(&session_id, &turn_id))?;
        if projected.state != TurnState::AwaitingReconcile {
            return Err(invalid_state(format!(
                "turn `{turn_id}` is {:?}; only AwaitingReconcile turns can be resumed",
                projected.state
            )));
        }
        let unsettled_count = unsettled_effect_count(&events, &turn_id)?;
        if unsettled_count > 0 {
            return Err(unsettled(format!(
                "turn `{turn_id}` still has {unsettled_count} unsettled effect(s); resolve them \
                 before resuming"
            )));
        }
        let model_call = self.inner.model_call(model_override.as_ref())?;
        let approval_mode = approval_mode.map_or_else(
            || self.inner.session_approval_mode(&session_id, &events),
            domain_mode,
        );

        let result = encode(&TurnResumeResult {
            session_id,
            turn_id: turn_id.clone(),
        })?;
        let job = self.inner.admit_turn(
            claim,
            forwarder,
            active,
            approval_mode,
            TurnJobKind::Resume {
                turn_id,
                model_call,
            },
        );
        Ok((result, job))
    }

    async fn drive(&self, job: TurnJob) {
        let TurnJob {
            claim,
            forwarder,
            cancel,
            options,
            kind,
        } = job;
        let session_id = claim.session_id.clone();
        let runtime = self.inner.runtime.runtime();
        let outcome: Result<TurnRunResult, EngineError> = match kind {
            TurnJobKind::Start(request) => {
                runtime
                    .run_turn_with_options(request, &options, &cancel, &forwarder)
                    .await
            }
            TurnJobKind::Resume {
                turn_id,
                model_call,
            } => {
                runtime
                    .resume_turn_with_options(
                        &session_id,
                        &turn_id,
                        model_call,
                        &options,
                        &cancel,
                        &forwarder,
                    )
                    .await
            }
        };
        match outcome {
            Ok(result) => tracing::info!(
                session_id = %session_id,
                turn_id = %result.turn_id,
                final_state = ?result.final_state,
                steps = result.steps_executed,
                "turn settled"
            ),
            Err(err) => {
                tracing::error!(
                    session_id = %session_id,
                    error = %err,
                    "turn execution failed before reaching a terminal event"
                );
                // The client was already told the turn started; close it through recovery so
                // a persisted `turn_ended` still reaches the client when the log is writable.
                if let Err(recovery_err) =
                    runtime.recover_stranded_turn(&session_id, &forwarder).await
                {
                    tracing::error!(
                        session_id = %session_id,
                        error = %recovery_err,
                        "failed to close the turn after an execution error"
                    );
                }
            }
        }
        drop(claim);
    }
}

impl RouterInner {
    fn lock_slots(&self) -> MutexGuard<'_, HashMap<SessionId, SessionSlot>> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_sessions(&self) -> MutexGuard<'_, HashMap<SessionId, SessionMeta>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn forwarder(&self, session_id: &SessionId) -> SessionEventForwarder {
        SessionEventForwarder::new(session_id.clone(), self.peer.clone())
    }

    fn try_claim(self: &Arc<Self>, session_id: &SessionId) -> Result<SessionClaim, ClaimConflict> {
        let mut slots = self.lock_slots();
        match slots.get(session_id) {
            Some(SessionSlot::Turn(active)) => {
                Err(ClaimConflict::ActiveTurn(active.turn_id.clone()))
            }
            Some(SessionSlot::Busy) => Err(ClaimConflict::Busy),
            None => {
                slots.insert(session_id.clone(), SessionSlot::Busy);
                Ok(SessionClaim {
                    inner: Arc::clone(self),
                    session_id: session_id.clone(),
                })
            }
        }
    }

    fn claim_for_maintenance(
        self: &Arc<Self>,
        session_id: &SessionId,
    ) -> Result<SessionClaim, MethodError> {
        self.try_claim(session_id)
            .map_err(|conflict_kind| match conflict_kind {
                ClaimConflict::ActiveTurn(turn_id) => invalid_state(format!(
                    "session `{session_id}` is running turn `{turn_id}`; interrupt it first"
                )),
                ClaimConflict::Busy => session_busy(session_id),
            })
    }

    /// Publishes the turn a claim is admitting before any `.await`, so a `turn/interrupt`
    /// or `turn/steer` that arrives during admission reaches it instead of `not_found`.
    ///
    /// The returned handles are the ones [`Self::admit_turn`] runs the turn with; dropping the
    /// claim (for example on an admission error) removes the entry again.
    fn expose_admitting_turn(&self, session_id: &SessionId, turn_id: TurnId) -> ActiveTurn {
        let active = ActiveTurn {
            turn_id,
            cancel: CancellationToken::new(),
            steer: SteerInbox::new(),
        };
        let mut slots = self.lock_slots();
        if self.shutting_down.load(Ordering::SeqCst) {
            active.cancel.cancel();
        }
        slots.insert(session_id.clone(), SessionSlot::Turn(active.clone()));
        active
    }

    fn admit_turn(
        &self,
        claim: SessionClaim,
        forwarder: SessionEventForwarder,
        active: ActiveTurn,
        approval_mode: ApprovalMode,
        kind: TurnJobKind,
    ) -> TurnJob {
        let job = TurnJob {
            forwarder,
            cancel: active.cancel.clone(),
            options: TurnExecutionOptions {
                approval_mode: Some(approval_mode),
                steer_inbox: Some(active.steer.clone()),
            },
            kind,
            claim,
        };
        {
            let mut slots = self.lock_slots();
            if self.shutting_down.load(Ordering::SeqCst) {
                active.cancel.cancel();
            }
            slots.insert(job.claim.session_id.clone(), SessionSlot::Turn(active));
        }
        job
    }

    fn with_active_turn<T>(
        &self,
        session_id: &SessionId,
        turn_id: &TurnId,
        f: impl FnOnce(&ActiveTurn) -> T,
    ) -> Option<T> {
        match self.lock_slots().get(session_id) {
            Some(SessionSlot::Turn(active)) if &active.turn_id == turn_id => Some(f(active)),
            _ => None,
        }
    }

    fn active_turn_id(&self, session_id: &SessionId) -> Option<TurnId> {
        match self.lock_slots().get(session_id) {
            Some(SessionSlot::Turn(active)) => Some(active.turn_id.clone()),
            _ => None,
        }
    }

    /// Resolves the session's approval mode: the in-memory value from `session/create`, else
    /// the mode persisted in `SessionCreated` (after a restart or a load by another process),
    /// else the configured default for logs written before the mode was persisted.
    fn session_approval_mode(
        &self,
        session_id: &SessionId,
        events: &[SessionEventEnvelope],
    ) -> ApprovalMode {
        self.lock_sessions()
            .get(session_id)
            .and_then(|meta| meta.approval_mode)
            .or_else(|| {
                events.iter().find_map(|event| match &event.payload {
                    SessionEventPayload::SessionCreated { approval_mode, .. } => *approval_mode,
                    _ => None,
                })
            })
            .unwrap_or(self.runtime.spec().approval.mode)
    }

    fn wire_summary(&self, session_id: &SessionId, summary: &SessionSummary) -> WireSessionSummary {
        let title = self
            .lock_sessions()
            .get(session_id)
            .cloned()
            .unwrap_or_default()
            .title;
        WireSessionSummary {
            session_id: session_id.clone(),
            title,
            created_at_ms: summary.created_at_ms,
            updated_at_ms: summary.updated_at_ms,
            event_count: summary.event_count,
            turn_count: summary.turn_count,
            last_turn_state: summary.last_turn_state,
            usage: wire_usage(summary.usage),
        }
    }

    /// Builds the turn's model call from the configured default plus `model_override`, and
    /// validates it against the provider so a bad override fails the request instead of the
    /// already-acknowledged turn.
    fn model_call(
        &self,
        model_override: Option<&WireModelOverride>,
    ) -> Result<ModelCallRequest, MethodError> {
        let mut call = self.runtime.default_model_call();
        if let Some(overrides) = model_override {
            if let Some(provider_id) = &overrides.provider_id {
                call.provider_id.clone_from(provider_id);
            }
            if let Some(model) = &overrides.model {
                call.model.clone_from(model);
            }
            if let Some(effort) = &overrides.reasoning_effort {
                if effort.trim().is_empty() {
                    return Err(invalid_input(
                        "`model_override.reasoning_effort` must not be empty",
                    ));
                }
                let effort = ReasoningEffort::deserialize(Value::String(effort.clone()))
                    .map_err(|err| invalid_input(format!("invalid reasoning effort: {err}")))?;
                call.options
                    .reasoning
                    .get_or_insert_with(ReasoningConfig::default)
                    .effort = Some(effort);
            }
        }
        self.runtime.provider().resolve_call(call.clone())?;
        Ok(call)
    }
}

impl Drop for SessionClaim {
    /// Releases the session's cross-process write lock, then frees the slot.
    ///
    /// The release happens while the slot is still held, so a claim taken right after this one
    /// never has its freshly acquired lock dropped underneath it. Releasing here (rather than on
    /// each handler's success path) also covers every early `?` return.
    fn drop(&mut self) {
        let mut slots = self.inner.lock_slots();
        let store = self.inner.runtime.store();
        let mut release = store.release_write_lock(&self.session_id);
        // Store lock release is synchronous for file-backed stores; a store that would suspend
        // here keeps its lock until the process exits instead of blocking drop.
        match release
            .as_mut()
            .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
        {
            std::task::Poll::Ready(Ok(())) => {}
            std::task::Poll::Ready(Err(err)) => tracing::warn!(
                session_id = %self.session_id,
                error = %err,
                "failed to release session write lock"
            ),
            std::task::Poll::Pending => tracing::warn!(
                session_id = %self.session_id,
                "session store did not release its write lock synchronously"
            ),
        }
        slots.remove(&self.session_id);
    }
}

impl MethodError {
    fn into_response(self, id: RpcId) -> RpcResponse {
        match self {
            Self::InvalidParams(message) => {
                RpcResponse::err(Some(id), JSON_RPC_INVALID_PARAMS, message, None)
            }
            Self::MethodNotFound(method) => RpcResponse::err(
                Some(id),
                JSON_RPC_METHOD_NOT_FOUND,
                format!("method not found: {method}"),
                None,
            ),
            Self::Protocol(ProtocolError::Boundary {
                code,
                kind,
                message,
            }) => rpc_error_with_data(Some(id), code, kind, message, None),
            Self::Protocol(err) => rpc_error_from_protocol(&err, Some(id)),
        }
    }
}

impl From<ProtocolError> for MethodError {
    fn from(err: ProtocolError) -> Self {
        Self::Protocol(err)
    }
}

impl From<EngineError> for MethodError {
    fn from(err: EngineError) -> Self {
        Self::Protocol(err.into())
    }
}

impl From<SessionError> for MethodError {
    fn from(err: SessionError) -> Self {
        Self::Protocol(err.into())
    }
}

impl From<LlmError> for MethodError {
    fn from(err: LlmError) -> Self {
        Self::Protocol(err.into())
    }
}

fn parse_params<T: DeserializeOwned>(params: Option<Value>) -> Result<T, MethodError> {
    let value = match params {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(value @ Value::Object(_)) => value,
        Some(_) => {
            return Err(MethodError::InvalidParams(
                "params must be a JSON object".to_owned(),
            ));
        }
    };
    serde_json::from_value(value)
        .map_err(|err| MethodError::InvalidParams(format!("invalid params: {err}")))
}

fn encode<T: Serialize>(value: &T) -> Result<Value, MethodError> {
    serde_json::to_value(value).map_err(|err| {
        boundary(
            ErrorCode::Internal,
            FailureKind::NonRetryable,
            format!("failed to encode result: {err}"),
        )
    })
}

fn boundary(code: ErrorCode, kind: FailureKind, message: impl Into<String>) -> MethodError {
    MethodError::Protocol(ProtocolError::Boundary {
        code,
        kind,
        message: message.into(),
    })
}

fn invalid_input(message: impl Into<String>) -> MethodError {
    boundary(ErrorCode::InvalidInput, FailureKind::InvalidInput, message)
}

fn conflict(message: impl Into<String>) -> MethodError {
    boundary(
        ErrorCode::Conflict,
        FailureKind::StateTransitionViolation,
        message,
    )
}

fn invalid_state(message: impl Into<String>) -> MethodError {
    boundary(
        ErrorCode::InvalidStateTransition,
        FailureKind::StateTransitionViolation,
        message,
    )
}

fn unsettled(message: impl Into<String>) -> MethodError {
    boundary(
        ErrorCode::UnknownEffectOutcome,
        FailureKind::UnknownOutcome,
        message,
    )
}

fn session_busy(session_id: &SessionId) -> MethodError {
    conflict(format!(
        "another request is modifying session `{session_id}`; retry after it completes"
    ))
}

fn turn_not_found(session_id: &SessionId, turn_id: &TurnId) -> MethodError {
    boundary(
        ErrorCode::NotFound,
        FailureKind::InvalidInput,
        format!("turn `{turn_id}` not found in session `{session_id}`"),
    )
}

fn turn_started(events: &[SessionEventEnvelope], turn_id: &TurnId) -> bool {
    events.iter().any(|event| {
        matches!(&event.payload, SessionEventPayload::TurnStarted { turn_id: started } if started == turn_id)
    })
}

fn unsettled_effect_count(
    events: &[SessionEventEnvelope],
    turn_id: &TurnId,
) -> Result<usize, MethodError> {
    let ledger = project_events(events, EffectLedgerProjection::for_turn(turn_id.clone()))
        .map_err(EngineError::from)?;
    Ok(ledger
        .iter()
        .filter(|effect| !effect.state().is_settled())
        .count())
}

fn user_message(input: Vec<WireContentPart>) -> Result<Message, MethodError> {
    if input.is_empty() {
        return Err(invalid_input(
            "`input` must contain at least one content part",
        ));
    }
    let parts = input
        .into_iter()
        .map(domain_part)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Message {
        role: Role::User,
        parts,
    })
}

fn domain_part(part: WireContentPart) -> Result<ContentPart, MethodError> {
    Ok(match part {
        WireContentPart::Text { text } => ContentPart::Text { text },
        WireContentPart::Reasoning { text } => ContentPart::Reasoning { text, meta: None },
        WireContentPart::ToolCall {
            call_id,
            name,
            arguments_json,
        } => ContentPart::ToolCall {
            call_id,
            name,
            arguments_json,
        },
        WireContentPart::ToolResult {
            call_id,
            content,
            parts,
            is_error,
        } => ContentPart::ToolResult {
            call_id,
            content,
            parts: parts.into_iter().map(domain_tool_result_part).collect(),
            is_error,
        },
        WireContentPart::Evidence(evidence) => ContentPart::Evidence(domain_evidence(evidence)),
        WireContentPart::ImageBase64 { .. } | WireContentPart::ImageUrl { .. } => {
            return Err(invalid_input(
                "image content parts are not accepted as turn input; attach an `evidence` \
                 reference instead",
            ));
        }
    })
}

fn domain_tool_result_part(part: WireToolResultPart) -> ToolResultPart {
    match part {
        WireToolResultPart::Text { text } => ToolResultPart::Text { text },
        WireToolResultPart::ImageBase64 { media_type, data } => {
            ToolResultPart::ImageBase64 { media_type, data }
        }
        WireToolResultPart::ImageUrl { url } => ToolResultPart::ImageUrl { url },
        WireToolResultPart::Evidence(evidence) => {
            ToolResultPart::Evidence(domain_evidence(evidence))
        }
    }
}

fn domain_evidence(evidence: WireEvidenceRef) -> EvidenceRef {
    EvidenceRef {
        digest: evidence.digest,
        locator: evidence.locator,
        media_type: evidence.media_type,
        redacted: evidence.redacted,
        byte_len: evidence.byte_len,
    }
}

const fn domain_mode(mode: WireApprovalMode) -> ApprovalMode {
    match mode {
        WireApprovalMode::ReadOnly => ApprovalMode::ReadOnly,
        WireApprovalMode::Ask => ApprovalMode::Ask,
        WireApprovalMode::AutoEdit => ApprovalMode::AutoEdit,
        WireApprovalMode::FullAuto => ApprovalMode::FullAuto,
    }
}

const fn wire_mode(mode: ApprovalMode) -> WireApprovalMode {
    match mode {
        ApprovalMode::ReadOnly => WireApprovalMode::ReadOnly,
        ApprovalMode::Ask => WireApprovalMode::Ask,
        ApprovalMode::AutoEdit => WireApprovalMode::AutoEdit,
        ApprovalMode::FullAuto => WireApprovalMode::FullAuto,
    }
}

const fn wire_usage(usage: TokenUsage) -> WireTokenUsage {
    WireTokenUsage {
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cached_input_tokens: usage.cached_input_tokens,
    }
}

fn wire_unsettled_effect(effect: UnsettledEffectSummary) -> WireUnsettledEffectSummary {
    WireUnsettledEffectSummary {
        turn_id: effect.turn_id,
        effect_id: effect.effect_id,
        call_id: effect.call_id,
        tool_name: effect.tool_name,
        state: effect.state,
        declaration: effect.declaration,
    }
}

fn wire_reconcile_item(item: ReconcileItem) -> WireReconcileItem {
    WireReconcileItem {
        effect_id: item.effect_id,
        call_id: item.call_id,
        outcome: item.outcome,
        resulting_state: item.resulting_state,
    }
}
#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::PoisonError;
    use std::time::Duration;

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
    use hameo_llm::TokenUsage;
    use hameo_protocol::ApprovalMode;
    use hameo_protocol::BoxFuture;
    use hameo_protocol::CancellationToken;
    use hameo_protocol::EffectClass;
    use hameo_protocol::EffectDeclaration;
    use hameo_protocol::EffectId;
    use hameo_protocol::EffectState;
    use hameo_protocol::EventSeq;
    use hameo_protocol::JsonRpcVersion;
    use hameo_protocol::RpcId;
    use hameo_protocol::SessionId;
    use hameo_protocol::StepId;
    use hameo_protocol::ToolCallId;
    use hameo_protocol::TurnId;
    use hameo_protocol::TurnState;
    use hameo_session::SchemaVersion;
    use hameo_session::SessionEventEnvelope;
    use hameo_session::SessionEventPayload;
    use hameo_session::UserInputSource;
    use hameo_session::VisibilityScope;
    use serde_json::Value;
    use serde_json::json;
    use tokio::sync::Notify;

    use super::RpcRouter;
    use crate::assembly::AssembledRuntime;
    use crate::assembly::RuntimeAssembler;
    use crate::config::ProviderKind;
    use crate::config::ProviderSectionRequest;
    use crate::config::ServerConfigRequest;
    use crate::transport::OutboundFrames;
    use crate::transport::client_channel;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "hameo-router-test-{label}-{}",
                SessionId::generate()
            ));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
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
        responses: Mutex<VecDeque<Vec<StreamChunk>>>,
    }

    impl ScriptedProvider {
        fn new(responses: Vec<Vec<StreamChunk>>) -> Self {
            Self {
                responses: Mutex::new(VecDeque::from(responses)),
            }
        }
    }

    fn resolve_mock_call(request: ModelCallRequest) -> Result<ModelCallSpec, LlmError> {
        Ok(ModelCallSpec {
            provider_id: "mock".to_owned(),
            protocol_family: Some(ModelProtocolFamily::OpenAiResponses),
            model: if request.model.trim().is_empty() {
                "mock-model".to_owned()
            } else {
                request.model
            },
            max_output_tokens: request.max_output_tokens.unwrap_or(1024),
            options: request.options,
        })
    }

    impl ModelProvider for ScriptedProvider {
        fn provider_id(&self) -> &str {
            "mock"
        }

        fn protocol_family(&self) -> ModelProtocolFamily {
            ModelProtocolFamily::OpenAiResponses
        }

        fn resolve_call(&self, request: ModelCallRequest) -> Result<ModelCallSpec, LlmError> {
            resolve_mock_call(request)
        }

        fn stream_call<'a>(
            &'a self,
            _request: &'a ModelRequest,
            _cancel: &'a CancellationToken,
        ) -> BoxFuture<'a, Result<Box<dyn ModelStream>, LlmError>> {
            let chunks = self
                .responses
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop_front()
                .expect("scripted provider response");
            let stream: Box<dyn ModelStream> = Box::new(ScriptedStream {
                chunks: VecDeque::from(chunks),
            });
            Box::pin(std::future::ready(Ok(stream)))
        }
    }

    struct GatedStream {
        gate: Arc<Notify>,
        chunks: VecDeque<StreamChunk>,
    }

    impl ModelStream for GatedStream {
        fn next_chunk(&mut self) -> BoxFuture<'_, Option<Result<StreamChunk, LlmError>>> {
            Box::pin(async move {
                self.gate.notified().await;
                self.chunks.pop_front().map(Ok)
            })
        }
    }

    struct GatedProvider {
        gate: Arc<Notify>,
    }

    impl ModelProvider for GatedProvider {
        fn provider_id(&self) -> &str {
            "mock"
        }

        fn protocol_family(&self) -> ModelProtocolFamily {
            ModelProtocolFamily::OpenAiResponses
        }

        fn resolve_call(&self, request: ModelCallRequest) -> Result<ModelCallSpec, LlmError> {
            resolve_mock_call(request)
        }

        fn stream_call<'a>(
            &'a self,
            _request: &'a ModelRequest,
            _cancel: &'a CancellationToken,
        ) -> BoxFuture<'a, Result<Box<dyn ModelStream>, LlmError>> {
            let stream: Box<dyn ModelStream> = Box::new(GatedStream {
                gate: Arc::clone(&self.gate),
                chunks: VecDeque::from(vec![
                    StreamChunk::TextDelta {
                        delta: "late answer".to_owned(),
                    },
                    StreamChunk::Done {
                        finish_reason: FinishReason::Stop,
                    },
                ]),
            });
            Box::pin(std::future::ready(Ok(stream)))
        }
    }

    struct TestClient {
        router: RpcRouter,
        frames: OutboundFrames,
        notifications: Vec<Value>,
        next_id: i64,
    }

    impl TestClient {
        fn new(router: RpcRouter, frames: OutboundFrames) -> Self {
            Self {
                router,
                frames,
                notifications: Vec::new(),
                next_id: 0,
            }
        }

        async fn call(&mut self, method: &str, params: Value) -> Value {
            self.next_id += 1;
            let id = self.next_id;
            self.router
                .handle_request(hameo_protocol::RpcRequest {
                    jsonrpc: JsonRpcVersion::V2_0,
                    id: RpcId::Number(id),
                    method: method.to_owned(),
                    params: Some(params),
                })
                .await;
            self.drain_until_response(id).await
        }

        async fn drain_until_response(&mut self, id: i64) -> Value {
            loop {
                let value = self.next_frame().await;
                if value.get("id").and_then(Value::as_i64) == Some(id)
                    && (value.get("result").is_some() || value.get("error").is_some())
                {
                    return value;
                }
                self.notifications.push(value);
            }
        }

        async fn drain_notifications_until(&mut self, pred: impl Fn(&Value) -> bool) {
            loop {
                let value = self.next_frame().await;
                let done = pred(&value);
                self.notifications.push(value);
                if done {
                    return;
                }
            }
        }

        async fn next_frame(&mut self) -> Value {
            let line = tokio::time::timeout(Duration::from_secs(10), self.frames.next_line())
                .await
                .expect("frame within timeout")
                .expect("open frame channel");
            serde_json::from_str(&line).expect("valid JSON frame")
        }

        fn take_notifications(&mut self) -> Vec<Value> {
            std::mem::take(&mut self.notifications)
        }
    }

    async fn assemble_with(
        provider: Arc<dyn ModelProvider>,
    ) -> (TempDirGuard, Arc<AssembledRuntime>) {
        let dir = TempDirGuard::new("router");
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws).expect("create ws");
        fs::write(ws.join("note.txt"), "hello world\n").expect("write note");
        let key_file = dir.path().join("api.key");
        fs::write(&key_file, "sk-router-test\n").expect("write key");
        let spec = ServerConfigRequest::for_workspace(
            ProviderSectionRequest::new(
                ProviderKind::OpenAiResponses,
                "http://127.0.0.1:9999/v1",
                "mock-model",
            )
            .with_api_key_file(&key_file),
            &ws,
        )
        .with_session_dir(ws.join(".hameo/sessions"))
        .resolve_with_env(&|_| None)
        .expect("resolve spec");
        let assembled = RuntimeAssembler::from_spec(spec)
            .with_provider(provider)
            .assemble(&CancellationToken::new())
            .await
            .expect("assemble runtime");
        (dir, Arc::new(assembled))
    }

    async fn client_with(provider: Arc<dyn ModelProvider>) -> (TempDirGuard, TestClient) {
        let (dir, assembled) = assemble_with(provider).await;
        let (peer, frames) = client_channel();
        let router = RpcRouter::new(assembled, peer);
        (dir, TestClient::new(router, frames))
    }

    async fn initialize(client: &mut TestClient) -> Value {
        client
            .call(
                "runtime/initialize",
                json!({
                    "client": {"name": "router-test", "version": "0.0.0"},
                    "protocol_version": "1.0",
                    "capabilities": {
                        "supports_approval_requests": false,
                        "supports_input_requests": false,
                        "supports_stream_deltas": false,
                    },
                }),
            )
            .await
    }

    fn text_response(delta: &str) -> Vec<StreamChunk> {
        vec![
            StreamChunk::TextDelta {
                delta: delta.to_owned(),
            },
            StreamChunk::Usage(TokenUsage {
                input_tokens: 10,
                output_tokens: 5,
                cached_input_tokens: None,
            }),
            StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            },
        ]
    }

    fn is_turn_ended(frame: &Value) -> bool {
        frame["method"] == "session/event"
            && frame["params"]["kind"] == "persisted"
            && frame["params"]["event"]["payload"]["type"] == "turn_ended"
    }

    fn persisted_seqs(notifications: &[Value]) -> Vec<u64> {
        notifications
            .iter()
            .filter(|frame| frame["params"]["kind"] == "persisted")
            .map(|frame| frame["params"]["event"]["seq"].as_u64().expect("seq"))
            .collect()
    }

    #[tokio::test]
    async fn handshake_gates_methods_until_initialized() {
        let (_dir, mut client) = client_with(Arc::new(ScriptedProvider::new(vec![]))).await;

        let ping = client.call("runtime/ping", json!({})).await;
        assert_eq!(ping["error"]["code"], -32002);
        assert_eq!(ping["error"]["data"]["code"], "not_initialized");
        assert_eq!(ping["error"]["data"]["details"]["method"], "runtime/ping");

        let create = client.call("session/create", json!({})).await;
        assert_eq!(create["error"]["code"], -32002);

        let bad_version = client
            .call(
                "runtime/initialize",
                json!({
                    "client": {"name": "router-test", "version": "0.0.0"},
                    "protocol_version": "2.0",
                }),
            )
            .await;
        assert_eq!(bad_version["error"]["code"], -32003);
        assert_eq!(
            bad_version["error"]["data"]["code"],
            "unsupported_protocol_version"
        );

        let init = initialize(&mut client).await;
        assert_eq!(init["result"]["server"]["name"], "hameo-server");
        assert_eq!(init["result"]["protocol_version"], "1.0");
        assert_eq!(
            init["result"]["capabilities"]["supports_approval_modes"],
            json!(["read_only", "ask", "auto_edit", "full_auto"])
        );
        assert_eq!(init["result"]["capabilities"]["supports_steer"], true);
        assert_eq!(init["result"]["capabilities"]["effect_first"], true);

        let duplicate = client
            .call(
                "runtime/initialize",
                json!({
                    "client": {"name": "router-test", "version": "0.0.0"},
                    "protocol_version": "1.0",
                }),
            )
            .await;
        assert_eq!(duplicate["error"]["code"], -32005);
        assert_eq!(duplicate["error"]["data"]["code"], "conflict");

        let ping = client.call("runtime/ping", json!({})).await;
        assert_eq!(ping["result"]["status"], "ok");
        assert_eq!(ping["result"]["protocol_version"], "1.0");

        let unknown = client.call("session/obliterate", json!({})).await;
        assert_eq!(unknown["error"]["code"], -32601);

        let bad_params = client.call("session/list", json!([1, 2])).await;
        assert_eq!(bad_params["error"]["code"], -32602);

        let bad_field = client
            .call("session/create", json!({"approval_mode": "yolo"}))
            .await;
        assert_eq!(bad_field["error"]["code"], -32602);
    }

    #[tokio::test]
    async fn drives_full_session_lifecycle_over_v1_methods() {
        let provider = Arc::new(ScriptedProvider::new(vec![
            vec![
                StreamChunk::ToolCallDelta {
                    call_id: ToolCallId::new("call_read_1").expect("call id"),
                    name: Some("read_file".to_owned()),
                    arguments_delta: r#"{"path":"note.txt"}"#.to_owned(),
                },
                StreamChunk::Done {
                    finish_reason: FinishReason::ToolCalls,
                },
            ],
            text_response("The note says hello world."),
        ]));
        let (_dir, mut client) = client_with(provider).await;
        initialize(&mut client).await;

        let created = client
            .call("session/create", json!({"title": "notes"}))
            .await;
        let session_id = created["result"]["session_id"]
            .as_str()
            .expect("session id")
            .to_owned();
        assert_eq!(created["result"]["approval_mode"], "ask");
        let create_notifications = client.take_notifications();
        assert_eq!(create_notifications.len(), 1);
        assert_eq!(
            create_notifications[0]["params"]["event"]["payload"]["type"],
            "session_created"
        );
        assert_eq!(create_notifications[0]["params"]["event"]["seq"], 0);

        let started = client
            .call(
                "turn/start",
                json!({
                    "session_id": session_id,
                    "input": [{"kind": "text", "text": "Read note.txt and summarize it."}],
                }),
            )
            .await;
        let turn_id = started["result"]["turn_id"]
            .as_str()
            .expect("turn id")
            .to_owned();
        client.drain_notifications_until(is_turn_ended).await;
        let turn_notifications = client.take_notifications();
        let seqs = persisted_seqs(&turn_notifications);
        assert!(
            seqs.windows(2).all(|pair| pair[1] == pair[0] + 1),
            "persisted notifications must carry contiguous seqs: {seqs:?}"
        );
        let ended = turn_notifications
            .iter()
            .find(|frame| is_turn_ended(frame))
            .expect("turn_ended notification");
        assert_eq!(
            ended["params"]["event"]["payload"]["final_state"],
            "verified_complete"
        );
        assert!(
            turn_notifications.iter().any(|frame| {
                frame["params"]["event"]["payload"]["type"] == "tool_settled"
                    && frame["params"]["event"]["payload"]["is_error"] == false
            }),
            "read_file tool result must be persisted"
        );

        let late_interrupt = client
            .call(
                "turn/interrupt",
                json!({"session_id": session_id, "turn_id": turn_id}),
            )
            .await;
        assert_eq!(late_interrupt["result"]["accepted"], false);

        let late_steer = client
            .call(
                "turn/steer",
                json!({
                    "session_id": session_id,
                    "turn_id": turn_id,
                    "input": [{"kind": "text", "text": "too late"}],
                }),
            )
            .await;
        assert_eq!(late_steer["error"]["code"], -32009);

        let missing = client
            .call(
                "turn/interrupt",
                json!({"session_id": session_id, "turn_id": TurnId::generate().as_str()}),
            )
            .await;
        assert_eq!(missing["error"]["code"], -32004);

        let list = client.call("session/list", json!({})).await;
        let summary = &list["result"]["sessions"][0];
        assert_eq!(summary["title"], "notes");
        assert_eq!(summary["turn_count"], 1);
        assert_eq!(summary["last_turn_state"], "verified_complete");
        assert_eq!(summary["usage"]["input_tokens"], 10);
        assert_eq!(summary["usage"]["output_tokens"], 5);
        let event_count = summary["event_count"].as_u64().expect("event count");

        let loaded = client
            .call(
                "session/load",
                json!({"session_id": session_id, "from_seq": 0}),
            )
            .await;
        assert_eq!(loaded["result"]["replayed_count"], event_count);
        assert_eq!(loaded["result"]["head_seq"], event_count - 1);
        assert!(loaded["result"]["active_turn_id"].is_null());
        let replayed = client.take_notifications();
        let replay_seqs = persisted_seqs(&replayed);
        assert_eq!(replay_seqs, (0..event_count).collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn rejects_concurrent_turn_and_accepts_mid_turn_interrupt() {
        let gate = Arc::new(Notify::new());
        let provider = Arc::new(GatedProvider {
            gate: Arc::clone(&gate),
        });
        let (_dir, mut client) = client_with(provider).await;
        initialize(&mut client).await;
        let created = client.call("session/create", json!({})).await;
        let session_id = created["result"]["session_id"]
            .as_str()
            .expect("session id")
            .to_owned();
        let _ = client.take_notifications();

        let router = client.router.clone();
        let sid = session_id.clone();
        let first_turn = tokio::spawn(async move {
            router
                .handle_request(hameo_protocol::RpcRequest {
                    jsonrpc: JsonRpcVersion::V2_0,
                    id: RpcId::Number(100),
                    method: "turn/start".to_owned(),
                    params: Some(json!({
                        "session_id": sid,
                        "input": [{"kind": "text", "text": "wait on the gate"}],
                    })),
                })
                .await;
        });

        let first_response = client.drain_until_response(100).await;
        let turn_id = first_response["result"]["turn_id"]
            .as_str()
            .expect("turn id")
            .to_owned();
        client
            .drain_notifications_until(|frame| {
                frame["params"]["event"]["payload"]["type"] == "turn_started"
            })
            .await;

        let second = client
            .call(
                "turn/start",
                json!({
                    "session_id": session_id,
                    "input": [{"kind": "text", "text": "overlap"}],
                }),
            )
            .await;
        assert_eq!(second["error"]["code"], -32005);
        assert_eq!(second["error"]["data"]["code"], "conflict");

        let interrupt = client
            .call(
                "turn/interrupt",
                json!({"session_id": session_id, "turn_id": turn_id, "reason": "test"}),
            )
            .await;
        assert_eq!(interrupt["result"]["accepted"], true);

        gate.notify_waiters();
        tokio::time::timeout(Duration::from_secs(10), first_turn)
            .await
            .expect("first turn settles")
            .expect("join first turn task");
        client.drain_notifications_until(is_turn_ended).await;
    }

    #[tokio::test]
    async fn finished_requests_release_session_write_lock() {
        use hameo_session::SessionStore;
        use hameo_storage::JsonlSessionStore;
        use hameo_storage::JsonlStoreRequest;

        let provider = Arc::new(ScriptedProvider::new(vec![text_response("done")]));
        let (_dir, assembled) = assemble_with(provider).await;
        let (peer, frames) = client_channel();
        let mut client = TestClient::new(RpcRouter::new(Arc::clone(&assembled), peer), frames);
        initialize(&mut client).await;
        let other_process = JsonlSessionStore::new(
            JsonlStoreRequest {
                root_dir: assembled.spec().storage.root_dir.clone(),
                repair_truncated_tail: Some(true),
            }
            .resolve()
            .expect("resolve other store"),
        )
        .expect("other store");

        let created = client.call("session/create", json!({})).await;
        let session_id: SessionId =
            serde_json::from_value(created["result"]["session_id"].clone()).expect("session id");
        other_process
            .acquire_write_lock(&session_id)
            .await
            .expect("session/create must not keep the write lock");

        let loaded = client
            .call("session/load", json!({"session_id": session_id}))
            .await;
        assert_eq!(loaded["error"]["code"], -32006, "{loaded}");
        other_process
            .release_write_lock(&session_id)
            .await
            .expect("release other lock");

        let loaded = client
            .call("session/load", json!({"session_id": session_id}))
            .await;
        assert!(loaded.get("error").is_none(), "{loaded}");
        other_process
            .acquire_write_lock(&session_id)
            .await
            .expect("session/load must not keep the write lock");
        other_process
            .release_write_lock(&session_id)
            .await
            .expect("release other lock");

        client
            .call(
                "turn/start",
                json!({"session_id": session_id, "input": [{"kind": "text", "text": "hi"}]}),
            )
            .await;
        client.drain_notifications_until(is_turn_ended).await;
        other_process
            .acquire_write_lock(&session_id)
            .await
            .expect("a finished turn must release the session write lock");
    }

    #[tokio::test]
    async fn interrupt_and_steer_reach_a_turn_that_is_still_being_admitted() {
        let provider = Arc::new(ScriptedProvider::new(Vec::new()));
        let (_dir, assembled) = assemble_with(provider).await;
        let (peer, frames) = client_channel();
        let mut client = TestClient::new(RpcRouter::new(Arc::clone(&assembled), peer), frames);
        initialize(&mut client).await;
        let created = client.call("session/create", json!({})).await;
        let session_id: SessionId =
            serde_json::from_value(created["result"]["session_id"].clone()).expect("session id");

        // State of `turn/start` between taking the session claim and admitting the job, which
        // is where a concurrently dispatched interrupt or steer can land.
        let inner = Arc::clone(&client.router.inner);
        let claim = inner.try_claim(&session_id).ok().expect("claim session");
        let turn_id = TurnId::generate();
        let active = inner.expose_admitting_turn(&session_id, turn_id.clone());

        let steered = client
            .call(
                "turn/steer",
                json!({
                    "session_id": session_id,
                    "turn_id": turn_id,
                    "input": [{"kind": "text", "text": "also add tests"}],
                }),
            )
            .await;
        assert_eq!(steered["result"]["accepted"], true, "{steered}");
        let interrupted = client
            .call(
                "turn/interrupt",
                json!({"session_id": session_id, "turn_id": turn_id}),
            )
            .await;
        assert_eq!(interrupted["result"]["accepted"], true, "{interrupted}");
        assert!(
            active.cancel.is_cancelled(),
            "the admitted turn must see the interrupt"
        );
        assert_eq!(active.steer.pending_len(), 1);
        drop(claim);
    }

    #[tokio::test]
    async fn session_approval_mode_survives_router_restart() {
        let provider = Arc::new(ScriptedProvider::new(Vec::new()));
        let (_dir, assembled) = assemble_with(provider).await;
        assert_ne!(assembled.spec().approval.mode, ApprovalMode::ReadOnly);

        let (peer, frames) = client_channel();
        let mut client = TestClient::new(RpcRouter::new(Arc::clone(&assembled), peer), frames);
        initialize(&mut client).await;
        let created = client
            .call("session/create", json!({"approval_mode": "read_only"}))
            .await;
        assert_eq!(created["result"]["approval_mode"], "read_only");
        let session_id: SessionId =
            serde_json::from_value(created["result"]["session_id"].clone()).expect("session id");

        // A fresh router has no in-memory session metadata, as after a host restart.
        let (restarted_peer, _restarted_frames) = client_channel();
        let restarted = RpcRouter::new(Arc::clone(&assembled), restarted_peer);
        let events = assembled
            .store()
            .read_all(&session_id)
            .await
            .expect("read events");
        assert_eq!(
            restarted.inner.session_approval_mode(&session_id, &events),
            ApprovalMode::ReadOnly
        );
    }

    #[tokio::test]
    async fn load_recovers_stranded_turn_then_reconcile_resolve_resume() {
        let provider = Arc::new(ScriptedProvider::new(vec![text_response("recovered")]));
        let (_dir, assembled) = assemble_with(provider).await;
        let (peer, frames) = client_channel();
        let mut client = TestClient::new(RpcRouter::new(Arc::clone(&assembled), peer), frames);
        initialize(&mut client).await;

        let store = assembled.store();
        let session_id = SessionId::generate();
        store
            .create_session(&session_id)
            .await
            .expect("create session");
        let turn_id = TurnId::generate();
        let step_id = StepId::generate();
        let effect_id = EffectId::generate();
        let call_id = ToolCallId::new("call_stranded").expect("call id");
        let mut seq = 0_u64;
        let mut envelope = |payload: SessionEventPayload| {
            let envelope = SessionEventEnvelope {
                seq: EventSeq::new(seq),
                timestamp_ms: 1_000 + seq,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::ModelEligible,
                ignorable: false,
                payload,
            };
            seq += 1;
            envelope
        };
        let envelopes = vec![
            envelope(SessionEventPayload::SessionCreated {
                session_id: session_id.clone(),
                approval_mode: None,
            }),
            envelope(SessionEventPayload::TurnStarted {
                turn_id: turn_id.clone(),
            }),
            envelope(SessionEventPayload::TurnStateChanged {
                turn_id: turn_id.clone(),
                from: TurnState::Idle,
                to: TurnState::Running,
                reason: "start".to_owned(),
            }),
            envelope(SessionEventPayload::UserInput {
                message: Message::text(Role::User, "deploy the thing"),
                turn_id: Some(turn_id.clone()),
                source: Some(UserInputSource::Initial),
            }),
            envelope(SessionEventPayload::EffectPrepared {
                turn_id: turn_id.clone(),
                step_id,
                effect_id: effect_id.clone(),
                call_id: call_id.clone(),
                declaration: EffectDeclaration {
                    effect_class: EffectClass::NonIdempotentExternal,
                    resource_scope: "test:external".to_owned(),
                    requires_idempotency_key: false,
                },
                idempotency_key: None,
            }),
            envelope(SessionEventPayload::EffectTransitioned {
                turn_id: turn_id.clone(),
                effect_id: effect_id.clone(),
                call_id: call_id.clone(),
                state: EffectState::Dispatched,
                evidence_note: None,
            }),
        ];
        for envelope in envelopes {
            store
                .append(&session_id, envelope)
                .await
                .expect("append stranded log");
        }

        let loaded = client
            .call(
                "session/load",
                json!({"session_id": session_id.as_str(), "from_seq": 0}),
            )
            .await;
        assert_eq!(
            loaded["result"]["session"]["last_turn_state"],
            "awaiting_reconcile"
        );
        assert_eq!(loaded["result"]["active_turn_id"], turn_id.as_str());
        let unsettled = loaded["result"]["unsettled_effects"]
            .as_array()
            .expect("unsettled effects");
        assert_eq!(unsettled.len(), 1);
        assert_eq!(unsettled[0]["state"], "dispatched");
        assert_eq!(unsettled[0]["effect_id"], effect_id.as_str());
        let replayed_count = loaded["result"]["replayed_count"]
            .as_u64()
            .expect("replayed count");
        let replay = client.take_notifications();
        let replay_seqs = persisted_seqs(&replay);
        assert_eq!(replay_seqs.len() as u64, replayed_count);
        assert_eq!(
            replay_seqs,
            (0..replayed_count).collect::<Vec<_>>(),
            "replay must include the recovery events contiguously"
        );

        let reconciled = client
            .call(
                "turn/reconcile",
                json!({"session_id": session_id.as_str(), "turn_id": turn_id.as_str()}),
            )
            .await;
        assert_eq!(reconciled["result"]["all_settled"], false);
        let item = &reconciled["result"]["items"][0];
        assert_eq!(item["effect_id"], effect_id.as_str());
        assert_eq!(item["outcome"]["kind"], "requires_manual_review");
        assert_eq!(item["resulting_state"], "unknown_outcome");

        let resolved = client
            .call(
                "effect/resolve",
                json!({
                    "session_id": session_id.as_str(),
                    "turn_id": turn_id.as_str(),
                    "effect_id": effect_id.as_str(),
                    "outcome": {"kind": "confirmed_not_applied", "reason": "verified absent upstream"},
                }),
            )
            .await;
        assert_eq!(resolved["result"]["resulting_state"], "failed");
        assert_eq!(resolved["result"]["all_settled"], true);

        let resumed = client
            .call(
                "turn/resume",
                json!({"session_id": session_id.as_str(), "turn_id": turn_id.as_str()}),
            )
            .await;
        assert_eq!(resumed["result"]["turn_id"], turn_id.as_str());
        client.drain_notifications_until(is_turn_ended).await;
        let events = client.take_notifications();
        let ended = events
            .iter()
            .find(|frame| is_turn_ended(frame))
            .expect("turn_ended after resume");
        assert_eq!(
            ended["params"]["event"]["payload"]["final_state"],
            "verified_complete"
        );
    }
}
