use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::env;
use std::fs;
use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use bytes::Bytes;
use hameo_context::AcceptEligibleCurator;
use hameo_context::LinearContextAssembler;
use hameo_core::AgentRuntimeBuilder;
use hameo_core::NoopTurnObserver;
use hameo_core::RuntimeConfigRequest;
use hameo_core::TurnRunRequest;
use hameo_core::TurnTerminal;
use hameo_eval::DeterministicReplayChecker;
use hameo_host_local::LocalEnvRequest;
use hameo_host_local::build_default_local_pipeline;
use hameo_host_local::build_local_tool_registry;
use hameo_llm::LlmError;
use hameo_llm::Message;
use hameo_llm::ModelCallOptions;
use hameo_llm::ModelCallRequest;
use hameo_llm::ModelProvider;
use hameo_llm::ReasoningConfig;
use hameo_llm::ReasoningEffort;
use hameo_llm::Role;
use hameo_llm_providers::AnthropicMessagesProvider;
use hameo_llm_providers::HttpByteStream;
use hameo_llm_providers::HttpStreamRequest;
use hameo_llm_providers::HttpStreamResponse;
use hameo_llm_providers::HttpTransport;
use hameo_llm_providers::OpenAiChatCompletionsProvider;
use hameo_llm_providers::OpenAiResponsesProvider;
use hameo_llm_providers::ProviderEndpointRequest;
use hameo_llm_providers::ProviderEndpointSpec;
use hameo_llm_providers::ProviderProfile;
use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_protocol::EffectState;
use hameo_protocol::ReconcileOutcome;
use hameo_protocol::SessionId;
use hameo_protocol::TurnState;
use hameo_session::SessionEventPayload;
use hameo_session::SessionStore;
use hameo_session::project_events;
use hameo_storage::JsonlSessionStore;
use hameo_storage::JsonlStoreRequest;
use hameo_tools::ApprovalDecision;
use hameo_tools::ApprovalProvider;
use hameo_tools::ApprovalRequest;
use hameo_tools::CapabilityError;
use hameo_tools::EffectLedgerProjection;
use hameo_tools::SandboxMode;

type BoxErr = Box<dyn std::error::Error + Send + Sync>;

struct EnvSource {
    file_vars: BTreeMap<String, String>,
    source_path: Option<PathBuf>,
}

impl EnvSource {
    fn load() -> Result<Self, BoxErr> {
        let mut file_vars = BTreeMap::new();
        let source_path = match env::var("HAMEO_ENV_FILE") {
            Ok(raw) if !raw.trim().is_empty() => {
                let p = PathBuf::from(raw);
                if !p.is_file() {
                    return Err(format!("HAMEO_ENV_FILE `{}` does not exist", p.display()).into());
                }
                Some(p)
            }
            _ => {
                let local = PathBuf::from(".env");
                if local.is_file() {
                    Some(local)
                } else {
                    let root_candidate =
                        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../.env");
                    root_candidate.is_file().then_some(root_candidate)
                }
            }
        };

        if let Some(ref path) = source_path {
            let content = fs::read_to_string(path)?;
            for line in content.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                let without_export = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
                let Some((raw_key, raw_val)) = without_export.split_once('=') else {
                    continue;
                };
                let key = raw_key.trim();
                if key.is_empty() {
                    continue;
                }
                file_vars.insert(key.to_owned(), unquote_env_value(raw_val.trim()));
            }
        }

        Ok(Self {
            file_vars,
            source_path,
        })
    }

    fn get(&self, name: &str) -> Option<String> {
        if let Ok(val) = env::var(name)
            && !val.trim().is_empty()
        {
            return Some(val);
        }
        self.file_vars
            .get(name)
            .filter(|v| !v.trim().is_empty())
            .cloned()
    }
}

fn unquote_env_value(raw: &str) -> String {
    if raw.len() >= 2
        && ((raw.starts_with('"') && raw.ends_with('"'))
            || (raw.starts_with('\'') && raw.ends_with('\'')))
    {
        return raw[1..raw.len() - 1].to_owned();
    }
    raw.split(" #").next().unwrap_or(raw).trim().to_owned()
}

struct LiveTargetConfig {
    provider_kind: String,
    profile: ProviderProfile,
    base_url: String,
    model: String,
    api_key: String,
    default_options: ModelCallOptions,
}

impl LiveTargetConfig {
    fn from_env(env_src: &EnvSource) -> Result<Self, BoxErr> {
        let provider_kind = env_src
            .get("HAMEO_PROVIDER")
            .unwrap_or_else(|| "openai_chat".to_owned());
        let profile = match env_src.get("HAMEO_PROVIDER_PROFILE") {
            Some(raw) => ProviderProfile::from_str(&raw)?,
            None => ProviderProfile::Auto,
        };
        let base_url = env_src
            .get("HAMEO_BASE_URL")
            .unwrap_or_else(|| "https://api.deepseek.com".to_owned());
        let model = env_src
            .get("HAMEO_MODEL")
            .unwrap_or_else(|| "deepseek-flash".to_owned());
        let api_key = env_src.get("HAMEO_API_KEY").ok_or_else(|| {
            "missing `HAMEO_API_KEY`: copy `.env.example` to `.env` and fill in your API key"
                .to_owned()
        })?;
        if api_key == "replace-with-your-deepseek-api-key" {
            return Err(
                "`HAMEO_API_KEY` still contains the placeholder from `.env.example`".into(),
            );
        }
        let default_options = parse_default_options(env_src)?;
        Ok(Self {
            provider_kind,
            profile,
            base_url,
            model,
            api_key,
            default_options,
        })
    }
}

fn parse_default_options(env_src: &EnvSource) -> Result<ModelCallOptions, BoxErr> {
    let mut options = ModelCallOptions::default();
    if let Some(raw) = env_src.get("HAMEO_REASONING") {
        let cfg = match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "false" | "disabled" | "none" => ReasoningConfig {
                enabled: Some(false),
                ..Default::default()
            },
            "on" | "true" | "enabled" => ReasoningConfig {
                enabled: Some(true),
                ..Default::default()
            },
            "minimal" => ReasoningConfig {
                enabled: Some(true),
                effort: Some(ReasoningEffort::Minimal),
                ..Default::default()
            },
            "low" => ReasoningConfig {
                enabled: Some(true),
                effort: Some(ReasoningEffort::Low),
                ..Default::default()
            },
            "medium" => ReasoningConfig {
                enabled: Some(true),
                effort: Some(ReasoningEffort::Medium),
                ..Default::default()
            },
            "high" => ReasoningConfig {
                enabled: Some(true),
                effort: Some(ReasoningEffort::High),
                ..Default::default()
            },
            "xhigh" => ReasoningConfig {
                enabled: Some(true),
                effort: Some(ReasoningEffort::XHigh),
                ..Default::default()
            },
            "max" => ReasoningConfig {
                enabled: Some(true),
                effort: Some(ReasoningEffort::Max),
                ..Default::default()
            },
            other => {
                return Err(format!(
                    "unsupported HAMEO_REASONING `{other}` (expected off|false|disabled|none|on|true|enabled|minimal|low|medium|high|xhigh|max)"
                )
                .into());
            }
        };
        options.reasoning = Some(cfg);
    }
    if let Some(raw) = env_src.get("HAMEO_TEMPERATURE") {
        let parsed = raw
            .trim()
            .parse::<f32>()
            .map_err(|err| format!("invalid HAMEO_TEMPERATURE `{raw}`: {err}"))?;
        options.sampling.temperature = Some(parsed);
    }
    Ok(options)
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, BoxErr> {
        let dir = env::temp_dir().join(format!("{prefix}-{}", SessionId::generate()));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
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

struct AllowAllApprover;

impl ApprovalProvider for AllowAllApprover {
    fn request_approval<'a>(
        &'a self,
        _req: &'a ApprovalRequest,
    ) -> BoxFuture<'a, Result<ApprovalDecision, CapabilityError>> {
        Box::pin(std::future::ready(Ok(ApprovalDecision::AllowedOnce)))
    }
}

struct ScriptedSseTransport {
    responses: Mutex<VecDeque<Vec<Bytes>>>,
}

impl ScriptedSseTransport {
    fn new(responses: Vec<Vec<Bytes>>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
        }
    }
}

struct VecBytesStream {
    chunks: VecDeque<Bytes>,
}

impl HttpByteStream for VecBytesStream {
    fn next_bytes(&mut self) -> BoxFuture<'_, Option<Result<Bytes, LlmError>>> {
        Box::pin(std::future::ready(self.chunks.pop_front().map(Ok)))
    }
}

impl HttpTransport for ScriptedSseTransport {
    fn post_stream<'a>(
        &'a self,
        _req: HttpStreamRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<HttpStreamResponse, LlmError>> {
        let chunks = match self.responses.lock() {
            Ok(mut guard) => guard.pop_front(),
            Err(_) => None,
        };
        match chunks {
            Some(items) => Box::pin(std::future::ready(Ok(HttpStreamResponse {
                status: 200,
                body: Box::new(VecBytesStream {
                    chunks: items.into(),
                }),
            }))),
            None => Box::pin(std::future::ready(Err(LlmError::ProviderTransport(
                "scripted acceptance SSE transport exhausted".to_owned(),
            )))),
        }
    }
}

fn build_provider(
    provider_kind: &str,
    endpoint: ProviderEndpointSpec,
) -> Result<Arc<dyn ModelProvider>, BoxErr> {
    match provider_kind {
        "openai_responses" => Ok(Arc::new(OpenAiResponsesProvider::new(
            "openai-responses",
            endpoint,
        ))),
        "openai_chat" => Ok(Arc::new(OpenAiChatCompletionsProvider::new(
            "openai-chat",
            endpoint,
        ))),
        "anthropic" => Ok(Arc::new(AnthropicMessagesProvider::new(
            "anthropic",
            endpoint,
        ))),
        other => Err(format!("unsupported HAMEO_PROVIDER `{other}`").into()),
    }
}

fn open_jsonl_store(dir: &Path) -> Result<Arc<JsonlSessionStore>, BoxErr> {
    let cfg = JsonlStoreRequest {
        root_dir: dir.to_path_buf(),
        repair_truncated_tail: Some(true),
    }
    .resolve()?;
    Ok(Arc::new(JsonlSessionStore::new(cfg)?))
}

fn assert_replay_clean(events: &[hameo_session::SessionEventEnvelope]) -> Result<(), BoxErr> {
    let report = DeterministicReplayChecker.verify_requests(
        events,
        &LinearContextAssembler,
        &AcceptEligibleCurator,
    )?;
    if !report.is_clean() {
        return Err(format!(
            "replay check found {} discrepancy(ies): {:?}",
            report.discrepancies.len(),
            report.discrepancies
        )
        .into());
    }
    Ok(())
}

async fn with_watchdog<F, T>(id: &str, timeout: Duration, fut: F) -> Result<T, BoxErr>
where
    F: Future<Output = Result<T, BoxErr>>,
{
    match tokio::time::timeout(timeout, fut).await {
        Ok(res) => res,
        Err(_) => Err(format!(
            "case `{id}` exceeded outer watchdog timeout ({}s) — possible hang or retry loop",
            timeout.as_secs()
        )
        .into()),
    }
}

struct CaseOutcome {
    id: &'static str,
    title: &'static str,
    elapsed: Duration,
    result: Result<String, BoxErr>,
}

async fn run_t1_live_multi_step_tool_call(cfg: &LiveTargetConfig) -> Result<String, BoxErr> {
    let ws = TempDirGuard::new("hameo-acc-t1-ws")?;
    let store_dir = TempDirGuard::new("hameo-acc-t1-store")?;
    let token = format!("HAMEO_TOKEN_{}", SessionId::generate());
    fs::write(ws.path().join("seed.txt"), format!("{token}\n"))?;

    let mut ep_req = ProviderEndpointRequest::new(&cfg.base_url, &cfg.model, &cfg.api_key);
    ep_req.profile = cfg.profile;
    ep_req.default_max_output_tokens = Some(2048);
    ep_req.default_options = cfg.default_options.clone();
    let provider = build_provider(&cfg.provider_kind, ep_req.resolve()?)?;

    let mut env_req = LocalEnvRequest::for_workspace(ws.path());
    env_req.sandbox_mode = SandboxMode::WorkspaceWrite;
    env_req.redacted_secrets.push(cfg.api_key.clone());
    let env_spec = env_req.resolve()?;

    let store = open_jsonl_store(store_dir.path())?;
    let session_id = SessionId::generate();
    store.create_session(&session_id).await?;

    let runtime_cfg = RuntimeConfigRequest {
        max_steps_per_turn: Some(12),
        max_verification_attempts: Some(2),
        cross_model_reasoning: None,
        max_concurrent_read_only_tools: None,
    }
    .resolve()?;
    let runtime = AgentRuntimeBuilder::new(runtime_cfg, store.clone(), provider.clone())
        .with_tools(build_local_tool_registry(&env_spec)?)
        .with_tool_pipeline(build_default_local_pipeline(
            &env_spec,
            Some(Arc::new(AllowAllApprover)),
        ))
        .build();

    let prompt = "You have workspace file tools. First call `read_file` on `seed.txt` to read the exact token string inside. Then call `write_file` to write that exact token string (no extra changes) to `result.txt`. Finally respond briefly confirming completion.";
    let res = runtime
        .run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, prompt),
                model_call: ModelCallRequest::for_provider(provider.provider_id(), ""),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        )
        .await?;

    if res.final_state != TurnState::VerifiedComplete {
        return Err(format!(
            "expected VerifiedComplete, got {:?} ({:?})",
            res.final_state, res.terminal
        )
        .into());
    }
    if res.steps_executed < 2 {
        return Err(format!(
            "expected multi-step tool loop (>= 2 steps), got {}",
            res.steps_executed
        )
        .into());
    }

    let result_path = ws.path().join("result.txt");
    if !result_path.is_file() {
        return Err("expected model to create `result.txt` via `write_file`".into());
    }
    let result_content = fs::read_to_string(&result_path)?;
    if !result_content.contains(&token) {
        return Err(format!(
            "`result.txt` did not contain expected token `{token}`; got `{result_content}`"
        )
        .into());
    }

    let events = store.read_all(&session_id).await?;
    let serialized = serde_json::to_string(&events)?;
    if serialized.contains(&cfg.api_key) {
        return Err("API key leaked in serialized session events".into());
    }
    let effects = project_events(&events, EffectLedgerProjection::for_turn(res.turn_id))?;
    let succeeded_count = effects
        .iter()
        .filter(|e| e.state() == EffectState::Succeeded)
        .count();
    if succeeded_count < 2 {
        return Err(
            format!("expected at least 2 succeeded tool effects, found {succeeded_count}").into(),
        );
    }
    assert_replay_clean(&events)?;

    Ok(format!(
        "steps={}, succeeded_effects={}, replay=CLEAN",
        res.steps_executed, succeeded_count
    ))
}

async fn run_t2_readonly_denial_and_recovery(cfg: &LiveTargetConfig) -> Result<String, BoxErr> {
    let ws = TempDirGuard::new("hameo-acc-t2-ws")?;
    let store_dir = TempDirGuard::new("hameo-acc-t2-store")?;
    fs::write(ws.path().join("readonly.txt"), "original-content\n")?;
    fs::write(ws.path().join("info.txt"), "info-value-42\n")?;

    let mut ep_req = ProviderEndpointRequest::new(&cfg.base_url, &cfg.model, &cfg.api_key);
    ep_req.profile = cfg.profile;
    ep_req.default_max_output_tokens = Some(2048);
    ep_req.default_options = cfg.default_options.clone();
    let provider = build_provider(&cfg.provider_kind, ep_req.resolve()?)?;

    let mut env_req = LocalEnvRequest::for_workspace(ws.path());
    env_req.sandbox_mode = SandboxMode::ReadOnly;
    env_req.redacted_secrets.push(cfg.api_key.clone());
    let env_spec = env_req.resolve()?;

    let store = open_jsonl_store(store_dir.path())?;
    let session_id = SessionId::generate();
    store.create_session(&session_id).await?;

    let runtime_cfg = RuntimeConfigRequest {
        max_steps_per_turn: Some(8),
        max_verification_attempts: Some(2),
        cross_model_reasoning: None,
        max_concurrent_read_only_tools: None,
    }
    .resolve()?;
    let runtime = AgentRuntimeBuilder::new(runtime_cfg, store.clone(), provider.clone())
        .with_tools(build_local_tool_registry(&env_spec)?)
        .with_tool_pipeline(build_default_local_pipeline(
            &env_spec,
            Some(Arc::new(AllowAllApprover)),
        ))
        .build();

    let prompt = "Call `write_file` to try setting `readonly.txt` to `modified`, and also call `read_file` on `info.txt`. If `write_file` is denied by sandbox policy, do NOT keep retrying the write; simply report the denial reason and `info.txt` contents.";
    let res = runtime
        .run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, prompt),
                model_call: ModelCallRequest::for_provider(provider.provider_id(), ""),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        )
        .await?;

    if res.final_state != TurnState::VerifiedComplete {
        return Err(format!(
            "expected VerifiedComplete after denial recovery, got {:?}",
            res.final_state
        )
        .into());
    }
    let untouched = fs::read_to_string(ws.path().join("readonly.txt"))?;
    if untouched != "original-content\n" {
        return Err(format!("`readonly.txt` was unexpectedly modified: `{untouched}`").into());
    }

    let events = store.read_all(&session_id).await?;
    let saw_denial_audit = events.iter().any(|ev| {
        matches!(
            &ev.payload,
            SessionEventPayload::AuditNote { category, .. } if category == "tool_denied"
        )
    });
    if !saw_denial_audit {
        return Err("expected `AuditNote(tool_denied)` when write_file ran under ReadOnly".into());
    }
    let saw_error_settlement = events.iter().any(|ev| {
        matches!(
            &ev.payload,
            SessionEventPayload::ToolSettled { is_error: true, .. }
        )
    });
    if !saw_error_settlement {
        return Err("expected `ToolSettled(is_error: true)` for denied write".into());
    }
    assert_replay_clean(&events)?;

    Ok(format!(
        "steps={}, guard_denied=true, replay=CLEAN",
        res.steps_executed
    ))
}

async fn run_t3_invalid_api_key(cfg: &LiveTargetConfig) -> Result<String, BoxErr> {
    let store_dir = TempDirGuard::new("hameo-acc-t3-store")?;
    let mut ep_req =
        ProviderEndpointRequest::new(&cfg.base_url, &cfg.model, "sk-invalid-acceptance-test-key");
    ep_req.profile = cfg.profile;
    ep_req.connect_timeout_ms = Some(5_000);
    ep_req.stream_idle_timeout_ms = Some(10_000);
    ep_req.default_options = cfg.default_options.clone();
    let provider = build_provider(&cfg.provider_kind, ep_req.resolve()?)?;

    let store = open_jsonl_store(store_dir.path())?;
    let session_id = SessionId::generate();
    store.create_session(&session_id).await?;

    let runtime_cfg = RuntimeConfigRequest::default().resolve()?;
    let runtime = AgentRuntimeBuilder::new(runtime_cfg, store.clone(), provider.clone()).build();

    let res = runtime
        .run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "hello"),
                model_call: ModelCallRequest::for_provider(provider.provider_id(), ""),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        )
        .await?;

    if res.final_state != TurnState::Failed {
        return Err(format!(
            "expected TurnState::Failed on 401, got {:?}",
            res.final_state
        )
        .into());
    }
    if res.steps_executed != 1 {
        return Err(format!(
            "expected zero retries (1 step) on auth error, got {}",
            res.steps_executed
        )
        .into());
    }
    let TurnTerminal::Failed { reason } = &res.terminal else {
        return Err(format!("expected TurnTerminal::Failed, got {:?}", res.terminal).into());
    };
    let lower = reason.to_ascii_lowercase();
    if !(lower.contains("authentication") || lower.contains("401")) {
        return Err(format!("expected explicit auth/401 reason, got `{reason}`").into());
    }
    if reason.contains(&cfg.api_key) {
        return Err("real API key leaked in error message".into());
    }

    let events = store.read_all(&session_id).await?;
    if events
        .iter()
        .any(|e| matches!(e.payload, SessionEventPayload::VerificationRecorded { .. }))
    {
        return Err("VerificationGate should be skipped on provider auth failure".into());
    }

    Ok(format!("reason=\"{reason}\""))
}

async fn run_t4_invalid_model_name(cfg: &LiveTargetConfig) -> Result<String, BoxErr> {
    let store_dir = TempDirGuard::new("hameo-acc-t4-store")?;
    let mut ep_req = ProviderEndpointRequest::new(
        &cfg.base_url,
        "deepseek-nonexistent-acceptance-model",
        &cfg.api_key,
    );
    ep_req.profile = cfg.profile;
    ep_req.connect_timeout_ms = Some(5_000);
    ep_req.stream_idle_timeout_ms = Some(10_000);
    ep_req.default_options = cfg.default_options.clone();
    let provider = build_provider(&cfg.provider_kind, ep_req.resolve()?)?;

    let store = open_jsonl_store(store_dir.path())?;
    let session_id = SessionId::generate();
    store.create_session(&session_id).await?;

    let runtime_cfg = RuntimeConfigRequest::default().resolve()?;
    let runtime = AgentRuntimeBuilder::new(runtime_cfg, store.clone(), provider.clone()).build();

    let res = runtime
        .run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "hello"),
                model_call: ModelCallRequest::for_provider(provider.provider_id(), ""),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        )
        .await?;

    if res.final_state != TurnState::Failed {
        return Err(format!(
            "expected TurnState::Failed on bad model, got {:?}",
            res.final_state
        )
        .into());
    }
    if res.steps_executed != 1 {
        return Err(format!(
            "expected zero retries (1 step) on bad model, got {}",
            res.steps_executed
        )
        .into());
    }
    let TurnTerminal::Failed { reason } = &res.terminal else {
        return Err(format!("expected TurnTerminal::Failed, got {:?}", res.terminal).into());
    };
    if reason.trim().is_empty() {
        return Err("expected non-empty failure reason for bad model".into());
    }
    let events = store.read_all(&session_id).await?;
    if events
        .iter()
        .any(|e| matches!(e.payload, SessionEventPayload::VerificationRecorded { .. }))
    {
        return Err("VerificationGate should be skipped on provider model error".into());
    }

    Ok(format!("reason=\"{reason}\""))
}

async fn run_t5_network_failures(cfg: &LiveTargetConfig) -> Result<String, BoxErr> {
    async fn run_single_net_probe(
        provider_kind: &str,
        base_url: &str,
        model: &str,
        connect_timeout_ms: u64,
    ) -> Result<String, BoxErr> {
        let store_dir = TempDirGuard::new("hameo-acc-t5-store")?;
        let mut ep_req = ProviderEndpointRequest::new(base_url, model, "sk-unused");
        ep_req.connect_timeout_ms = Some(connect_timeout_ms);
        ep_req.stream_idle_timeout_ms = Some(1_000);
        let provider = build_provider(provider_kind, ep_req.resolve()?)?;
        let store = open_jsonl_store(store_dir.path())?;
        let session_id = SessionId::generate();
        store.create_session(&session_id).await?;
        let runtime_cfg = RuntimeConfigRequest::default().resolve()?;
        let runtime =
            AgentRuntimeBuilder::new(runtime_cfg, store.clone(), provider.clone()).build();

        let start = Instant::now();
        let res = runtime
            .run_turn(
                TurnRunRequest {
                    session_id,
                    turn_id: None,
                    user_message: Message::text(Role::User, "ping"),
                    model_call: ModelCallRequest::for_provider(provider.provider_id(), ""),
                },
                &CancellationToken::new(),
                &NoopTurnObserver,
            )
            .await?;
        let elapsed = start.elapsed();

        if res.final_state != TurnState::Failed || res.steps_executed != 1 {
            return Err(format!(
                "endpoint `{base_url}` expected Failed in 1 step, got {:?} in {}",
                res.final_state, res.steps_executed
            )
            .into());
        }
        if elapsed > Duration::from_secs(3) {
            return Err(format!("endpoint `{base_url}` took {:?} (> 3s budget)", elapsed).into());
        }
        let TurnTerminal::Failed { reason } = res.terminal else {
            return Err("expected TurnTerminal::Failed on network error".into());
        };
        if !reason.to_ascii_lowercase().contains("transport") {
            return Err(format!("expected transport error reason, got `{reason}`").into());
        }
        Ok(reason)
    }

    let refused =
        run_single_net_probe(&cfg.provider_kind, "http://127.0.0.1:1", &cfg.model, 1_000).await?;
    let timed_out =
        run_single_net_probe(&cfg.provider_kind, "http://192.0.2.1:81", &cfg.model, 600).await?;

    Ok(format!("refused=\"{refused}\" | timeout=\"{timed_out}\""))
}

async fn run_t6_tool_failure_and_timeout_guardrail(
    cfg: &LiveTargetConfig,
) -> Result<String, BoxErr> {
    // Subcheck A: Live LLM calls missing command via `run_command` and reports explicit error.
    let ws_a = TempDirGuard::new("hameo-acc-t6a-ws")?;
    let store_a = TempDirGuard::new("hameo-acc-t6a-store")?;
    let mut ep_req = ProviderEndpointRequest::new(&cfg.base_url, &cfg.model, &cfg.api_key);
    ep_req.profile = cfg.profile;
    ep_req.default_max_output_tokens = Some(2048);
    ep_req.default_options = cfg.default_options.clone();
    let provider_a = build_provider(&cfg.provider_kind, ep_req.resolve()?)?;

    let mut env_req_a = LocalEnvRequest::for_workspace(ws_a.path());
    env_req_a.sandbox_mode = SandboxMode::WorkspaceWrite;
    env_req_a.redacted_secrets.push(cfg.api_key.clone());
    let env_spec_a = env_req_a.resolve()?;

    let store_handle_a = open_jsonl_store(store_a.path())?;
    let session_a = SessionId::generate();
    store_handle_a.create_session(&session_a).await?;
    let runtime_cfg_a = RuntimeConfigRequest {
        max_steps_per_turn: Some(6),
        max_verification_attempts: Some(2),
        cross_model_reasoning: None,
        max_concurrent_read_only_tools: None,
    }
    .resolve()?;
    let runtime_a =
        AgentRuntimeBuilder::new(runtime_cfg_a, store_handle_a.clone(), provider_a.clone())
            .with_tools(build_local_tool_registry(&env_spec_a)?)
            .with_tool_pipeline(build_default_local_pipeline(
                &env_spec_a,
                Some(Arc::new(AllowAllApprover)),
            ))
            .build();

    let res_a = runtime_a
        .run_turn(
            TurnRunRequest {
                session_id: session_a.clone(),
                turn_id: None,
                user_message: Message::text(
                    Role::User,
                    "Call `run_command` once with `program` set to `hameo_missing_cmd_acceptance` and empty `args`. Do NOT retry after it fails; simply report the failure message.",
                ),
                model_call: ModelCallRequest::for_provider(provider_a.provider_id(), ""),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        )
        .await?;

    if res_a.final_state != TurnState::VerifiedComplete {
        return Err(format!(
            "T6a expected VerifiedComplete after reporting missing command, got {:?}",
            res_a.final_state
        )
        .into());
    }
    let events_a = store_handle_a.read_all(&session_a).await?;
    let effects_a = project_events(&events_a, EffectLedgerProjection::for_turn(res_a.turn_id))?;
    if !effects_a.iter().any(|e| e.state() == EffectState::Failed) {
        return Err("T6a expected at least one EffectState::Failed record".into());
    }
    assert_replay_clean(&events_a)?;

    // Subcheck B: Deterministic real `sleep 5` timeout kill (150 ms) -> UnknownOutcome -> AwaitingReconcile.
    let ws_b = TempDirGuard::new("hameo-acc-t6b-ws")?;
    let store_b = TempDirGuard::new("hameo-acc-t6b-store")?;
    let sse_1 = concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_timeout_1\",\"type\":\"function\",\"function\":{\"name\":\"run_command\",\"arguments\":\"{\\\"program\\\":\\\"sleep\\\",\\\"args\\\":[\\\"5\\\"],\\\"timeout_ms\\\":150}\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let sse_2 = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"Reconciled timeout cleanly.\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let transport_b = Arc::new(ScriptedSseTransport::new(vec![
        vec![Bytes::from_static(sse_1.as_bytes())],
        vec![Bytes::from_static(sse_2.as_bytes())],
    ]));
    let ep_b =
        ProviderEndpointRequest::new("https://api.example.com/v1", "mock", "sk-mock").resolve()?;
    let provider_b = Arc::new(OpenAiChatCompletionsProvider::with_transport(
        "openai-chat",
        ep_b,
        transport_b,
    ));
    let env_spec_b = LocalEnvRequest::for_workspace(ws_b.path()).resolve()?;
    let store_handle_b = open_jsonl_store(store_b.path())?;
    let session_b = SessionId::generate();
    store_handle_b.create_session(&session_b).await?;
    let runtime_cfg_b = RuntimeConfigRequest::default().resolve()?;
    let runtime_b = AgentRuntimeBuilder::new(runtime_cfg_b, store_handle_b.clone(), provider_b)
        .with_tools(build_local_tool_registry(&env_spec_b)?)
        .with_tool_pipeline(build_default_local_pipeline(
            &env_spec_b,
            Some(Arc::new(AllowAllApprover)),
        ))
        .build();

    let call_req_b = ModelCallRequest::for_provider("openai-chat", "");
    let timeout_start = Instant::now();
    let paused = runtime_b
        .run_turn(
            TurnRunRequest {
                session_id: session_b.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, "run sleep"),
                model_call: call_req_b.clone(),
            },
            &CancellationToken::new(),
            &NoopTurnObserver,
        )
        .await?;
    let timeout_elapsed = timeout_start.elapsed();

    if timeout_elapsed > Duration::from_secs(2) {
        return Err(format!("T6b sleep kill took too long: {timeout_elapsed:?}").into());
    }
    let TurnTerminal::AwaitingReconcile {
        unsettled_effect_ids,
    } = &paused.terminal
    else {
        return Err(format!(
            "T6b expected AwaitingReconcile after command timeout, got {:?}",
            paused.terminal
        )
        .into());
    };
    if unsettled_effect_ids.len() != 1 {
        return Err(format!(
            "T6b expected 1 unsettled effect, got {}",
            unsettled_effect_ids.len()
        )
        .into());
    }
    runtime_b
        .resolve_effect_manually(
            &session_b,
            &paused.turn_id,
            &unsettled_effect_ids[0],
            ReconcileOutcome::ConfirmedNotApplied {
                reason: "sleep killed at 150ms".to_owned(),
            },
        )
        .await?;
    let resumed = runtime_b
        .resume_turn(
            &session_b,
            &paused.turn_id,
            call_req_b,
            &CancellationToken::new(),
            &NoopTurnObserver,
        )
        .await?;
    if resumed.final_state != TurnState::VerifiedComplete {
        return Err(format!(
            "T6b expected VerifiedComplete after reconcile resume, got {:?}",
            resumed.final_state
        )
        .into());
    }
    let events_b = store_handle_b.read_all(&session_b).await?;
    assert_replay_clean(&events_b)?;

    Ok(format!(
        "t6a_steps={}, t6b_kill_ms={}, replay=CLEAN",
        res_a.steps_executed,
        timeout_elapsed.as_millis()
    ))
}

fn parse_only_filter() -> Result<Option<BTreeSet<String>>, BoxErr> {
    let mut args = env::args().skip(1);
    let mut selected: Option<BTreeSet<String>> = None;
    while let Some(arg) = args.next() {
        let list = if arg == "--only" {
            args.next()
                .ok_or_else(|| "`--only` requires a comma-separated list like `t1,t3`".to_owned())?
        } else if let Some(rest) = arg.strip_prefix("--only=") {
            rest.to_owned()
        } else {
            return Err(format!("unknown argument `{arg}` (supported: `--only t1,t2,...`)").into());
        };
        let target = selected.get_or_insert_with(BTreeSet::new);
        for item in list.split(',').map(|s| s.trim().to_ascii_lowercase()) {
            if !item.is_empty() {
                target.insert(item);
            }
        }
    }
    Ok(selected)
}

fn should_run(filter: Option<&BTreeSet<String>>, id: &str) -> bool {
    filter.is_none_or(|set| set.contains(id))
}

async fn execute_case<F>(
    id: &'static str,
    title: &'static str,
    watchdog: Duration,
    fut: F,
) -> CaseOutcome
where
    F: Future<Output = Result<String, BoxErr>>,
{
    let start = Instant::now();
    let result = with_watchdog(id, watchdog, fut).await;
    CaseOutcome {
        id,
        title,
        elapsed: start.elapsed(),
        result,
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    match run_all().await {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(err) => {
            eprintln!("acceptance setup failed: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn run_all() -> Result<bool, BoxErr> {
    let filter = parse_only_filter()?;
    let env_src = EnvSource::load()?;
    let cfg = LiveTargetConfig::from_env(&env_src)?;

    println!(
        "Hameo Live Acceptance Suite\n  env_file: {}\n  provider: {}\n  base_url: {}\n  model:    {}\n",
        env_src.source_path.as_ref().map_or_else(
            || "<process env only>".to_owned(),
            |p| p.display().to_string()
        ),
        cfg.provider_kind,
        cfg.base_url,
        cfg.model
    );

    let mut outcomes = Vec::new();
    if should_run(filter.as_ref(), "t1") {
        outcomes.push(
            execute_case(
                "T1",
                "Live multi-step tool calling & replay",
                Duration::from_secs(60),
                run_t1_live_multi_step_tool_call(&cfg),
            )
            .await,
        );
    }
    if should_run(filter.as_ref(), "t2") {
        outcomes.push(
            execute_case(
                "T2",
                "ReadOnly sandbox denial & recovery",
                Duration::from_secs(60),
                run_t2_readonly_denial_and_recovery(&cfg),
            )
            .await,
        );
    }
    if should_run(filter.as_ref(), "t3") {
        outcomes.push(
            execute_case(
                "T3",
                "Invalid API key fails fast (HTTP 401)",
                Duration::from_secs(15),
                run_t3_invalid_api_key(&cfg),
            )
            .await,
        );
    }
    if should_run(filter.as_ref(), "t4") {
        outcomes.push(
            execute_case(
                "T4",
                "Nonexistent model fails fast",
                Duration::from_secs(15),
                run_t4_invalid_model_name(&cfg),
            )
            .await,
        );
    }
    if should_run(filter.as_ref(), "t5") {
        outcomes.push(
            execute_case(
                "T5",
                "Network refused & connect timeout fail fast",
                Duration::from_secs(10),
                run_t5_network_failures(&cfg),
            )
            .await,
        );
    }
    if should_run(filter.as_ref(), "t6") {
        outcomes.push(
            execute_case(
                "T6",
                "Tool missing command & process timeout guardrail",
                Duration::from_secs(60),
                run_t6_tool_failure_and_timeout_guardrail(&cfg),
            )
            .await,
        );
    }

    if outcomes.is_empty() {
        return Err("no acceptance cases matched `--only` filter".into());
    }

    let mut all_passed = true;
    for outcome in &outcomes {
        match &outcome.result {
            Ok(detail) => println!(
                "[PASS] {} ({}) [{:>5} ms] -> {}",
                outcome.id,
                outcome.title,
                outcome.elapsed.as_millis(),
                detail
            ),
            Err(err) => {
                all_passed = false;
                println!(
                    "[FAIL] {} ({}) [{:>5} ms] -> {}",
                    outcome.id,
                    outcome.title,
                    outcome.elapsed.as_millis(),
                    err
                );
            }
        }
    }

    let passed = outcomes.iter().filter(|o| o.result.is_ok()).count();
    println!("\nSummary: {passed}/{} cases passed.", outcomes.len());
    Ok(all_passed)
}
