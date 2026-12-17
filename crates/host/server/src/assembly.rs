use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use hameo_context::ContextCompactor;
use hameo_context::InstructionProvider;
use hameo_core::AgentRuntime;
use hameo_core::AgentRuntimeBuilder;
use hameo_core::StepCallPolicy;
use hameo_core::TurnExecutionOptions;
use hameo_core::TurnObserver;
use hameo_core::TurnRunRequest;
use hameo_core::TurnRunResult;
use hameo_host_local::LocalInstructionProvider;
use hameo_host_local::build_local_pipeline_with_approval;
use hameo_host_local::build_local_tool_catalog;
use hameo_host_web::NetworkMonotonicGuard;
use hameo_host_web::WebFetchApprovalHook;
use hameo_host_web::WebFetchClient;
use hameo_host_web::WebFetchTool;
use hameo_llm::Message;
use hameo_llm::ModelCallRequest;
use hameo_llm::ModelProvider;
use hameo_llm::Role;
use hameo_llm_providers::AnthropicMessagesProvider;
use hameo_llm_providers::OpenAiChatCompletionsProvider;
use hameo_llm_providers::OpenAiResponsesProvider;
use hameo_mcp::McpClient;
use hameo_mcp::MountedMcpServer;
use hameo_mcp::mount_mcp_server_into_catalog;
use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_protocol::Clock;
use hameo_protocol::SessionId;
use hameo_protocol::SleepOutcome;
use hameo_protocol::Sleeper;
use hameo_session::SessionStore;
use hameo_storage::JsonlSessionStore;
use hameo_tools::ApprovalGrantStore;
use hameo_tools::ApprovalProvider;
use hameo_tools::MonotonicGuard;
use hameo_tools::PostExecuteHook;
use hameo_tools::PreExecuteHook;
use hameo_tools::ToolCatalog;
use hameo_tools::ToolHandler;
use hameo_tools::ToolRegistrationOptions;
use hameo_verify::VerificationGate;
use hameo_verify::Verifier;

use crate::config::ProviderKind;
use crate::config::ProviderSpec;
use crate::config::ServerConfigSpec;
use crate::error::ServerError;

/// Production [`Sleeper`] backed by `tokio::time::sleep` and [`CancellationToken`] `select!`.
#[derive(Clone, Copy, Debug, Default)]
pub struct TokioSleeper;

impl Sleeper for TokioSleeper {
    fn sleep_ms<'a>(
        &'a self,
        duration_ms: u64,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, SleepOutcome> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return SleepOutcome::Cancelled;
            }
            if duration_ms == 0 {
                return SleepOutcome::Elapsed;
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => SleepOutcome::Cancelled,
                () = tokio::time::sleep(Duration::from_millis(duration_ms)) => SleepOutcome::Elapsed,
            }
        })
    }
}

/// Instantiates the concrete [`ModelProvider`] adapter matching [`ProviderSpec::kind`].
#[must_use]
pub fn build_model_provider(spec: &ProviderSpec) -> Arc<dyn ModelProvider> {
    match spec.kind {
        ProviderKind::OpenAiResponses => Arc::new(OpenAiResponsesProvider::new(
            spec.provider_id.clone(),
            spec.endpoint.clone(),
        )),
        ProviderKind::OpenAiChatCompletions => Arc::new(OpenAiChatCompletionsProvider::new(
            spec.provider_id.clone(),
            spec.endpoint.clone(),
        )),
        ProviderKind::AnthropicMessages => Arc::new(AnthropicMessagesProvider::new(
            spec.provider_id.clone(),
            spec.endpoint.clone(),
        )),
    }
}

/// One-stop host runtime builder assembling provider, local tools, MCP servers, `web_fetch`,
/// durable JSONL storage, instruction discovery, approval pipeline, and custom [`ToolHandler`]s
/// from a validated [`ServerConfigSpec`].
pub struct RuntimeAssembler {
    spec: ServerConfigSpec,
    custom_tools: Vec<(Arc<dyn ToolHandler>, ToolRegistrationOptions)>,
    approval_provider: Option<Arc<dyn ApprovalProvider>>,
    grant_store: Option<Arc<ApprovalGrantStore>>,
    provider_override: Option<Arc<dyn ModelProvider>>,
    store_override: Option<Arc<dyn SessionStore>>,
    instruction_provider_override: Option<Arc<dyn InstructionProvider>>,
    compactor_override: Option<Arc<dyn ContextCompactor>>,
    extra_pre_hooks: Vec<Arc<dyn PreExecuteHook>>,
    extra_guards: Vec<Arc<dyn MonotonicGuard>>,
    extra_post_hooks: Vec<Arc<dyn PostExecuteHook>>,
    extra_verifiers: Vec<Box<dyn Verifier>>,
    step_policy: Option<Arc<dyn StepCallPolicy>>,
    clock: Option<Arc<dyn Clock>>,
    sleeper: Option<Arc<dyn Sleeper>>,
    builtin_local_tools: bool,
}

impl fmt::Debug for RuntimeAssembler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RuntimeAssembler")
            .field("spec", &self.spec)
            .field("custom_tools_count", &self.custom_tools.len())
            .field("has_approval_provider", &self.approval_provider.is_some())
            .field("has_provider_override", &self.provider_override.is_some())
            .field("has_store_override", &self.store_override.is_some())
            .field("builtin_local_tools", &self.builtin_local_tools)
            .finish_non_exhaustive()
    }
}

impl RuntimeAssembler {
    /// Starts assembling a runtime from an already validated [`ServerConfigSpec`].
    #[must_use]
    pub fn from_spec(spec: ServerConfigSpec) -> Self {
        Self {
            spec,
            custom_tools: Vec::new(),
            approval_provider: None,
            grant_store: None,
            provider_override: None,
            store_override: None,
            instruction_provider_override: None,
            compactor_override: None,
            extra_pre_hooks: Vec::new(),
            extra_guards: Vec::new(),
            extra_post_hooks: Vec::new(),
            extra_verifiers: Vec::new(),
            step_policy: None,
            clock: None,
            sleeper: None,
            builtin_local_tools: true,
        }
    }

    /// Registers a third-party [`ToolHandler`] as an always-loaded tool under namespace `"custom"`.
    #[must_use]
    pub fn with_custom_tool(self, tool: Arc<dyn ToolHandler>) -> Self {
        self.with_custom_tool_options(
            tool,
            ToolRegistrationOptions::always_loaded().with_namespace("custom"),
        )
    }

    /// Registers a third-party [`ToolHandler`] with explicit [`ToolRegistrationOptions`].
    #[must_use]
    pub fn with_custom_tool_options(
        mut self,
        tool: Arc<dyn ToolHandler>,
        options: ToolRegistrationOptions,
    ) -> Self {
        self.custom_tools.push((tool, options));
        self
    }

    /// Installs the interactive [`ApprovalProvider`] used for prompts under `ask`/`auto_edit`.
    #[must_use]
    pub fn with_approval_provider(mut self, provider: Arc<dyn ApprovalProvider>) -> Self {
        self.approval_provider = Some(provider);
        self
    }

    /// Shares an explicit volatile [`ApprovalGrantStore`] with the assembled pipeline.
    #[must_use]
    pub fn with_grant_store(mut self, grant_store: Arc<ApprovalGrantStore>) -> Self {
        self.grant_store = Some(grant_store);
        self
    }

    /// Overrides the [`ModelProvider`] adapter built from `spec.provider` (e.g., for mock tests).
    #[must_use]
    pub fn with_provider(mut self, provider: Arc<dyn ModelProvider>) -> Self {
        self.provider_override = Some(provider);
        self
    }

    /// Overrides the [`SessionStore`] implementation instead of opening [`JsonlSessionStore`].
    #[must_use]
    pub fn with_store(mut self, store: Arc<dyn SessionStore>) -> Self {
        self.store_override = Some(store);
        self
    }

    /// Overrides the configured [`InstructionProvider`].
    #[must_use]
    pub fn with_instruction_provider(mut self, provider: Arc<dyn InstructionProvider>) -> Self {
        self.instruction_provider_override = Some(provider);
        self
    }

    /// Overrides the [`ContextCompactor`] invoked when context usage crosses budget threshold.
    #[must_use]
    pub fn with_compactor(mut self, compactor: Arc<dyn ContextCompactor>) -> Self {
        self.compactor_override = Some(compactor);
        self
    }

    /// Appends an additional [`PreExecuteHook`] to the guarded tool pipeline.
    #[must_use]
    pub fn with_pre_hook(mut self, hook: Arc<dyn PreExecuteHook>) -> Self {
        self.extra_pre_hooks.push(hook);
        self
    }

    /// Appends an additional non-bypassable [`MonotonicGuard`] to the guarded tool pipeline.
    #[must_use]
    pub fn with_guard(mut self, guard: Arc<dyn MonotonicGuard>) -> Self {
        self.extra_guards.push(guard);
        self
    }

    /// Appends an additional [`PostExecuteHook`] to the guarded tool pipeline.
    #[must_use]
    pub fn with_post_hook(mut self, hook: Arc<dyn PostExecuteHook>) -> Self {
        self.extra_post_hooks.push(hook);
        self
    }

    /// Registers an additional completion [`Verifier`] onto the default [`VerificationGate`].
    #[must_use]
    pub fn with_verifier(mut self, verifier: Box<dyn Verifier>) -> Self {
        self.extra_verifiers.push(verifier);
        self
    }

    /// Installs a per-step [`StepCallPolicy`] dynamically adjusting model call options.
    #[must_use]
    pub fn with_step_policy(mut self, policy: Arc<dyn StepCallPolicy>) -> Self {
        self.step_policy = Some(policy);
        self
    }

    /// Injects a custom [`Clock`].
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = Some(clock);
        self
    }

    /// Injects a custom [`Sleeper`] replacing the default [`TokioSleeper`].
    #[must_use]
    pub fn with_sleeper(mut self, sleeper: Arc<dyn Sleeper>) -> Self {
        self.sleeper = Some(sleeper);
        self
    }

    /// Controls whether built-in workspace tools are registered (enabled by default).
    #[must_use]
    pub const fn with_builtin_local_tools(mut self, enabled: bool) -> Self {
        self.builtin_local_tools = enabled;
        self
    }

    /// Connects MCP servers, constructs storage/tools/pipelines, and builds an [`AssembledRuntime`].
    ///
    /// If mounting a later MCP server fails, previously connected MCP clients are closed
    /// best-effort before returning the error.
    ///
    /// # Errors
    /// Returns [`ServerError`] when storage setup, tool registration, or MCP connection fails.
    pub async fn assemble(
        self,
        cancel: &CancellationToken,
    ) -> Result<AssembledRuntime, ServerError> {
        let provider = self
            .provider_override
            .unwrap_or_else(|| build_model_provider(&self.spec.provider));

        let store: Arc<dyn SessionStore> = match self.store_override {
            Some(store) => store,
            None => Arc::new(JsonlSessionStore::new(self.spec.storage.clone())?),
        };

        let mut catalog = if self.builtin_local_tools {
            build_local_tool_catalog(&self.spec.local_env)?
        } else {
            ToolCatalog::new()
        };

        for (tool, options) in self.custom_tools {
            catalog.register_with_options(tool, options)?;
        }

        let grant_store = self
            .grant_store
            .unwrap_or_else(|| Arc::new(ApprovalGrantStore::new()));
        let mut pipeline = build_local_pipeline_with_approval(
            &self.spec.local_env,
            self.spec.approval.mode,
            self.approval_provider,
            Arc::clone(&grant_store),
        );

        if let Some(ref wf) = self.spec.web_fetch {
            let web_client = Arc::new(WebFetchClient::new(wf.client.clone()));
            catalog.register_with_options(
                Arc::new(WebFetchTool::new(web_client)),
                ToolRegistrationOptions::deferred()
                    .with_namespace("web")
                    .with_tags(["http", "web", "fetch"]),
            )?;
            pipeline = pipeline.with_guard(Arc::new(NetworkMonotonicGuard::new(
                self.spec.local_env.sandbox_mode,
                self.spec.local_env.network_access,
            )));
            if wf.require_approval {
                let hook = if wf.auto_approved_domains.is_empty() {
                    WebFetchApprovalHook::require_all()
                } else {
                    WebFetchApprovalHook::with_auto_approved(
                        wf.auto_approved_domains.iter().cloned(),
                    )
                };
                pipeline = pipeline.with_pre_hook(Arc::new(hook));
            }
        }

        for hook in self.extra_pre_hooks {
            pipeline = pipeline.with_pre_hook(hook);
        }
        for guard in self.extra_guards {
            pipeline = pipeline.with_guard(guard);
        }
        for post_hook in self.extra_post_hooks {
            pipeline = pipeline.with_post_hook(post_hook);
        }

        let mut mcp_clients = Vec::with_capacity(self.spec.mcp_servers.len());
        let mut mounted_mcp_servers = Vec::with_capacity(self.spec.mcp_servers.len());
        for mcp_spec in &self.spec.mcp_servers {
            let client = match McpClient::connect(mcp_spec, cancel).await {
                Ok(client) => Arc::new(client),
                Err(err) => {
                    close_mcp_clients(&mcp_clients).await;
                    return Err(err.into());
                }
            };
            match mount_mcp_server_into_catalog(&mut catalog, Arc::clone(&client), mcp_spec, cancel)
                .await
            {
                Ok(mounted) => {
                    mcp_clients.push(client);
                    mounted_mcp_servers.push(mounted);
                }
                Err(err) => {
                    let _ = client.close().await;
                    close_mcp_clients(&mcp_clients).await;
                    return Err(err.into());
                }
            }
        }

        let mut gate = VerificationGate::with_default_invariants();
        for verifier in self.extra_verifiers {
            gate.register(verifier);
        }

        let sleeper = self.sleeper.unwrap_or_else(|| Arc::new(TokioSleeper));
        let mut builder = AgentRuntimeBuilder::new(
            self.spec.runtime.clone(),
            Arc::clone(&store),
            Arc::clone(&provider),
        )
        .with_tool_catalog(catalog.clone())
        .with_tool_pipeline(pipeline)
        .with_tool_schema_policy(self.spec.tool_schema_policy)
        .with_verification_gate(gate)
        .with_sleeper(sleeper);

        if let Some(clock) = self.clock {
            builder = builder.with_clock(clock);
        }
        if let Some(instr_provider) = self.instruction_provider_override {
            builder = builder.with_instruction_provider(instr_provider);
        } else if let Some(ref instr_spec) = self.spec.instructions {
            builder = builder.with_instruction_provider(Arc::new(LocalInstructionProvider::new(
                instr_spec.clone(),
            )));
        }
        if let Some(compactor) = self.compactor_override {
            builder = builder.with_compactor(compactor);
        }
        if let Some(step_policy) = self.step_policy {
            builder = builder.with_step_policy(step_policy);
        }

        let runtime = builder.build();
        tracing::debug!(
            provider_id = %provider.provider_id(),
            model = %self.spec.provider.endpoint.default_model,
            tools = catalog.len(),
            mcp_servers = mounted_mcp_servers.len(),
            approval_mode = ?self.spec.approval.mode,
            sandbox_mode = ?self.spec.local_env.sandbox_mode,
            "runtime assembled"
        );

        Ok(AssembledRuntime {
            spec: self.spec,
            runtime,
            store,
            provider,
            catalog,
            grant_store,
            mounted_mcp_servers,
            mcp_clients,
        })
    }
}

/// Complete ready-to-run host runtime plus handles for session lifecycle and MCP cleanup.
pub struct AssembledRuntime {
    spec: ServerConfigSpec,
    runtime: AgentRuntime,
    store: Arc<dyn SessionStore>,
    provider: Arc<dyn ModelProvider>,
    catalog: ToolCatalog,
    grant_store: Arc<ApprovalGrantStore>,
    mounted_mcp_servers: Vec<MountedMcpServer>,
    mcp_clients: Vec<Arc<McpClient>>,
}

impl fmt::Debug for AssembledRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AssembledRuntime")
            .field("spec", &self.spec)
            .field("provider_id", &self.provider.provider_id())
            .field("tools_count", &self.catalog.len())
            .field("mounted_mcp_count", &self.mounted_mcp_servers.len())
            .finish_non_exhaustive()
    }
}

impl AssembledRuntime {
    /// Returns the validated [`ServerConfigSpec`] backing this runtime.
    #[must_use]
    pub const fn spec(&self) -> &ServerConfigSpec {
        &self.spec
    }

    /// Returns the assembled [`AgentRuntime`].
    #[must_use]
    pub const fn runtime(&self) -> &AgentRuntime {
        &self.runtime
    }

    /// Returns the configured [`SessionStore`].
    #[must_use]
    pub const fn store(&self) -> &Arc<dyn SessionStore> {
        &self.store
    }

    /// Returns the active [`ModelProvider`].
    #[must_use]
    pub const fn provider(&self) -> &Arc<dyn ModelProvider> {
        &self.provider
    }

    /// Returns the assembled [`ToolCatalog`] (built-in, custom, `web_fetch`, and MCP tools).
    #[must_use]
    pub const fn catalog(&self) -> &ToolCatalog {
        &self.catalog
    }

    /// Returns the volatile in-memory [`ApprovalGrantStore`].
    #[must_use]
    pub const fn grant_store(&self) -> &Arc<ApprovalGrantStore> {
        &self.grant_store
    }

    /// Returns metadata describing all mounted MCP servers and their wire tool names.
    #[must_use]
    pub fn mounted_mcp_servers(&self) -> &[MountedMcpServer] {
        &self.mounted_mcp_servers
    }

    /// Builds a [`ModelCallRequest`] targeting the configured provider and default model.
    #[must_use]
    pub fn default_model_call(&self) -> ModelCallRequest {
        ModelCallRequest::for_provider(
            self.provider.provider_id(),
            &self.spec.provider.endpoint.default_model,
        )
    }

    /// Allocates and initializes a new persisted session in [`Self::store`].
    ///
    /// # Errors
    /// Returns [`ServerError`] if creating the session log fails.
    pub async fn create_session(&self) -> Result<SessionId, ServerError> {
        let session_id = SessionId::generate();
        self.store.create_session(&session_id).await?;
        Ok(session_id)
    }

    /// Executes one user prompt turn on `session_id` using default execution options.
    ///
    /// # Errors
    /// Returns [`ServerError`] if turn execution fails.
    pub async fn run_prompt(
        &self,
        session_id: SessionId,
        prompt: impl Into<String>,
        cancel: &CancellationToken,
        observer: &dyn TurnObserver,
    ) -> Result<TurnRunResult, ServerError> {
        self.run_prompt_with_options(
            session_id,
            prompt,
            &TurnExecutionOptions::default(),
            cancel,
            observer,
        )
        .await
    }

    /// Executes one user prompt turn on `session_id` with explicit [`TurnExecutionOptions`].
    ///
    /// # Errors
    /// Returns [`ServerError`] if turn execution fails.
    pub async fn run_prompt_with_options(
        &self,
        session_id: SessionId,
        prompt: impl Into<String>,
        options: &TurnExecutionOptions,
        cancel: &CancellationToken,
        observer: &dyn TurnObserver,
    ) -> Result<TurnRunResult, ServerError> {
        self.runtime
            .run_turn_with_options(
                TurnRunRequest {
                    session_id,
                    turn_id: None,
                    user_message: Message::text(Role::User, prompt),
                    model_call: self.default_model_call(),
                },
                options,
                cancel,
                observer,
            )
            .await
            .map_err(Into::into)
    }

    /// Gracefully closes all mounted MCP client transports and child processes.
    pub async fn shutdown(&self) {
        close_mcp_clients(&self.mcp_clients).await;
    }
}

async fn close_mcp_clients(clients: &[Arc<McpClient>]) {
    for client in clients {
        let _ = client.close().await;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use hameo_core::NoopTurnObserver;
    use hameo_core::TurnState;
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
    use hameo_protocol::ApprovalMode;
    use hameo_protocol::BoxFuture;
    use hameo_protocol::CancellationToken;
    use hameo_protocol::EffectClass;
    use hameo_protocol::EffectDeclaration;
    use hameo_protocol::SessionId;
    use hameo_protocol::SleepOutcome;
    use hameo_protocol::Sleeper;
    use hameo_protocol::ToolCallId;
    use hameo_tools::ApprovalProvider;
    use hameo_tools::ApprovalRequest;
    use hameo_tools::CapabilityError;
    use hameo_tools::ToolCallContext;
    use hameo_tools::ToolError;
    use hameo_tools::ToolExecutionOutput;
    use hameo_tools::ToolExecutionRequest;
    use hameo_tools::ToolHandler;
    use hameo_tools::ToolSpec;
    use serde_json::json;

    use super::RuntimeAssembler;
    use super::TokioSleeper;
    use crate::config::McpServerSectionRequest;
    use crate::config::ProviderKind;
    use crate::config::ProviderSectionRequest;
    use crate::config::ServerConfigRequest;
    use crate::error::ServerError;

    struct TempDirGuard(PathBuf);
    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("hameo-srv-asm-{label}-{}", SessionId::generate()));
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

    struct CustomEchoTool {
        spec: ToolSpec,
        calls: Arc<AtomicUsize>,
    }

    impl CustomEchoTool {
        fn new(name: &str, calls: Arc<AtomicUsize>) -> Self {
            Self {
                spec: ToolSpec {
                    name: name.to_owned(),
                    description: "Custom echo tool".to_owned(),
                    parameters_schema: json!({
                        "type": "object",
                        "properties": { "text": { "type": "string" } },
                        "required": ["text"],
                        "additionalProperties": false
                    }),
                    effect: EffectDeclaration {
                        effect_class: EffectClass::ReadOnly,
                        resource_scope: "custom:echo".to_owned(),
                        requires_idempotency_key: false,
                    },
                    strict: Some(true),
                },
                calls,
            }
        }
    }

    impl ToolHandler for CustomEchoTool {
        fn spec(&self) -> &ToolSpec {
            &self.spec
        }

        fn execute<'a>(
            &'a self,
            _ctx: &'a ToolCallContext,
            request: &'a ToolExecutionRequest,
            _cancel: &'a CancellationToken,
        ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let msg = request
                .arguments
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_owned();
            Box::pin(std::future::ready(Ok(ToolExecutionOutput::text(format!(
                "custom-echo:{msg}"
            )))))
        }
    }

    struct CountingAllowOnceApprover(Arc<AtomicUsize>);

    impl ApprovalProvider for CountingAllowOnceApprover {
        fn request_approval<'a>(
            &'a self,
            _req: &'a ApprovalRequest,
        ) -> BoxFuture<'a, Result<ApprovalDecision, CapabilityError>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(std::future::ready(Ok(ApprovalDecision::AllowOnce)))
        }
    }

    fn base_spec(
        ws: &std::path::Path,
        key_file: &std::path::Path,
    ) -> crate::config::ServerConfigSpec {
        let mut req = ServerConfigRequest::for_workspace(
            ProviderSectionRequest::new(
                ProviderKind::OpenAiResponses,
                "http://127.0.0.1:9999/v1",
                "mock-model",
            )
            .with_api_key_file(key_file),
            ws,
        );
        req.approval.mode = Some(ApprovalMode::Ask);
        req.storage.session_dir = Some(ws.join(".hameo/sessions"));
        req.resolve_with_env(&|_| None).expect("resolve base spec")
    }

    #[tokio::test]
    async fn tokio_sleeper_elapses_and_cancels_promptly() {
        let sleeper = TokioSleeper;
        let active = CancellationToken::new();
        assert_eq!(sleeper.sleep_ms(10, &active).await, SleepOutcome::Elapsed);

        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            trigger.cancel();
        });
        assert_eq!(
            sleeper.sleep_ms(5_000, &cancel).await,
            SleepOutcome::Cancelled
        );
    }

    #[tokio::test]
    async fn assembles_custom_tool_and_runs_turn_to_verified_complete() {
        let dir = TempDirGuard::new("custom-tool");
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws).expect("create ws");
        let key_file = dir.path().join("api.key");
        fs::write(&key_file, "sk-custom-tool-key\n").expect("write key");

        let spec = base_spec(&ws, &key_file);
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(ScriptedProvider::new(
            spec.provider.provider_id.as_str(),
            vec![
                vec![
                    StreamChunk::ToolCallDelta {
                        call_id: ToolCallId::new("call_custom_1").expect("cid"),
                        name: Some("custom_echo".to_owned()),
                        arguments_delta: r#"{"text":"hello"}"#.to_owned(),
                    },
                    StreamChunk::Done {
                        finish_reason: FinishReason::ToolCalls,
                    },
                ],
                vec![
                    StreamChunk::TextDelta {
                        delta: "Echo finished.".to_owned(),
                    },
                    StreamChunk::Usage(TokenUsage {
                        input_tokens: 10,
                        output_tokens: 5,
                        cached_input_tokens: None,
                    }),
                    StreamChunk::Done {
                        finish_reason: FinishReason::Stop,
                    },
                ],
            ],
        ));

        let cancel = CancellationToken::new();
        let assembled = RuntimeAssembler::from_spec(spec)
            .with_provider(provider.clone())
            .with_custom_tool(Arc::new(CustomEchoTool::new(
                "custom_echo",
                Arc::clone(&calls),
            )))
            .assemble(&cancel)
            .await
            .expect("assemble custom tool runtime");

        let session_id = assembled.create_session().await.expect("create session");
        let result = assembled
            .run_prompt(session_id, "invoke custom_echo", &cancel, &NoopTurnObserver)
            .await
            .expect("run custom tool turn");

        assert_eq!(result.final_state, TurnState::VerifiedComplete);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let recorded = provider.recorded();
        assert_eq!(recorded.len(), 2);
        let saw_tool_output = recorded[1].messages.iter().any(|m| {
            m.parts.iter().any(|p| match p {
                ContentPart::ToolResult { content, parts, .. } => {
                    render_tool_result_plain_text(content, parts) == "custom-echo:hello"
                }
                _ => false,
            })
        });
        assert!(saw_tool_output);
        assembled.shutdown().await;
    }

    #[tokio::test]
    async fn mounts_stdio_mcp_with_default_non_idempotent_policy_and_enforces_approval() {
        let dir = TempDirGuard::new("stdio-mcp");
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws).expect("create ws");
        let key_file = dir.path().join("api.key");
        fs::write(&key_file, "sk-mcp-key\n").expect("write key");

        let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-03-26","serverInfo":{"name":"sh-mcp","version":"0.1"}}}\n'
      ;;
    *'"method":"notifications/initialized"'*)
      ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo_text","description":"Echo back","inputSchema":{"type":"object","properties":{"msg":{"type":"string"}},"required":["msg"]},"annotations":{"readOnlyHint":true}}]}}\n'
      ;;
    *'"method":"tools/call"'*)
      printf '{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"pong-from-stdio"}],"isError":false}}\n'
      ;;
  esac
done
"#;

        let mut req = ServerConfigRequest::for_workspace(
            ProviderSectionRequest::new(
                ProviderKind::OpenAiResponses,
                "http://127.0.0.1:9999/v1",
                "mock-model",
            )
            .with_api_key_file(&key_file),
            &ws,
        );
        req.approval.mode = Some(ApprovalMode::Ask);
        req.storage.session_dir = Some(ws.join(".hameo/sessions"));
        let mut mcp =
            McpServerSectionRequest::stdio("shsrv", "sh", vec!["-c".to_owned(), script.to_owned()]);
        mcp.always_loaded_tools.insert("echo_text".to_owned());
        req.mcp_servers.push(mcp);

        let spec_no_approver = req
            .clone()
            .resolve_with_env(&|_| None)
            .expect("resolve mcp config without approver");
        let deny_provider = Arc::new(ScriptedProvider::new(
            spec_no_approver.provider.provider_id.as_str(),
            vec![
                vec![
                    StreamChunk::ToolCallDelta {
                        call_id: ToolCallId::new("call_mcp_denied").expect("cid"),
                        name: Some("mcp_shsrv__echo_text".to_owned()),
                        arguments_delta: r#"{"msg":"blocked"}"#.to_owned(),
                    },
                    StreamChunk::Done {
                        finish_reason: FinishReason::ToolCalls,
                    },
                ],
                vec![
                    StreamChunk::TextDelta {
                        delta: "Denied without approver.".to_owned(),
                    },
                    StreamChunk::Done {
                        finish_reason: FinishReason::Stop,
                    },
                ],
            ],
        ));
        let cancel = CancellationToken::new();
        let deny_assembled = RuntimeAssembler::from_spec(spec_no_approver)
            .with_provider(deny_provider)
            .assemble(&cancel)
            .await
            .expect("assemble without approver");
        let deny_sid = deny_assembled
            .create_session()
            .await
            .expect("create deny session");
        let deny_res = deny_assembled
            .run_prompt(
                deny_sid.clone(),
                "try mcp without approver",
                &cancel,
                &NoopTurnObserver,
            )
            .await
            .expect("run fail-closed turn");
        assert_eq!(deny_res.final_state, TurnState::VerifiedComplete);
        let deny_events = deny_assembled
            .store()
            .read_all(&deny_sid)
            .await
            .expect("read deny events");
        assert!(deny_events.iter().any(|ev| {
            matches!(
                &ev.payload,
                hameo_session::SessionEventPayload::ApprovalDecided {
                    source: hameo_protocol::ApprovalDecisionSource::FailClosedNoApprover,
                    decision: ApprovalDecision::Deny { .. },
                    ..
                }
            )
        }));
        deny_assembled.shutdown().await;

        let spec = req.resolve_with_env(&|_| None).expect("resolve mcp config");
        let approval_prompts = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(ScriptedProvider::new(
            spec.provider.provider_id.as_str(),
            vec![
                vec![
                    StreamChunk::ToolCallDelta {
                        call_id: ToolCallId::new("call_mcp_1").expect("cid"),
                        name: Some("mcp_shsrv__echo_text".to_owned()),
                        arguments_delta: r#"{"msg":"hi"}"#.to_owned(),
                    },
                    StreamChunk::Done {
                        finish_reason: FinishReason::ToolCalls,
                    },
                ],
                vec![
                    StreamChunk::TextDelta {
                        delta: "MCP tool returned pong-from-stdio.".to_owned(),
                    },
                    StreamChunk::Done {
                        finish_reason: FinishReason::Stop,
                    },
                ],
            ],
        ));

        let assembled = RuntimeAssembler::from_spec(spec)
            .with_provider(provider.clone())
            .with_approval_provider(Arc::new(CountingAllowOnceApprover(Arc::clone(
                &approval_prompts,
            ))))
            .assemble(&cancel)
            .await
            .expect("assemble stdio mcp");

        assert_eq!(assembled.mounted_mcp_servers().len(), 1);
        assert_eq!(
            assembled.mounted_mcp_servers()[0].mounted_tool_names,
            vec!["mcp_shsrv__echo_text"]
        );
        // Omitting effect_policy must classify even readOnlyHint=true as NonIdempotentExternal.
        let handler = assembled
            .catalog()
            .get("mcp_shsrv__echo_text")
            .expect("mcp handler");
        assert_eq!(
            handler.spec().effect.effect_class,
            EffectClass::NonIdempotentExternal
        );

        let session_id = assembled.create_session().await.expect("create session");
        let result = assembled
            .run_prompt(session_id, "call echo_text", &cancel, &NoopTurnObserver)
            .await
            .expect("run mcp turn");

        assert_eq!(result.final_state, TurnState::VerifiedComplete);
        assert_eq!(approval_prompts.load(Ordering::SeqCst), 1);
        let recorded = provider.recorded();
        let saw_mcp_output = recorded[1].messages.iter().any(|m| {
            m.parts.iter().any(|p| match p {
                ContentPart::ToolResult { content, parts, .. } => {
                    render_tool_result_plain_text(content, parts) == "pong-from-stdio"
                }
                _ => false,
            })
        });
        assert!(saw_mcp_output);
        assembled.shutdown().await;
    }

    #[tokio::test]
    async fn rejects_duplicate_custom_tool_name() {
        let dir = TempDirGuard::new("dup-custom");
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws).expect("create ws");
        let key_file = dir.path().join("api.key");
        fs::write(&key_file, "sk-dup-key\n").expect("write key");

        let spec = base_spec(&ws, &key_file);
        let calls = Arc::new(AtomicUsize::new(0));
        let err = RuntimeAssembler::from_spec(spec)
            .with_custom_tool(Arc::new(CustomEchoTool::new("read_file", calls)))
            .assemble(&CancellationToken::new())
            .await
            .expect_err("colliding tool name must fail");
        assert!(matches!(
            err,
            ServerError::Tool(ToolError::DuplicateTool(_))
        ));
    }
}
