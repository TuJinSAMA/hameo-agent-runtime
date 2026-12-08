use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

use hameo_context::AcceptEligibleCurator;
use hameo_context::LinearContextAssembler;
use hameo_core::AgentRuntimeBuilder;
use hameo_core::RuntimeConfigRequest;
use hameo_core::TurnObserver;
use hameo_core::TurnRunRequest;
use hameo_core::TurnStateTransition;
use hameo_core::TurnTerminal;
use hameo_eval::DeterministicReplayChecker;
use hameo_host_local::LocalEnvRequest;
use hameo_host_local::NetworkAccess;
use hameo_host_local::build_default_local_pipeline;
use hameo_host_local::build_local_tool_catalog;
use hameo_host_web::NetworkMonotonicGuard;
use hameo_host_web::WebFetchClient;
use hameo_host_web::WebFetchConfigRequest;
use hameo_host_web::WebFetchTool;
use hameo_llm::Message;
use hameo_llm::ModelCallOptions;
use hameo_llm::ModelCallRequest;
use hameo_llm::ModelProvider;
use hameo_llm::ReasoningConfig;
use hameo_llm::ReasoningEffort;
use hameo_llm::Role;
use hameo_llm::StreamChunk;
use hameo_llm_providers::AnthropicMessagesProvider;
use hameo_llm_providers::OpenAiChatCompletionsProvider;
use hameo_llm_providers::OpenAiResponsesProvider;
use hameo_llm_providers::ProviderEndpointRequest;
use hameo_llm_providers::ProviderProfile;
use hameo_mcp::McpClient;
use hameo_mcp::McpEffectPolicy;
use hameo_mcp::McpServerRequest;
use hameo_mcp::McpTransportConfig;
use hameo_mcp::mount_mcp_server_into_catalog;
use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_protocol::SessionId;
use hameo_protocol::StepId;
use hameo_protocol::TurnId;
use hameo_session::SessionStore;
use hameo_storage::JsonlSessionStore;
use hameo_storage::JsonlStoreRequest;
use hameo_tools::ApprovalDecision;
use hameo_tools::ApprovalProvider;
use hameo_tools::ApprovalRequest;
use hameo_tools::CapabilityError;
use hameo_tools::SandboxMode;
use hameo_tools::ToolRegistrationOptions;

struct EnvSource {
    file_vars: BTreeMap<String, String>,
}

impl EnvSource {
    fn load() -> Result<Self, Box<dyn std::error::Error>> {
        let mut file_vars = BTreeMap::new();
        let path_opt = match env::var("HAMEO_ENV_FILE") {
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

        if let Some(path) = path_opt {
            let content = fs::read_to_string(&path)?;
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
                let val = unquote_env_value(raw_val.trim());
                file_vars.insert(key.to_owned(), val);
            }
        }

        Ok(Self { file_vars })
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

    fn required(&self, name: &str) -> Result<String, Box<dyn std::error::Error>> {
        self.get(name).ok_or_else(|| {
            format!("missing required environment variable `{name}` (set in env or `.env`)").into()
        })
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

struct TerminalObserver;

impl TurnObserver for TerminalObserver {
    fn on_stream_chunk(&self, _turn_id: &TurnId, _step_id: &StepId, chunk: &StreamChunk) {
        match chunk {
            StreamChunk::TextDelta { delta } => {
                print!("{delta}");
                let _ = io::stdout().flush();
            }
            StreamChunk::ToolCallDelta {
                call_id,
                name: Some(tool_name),
                ..
            } => {
                println!("\n[tool_call] {tool_name} ({call_id})");
            }
            StreamChunk::Done { finish_reason } => {
                println!("\n[stream_done] {finish_reason:?}");
            }
            StreamChunk::ReasoningDelta { .. }
            | StreamChunk::ReasoningMetadata { .. }
            | StreamChunk::RefusalDelta { .. }
            | StreamChunk::ResponseMetadata { .. }
            | StreamChunk::ToolCallDelta { name: None, .. }
            | StreamChunk::Usage(_) => {}
        }
    }

    fn on_state_changed(&self, _turn_id: &TurnId, transition: &TurnStateTransition) {
        eprintln!(
            "[state] {:?} -> {:?} ({})",
            transition.from, transition.to, transition.reason
        );
    }
}

struct InteractiveTerminalApprover;

impl ApprovalProvider for InteractiveTerminalApprover {
    fn request_approval<'a>(
        &'a self,
        req: &'a ApprovalRequest,
    ) -> BoxFuture<'a, Result<ApprovalDecision, CapabilityError>> {
        Box::pin(async move {
            eprint!(
                "\n[approval] {} ({:?}) -> approve? [y/N]: ",
                req.summary, req.effect.effect_class
            );
            let _ = io::stderr().flush();
            let mut input = String::new();
            io::stdin()
                .read_line(&mut input)
                .map_err(|err| CapabilityError::ExecutionFailed(err.to_string()))?;
            let normalized = input.trim().to_ascii_lowercase();
            if normalized == "y" || normalized == "yes" {
                Ok(ApprovalDecision::AllowedOnce)
            } else {
                Ok(ApprovalDecision::Denied {
                    reason: "declined by operator".to_owned(),
                })
            }
        })
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let prompt_args: Vec<String> = env::args().skip(1).collect();
    if prompt_args.is_empty() {
        return Err(
            "usage: live_agent <prompt> (set HAMEO_PROVIDER, HAMEO_BASE_URL, HAMEO_MODEL, HAMEO_API_KEY via shell env or `.env`)"
                .into(),
        );
    }
    let prompt = prompt_args.join(" ");

    let env_src = EnvSource::load()?;
    let provider_kind = env_src
        .get("HAMEO_PROVIDER")
        .unwrap_or_else(|| "openai_chat".to_owned());
    let base_url = env_src.required("HAMEO_BASE_URL")?;
    let model = env_src.required("HAMEO_MODEL")?;
    let api_key = env_src.required("HAMEO_API_KEY")?;
    let workspace = env_src
        .get("HAMEO_WORKSPACE")
        .unwrap_or_else(|| ".".to_owned());
    let sandbox_mode = match env_src.get("HAMEO_SANDBOX").as_deref() {
        Some("read_only") => SandboxMode::ReadOnly,
        Some("workspace_write") | None => SandboxMode::WorkspaceWrite,
        Some(other) => return Err(format!("unsupported HAMEO_SANDBOX `{other}`").into()),
    };

    let profile = match env_src.get("HAMEO_PROVIDER_PROFILE") {
        Some(raw) => ProviderProfile::from_str(&raw)?,
        None => ProviderProfile::Auto,
    };
    let default_options = parse_default_options(&env_src)?;

    let mut endpoint_req = ProviderEndpointRequest::new(base_url, model, api_key.clone());
    endpoint_req.profile = profile;
    endpoint_req.default_options = default_options;
    let endpoint = endpoint_req.resolve()?;
    let provider: Arc<dyn ModelProvider> = match provider_kind.as_str() {
        "openai_responses" => Arc::new(OpenAiResponsesProvider::new("openai-responses", endpoint)),
        "openai_chat" => Arc::new(OpenAiChatCompletionsProvider::new("openai-chat", endpoint)),
        "anthropic" => Arc::new(AnthropicMessagesProvider::new("anthropic", endpoint)),
        other => {
            return Err(format!(
                "unsupported HAMEO_PROVIDER `{other}` (expected openai_responses, openai_chat, or anthropic)"
            )
            .into());
        }
    };

    let mut env_req = LocalEnvRequest::for_workspace(PathBuf::from(workspace));
    env_req.sandbox_mode = sandbox_mode;
    env_req.enable_background_processes =
        parse_bool_flag(env_src.get("HAMEO_ENABLE_BACKGROUND_PROCESSES").as_deref());
    if matches!(
        env_src
            .get("HAMEO_NETWORK_ACCESS")
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("allowed" | "true" | "1")
    ) {
        env_req.network_access = NetworkAccess::Allowed;
    }
    env_req.redacted_secrets.push(api_key);
    let env_spec = env_req.resolve()?;

    let session_dir = env_src
        .get("HAMEO_SESSION_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            env::temp_dir().join(format!("hameo-live-session-{}", SessionId::generate()))
        });
    let store_cfg = JsonlStoreRequest {
        root_dir: session_dir.clone(),
        repair_truncated_tail: Some(true),
    }
    .resolve()?;
    let store = Arc::new(JsonlSessionStore::new(store_cfg)?);
    let session_id = SessionId::generate();
    store.create_session(&session_id).await?;

    let cancel = CancellationToken::new();
    let mut catalog = build_local_tool_catalog(&env_spec)?;
    let mut pipeline =
        build_default_local_pipeline(&env_spec, Some(Arc::new(InteractiveTerminalApprover)));

    if parse_bool_flag(env_src.get("HAMEO_ENABLE_WEB_FETCH").as_deref()) {
        let web_spec = WebFetchConfigRequest::default().resolve()?;
        let web_client = Arc::new(WebFetchClient::new(web_spec));
        catalog.register_with_options(
            Arc::new(WebFetchTool::new(web_client)),
            ToolRegistrationOptions::deferred()
                .with_namespace("web")
                .with_tags(["http", "web", "fetch"]),
        )?;
        pipeline = pipeline.with_guard(Arc::new(NetworkMonotonicGuard::new(
            env_spec.sandbox_mode,
            env_spec.network_access,
        )));
    }

    let mut mcp_clients = Vec::new();
    if let Some(mcp_json_path) = env_src.get("HAMEO_MCP_SERVERS_JSON") {
        let raw = fs::read_to_string(&mcp_json_path)?;
        let entries: Vec<McpJsonConfigEntry> = serde_json::from_str(&raw)?;
        for entry in entries {
            let mut mcp_req = match (entry.command, entry.endpoint_url) {
                (Some(cmd), None) => McpServerRequest::stdio(entry.server_id, cmd, entry.args),
                (None, Some(url)) => {
                    let mut req = McpServerRequest::streamable_http(entry.server_id, url);
                    if let McpTransportConfig::StreamableHttp { headers, .. } = &mut req.transport {
                        *headers = entry.headers;
                    }
                    req
                }
                _ => {
                    return Err(
                        "each HAMEO_MCP_SERVERS_JSON entry must set exactly one of `command` or `endpoint_url`"
                            .into(),
                    );
                }
            };
            if entry.trust_read_only_hint {
                mcp_req.effect_policy = McpEffectPolicy::TrustReadOnlyHint;
            }
            let mcp_spec = mcp_req.resolve()?;
            let client = Arc::new(McpClient::connect(&mcp_spec, &cancel).await?);
            let _mounted = mount_mcp_server_into_catalog(
                &mut catalog,
                Arc::clone(&client),
                &mcp_spec,
                &cancel,
            )
            .await?;
            mcp_clients.push(client);
        }
    }

    let runtime_cfg = RuntimeConfigRequest::default().resolve()?;
    let runtime = AgentRuntimeBuilder::new(runtime_cfg, store.clone(), provider.clone())
        .with_tool_catalog(catalog.clone())
        .with_tool_pipeline(pipeline)
        .build();

    let result = runtime
        .run_turn(
            TurnRunRequest {
                session_id: session_id.clone(),
                turn_id: None,
                user_message: Message::text(Role::User, prompt),
                model_call: ModelCallRequest::for_provider(provider.provider_id(), ""),
            },
            &cancel,
            &TerminalObserver,
        )
        .await?;

    for client in &mcp_clients {
        let _ = client.close().await;
    }

    println!(
        "\n=== Turn Complete ===\nsession_dir: {}\nsession_id: {}\nfinal_state: {:?}\nsteps: {}",
        session_dir.display(),
        session_id,
        result.final_state,
        result.steps_executed
    );
    if let TurnTerminal::AwaitingReconcile {
        unsettled_effect_ids,
    } = &result.terminal
    {
        println!("unsettled effects requiring reconciliation: {unsettled_effect_ids:?}");
    }

    let events = store.read_all(&session_id).await?;
    let replay = DeterministicReplayChecker.verify_requests_with_catalog(
        &events,
        &LinearContextAssembler,
        &AcceptEligibleCurator,
        &catalog,
    )?;
    println!(
        "replay check: {} (events: {}, discrepancies: {})",
        if replay.is_clean() { "CLEAN" } else { "DRIFT" },
        events.len(),
        replay.discrepancies.len()
    );

    Ok(())
}

#[derive(serde::Deserialize)]
struct McpJsonConfigEntry {
    server_id: String,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    endpoint_url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    trust_read_only_hint: bool,
}

fn parse_bool_flag(raw: Option<&str>) -> bool {
    matches!(
        raw.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("true" | "1" | "yes" | "on")
    )
}

fn parse_default_options(
    env_src: &EnvSource,
) -> Result<ModelCallOptions, Box<dyn std::error::Error>> {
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
