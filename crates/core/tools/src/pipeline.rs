use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Component;
use std::path::Path;
use std::sync::Arc;
use std::sync::RwLock;

use hameo_protocol::ApprovalDecision;
use hameo_protocol::ApprovalDecisionSource;
use hameo_protocol::ApprovalMode;
use hameo_protocol::ApprovalScope;
use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_protocol::ErrorCode;
use hameo_protocol::FailureKind;
use hameo_protocol::IdempotencyKey;
use hameo_protocol::ProtocolError;
use hameo_protocol::SessionId;
use hameo_protocol::StepId;
use hameo_protocol::ToolCallId;
use hameo_protocol::TurnId;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use thiserror::Error;

use crate::capabilities::ApprovalProvider;
use crate::capabilities::ApprovalRequest;
use crate::capabilities::CapabilityError;
use crate::capabilities::SandboxPolicy;
use crate::effect::EffectClass;
use crate::effect::EffectDeclaration;
use crate::effect::EffectTransitionError;
use crate::effect::ReconcileOutcome;
use crate::output::ToolExecutionOutput;

/// Static tool metadata advertised to models and policy layers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters_schema: Value,
    pub effect: EffectDeclaration,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
}

/// Immutable per-invocation context propagated through admission hooks, guards, and handlers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCallContext {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub step_id: StepId,
    pub call_id: ToolCallId,
    pub idempotency_key: Option<IdempotencyKey>,
}

/// Concurrency eligibility for one tool invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConcurrencyMode {
    /// Eligible to overlap with other `Concurrent` (`ReadOnly`) invocations.
    Concurrent,
    /// Must execute exclusively without overlapping other tool invocations.
    Exclusive,
}

/// Concrete invocation request entering the guarded tool pipeline.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolExecutionRequest {
    pub call_id: ToolCallId,
    pub tool_name: String,
    pub arguments: Value,
}

/// Module-local error type for the tool registration and execution pipeline.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ToolError {
    #[error("invalid tool arguments: {0}")]
    InvalidArguments(String),

    #[error("tool `{0}` is not registered")]
    ToolNotFound(String),

    #[error("duplicate tool registration `{0}`")]
    DuplicateTool(String),

    #[error("tool execution denied by policy: {0}")]
    Denied(String),

    #[error("approval required but no approval provider is available")]
    ApprovalUnavailable,

    #[error("tool execution error: {0}")]
    Execution(String),

    #[error("tool outcome unknown: {0}")]
    UnknownOutcome(String),

    #[error("tool execution cancelled")]
    Cancelled,

    #[error(transparent)]
    Effect(#[from] EffectTransitionError),

    #[error(transparent)]
    Capability(#[from] CapabilityError),
}

impl ToolError {
    /// Returns `true` when this error represents an indeterminate side-effect outcome
    /// requiring reconciliation rather than blind retry.
    #[must_use]
    ///
    /// A connection that drops after dispatch counts as unknown: the remote side may already
    /// have applied the effect, so it must be reconciled, never treated as not executed.
    pub const fn is_unknown_outcome(&self) -> bool {
        matches!(
            self,
            Self::UnknownOutcome(_)
                | Self::Capability(CapabilityError::Timeout | CapabilityError::Disconnected(_))
        )
    }
}

impl From<ToolError> for ProtocolError {
    fn from(err: ToolError) -> Self {
        match err {
            ToolError::InvalidArguments(_) => Self::Boundary {
                code: ErrorCode::InvalidInput,
                kind: FailureKind::InvalidInput,
                message: err.to_string(),
            },
            ToolError::ToolNotFound(_) => Self::Boundary {
                code: ErrorCode::NotFound,
                kind: FailureKind::InvalidInput,
                message: err.to_string(),
            },
            ToolError::DuplicateTool(_) => Self::Boundary {
                code: ErrorCode::Conflict,
                kind: FailureKind::InvalidInput,
                message: err.to_string(),
            },
            ToolError::Denied(_) => Self::Boundary {
                code: ErrorCode::PolicyDenied,
                kind: FailureKind::PolicyDenied,
                message: err.to_string(),
            },
            ToolError::ApprovalUnavailable => Self::Boundary {
                code: ErrorCode::ApprovalRequired,
                kind: FailureKind::PolicyDenied,
                message: err.to_string(),
            },
            ToolError::UnknownOutcome(_) => Self::Boundary {
                code: ErrorCode::UnknownEffectOutcome,
                kind: FailureKind::UnknownOutcome,
                message: err.to_string(),
            },
            ToolError::Cancelled => Self::Boundary {
                code: ErrorCode::Cancelled,
                kind: FailureKind::Cancelled,
                message: err.to_string(),
            },
            ToolError::Capability(cap) => cap.into(),
            ToolError::Execution(_) | ToolError::Effect(_) => Self::Boundary {
                code: ErrorCode::Internal,
                kind: FailureKind::NonRetryable,
                message: err.to_string(),
            },
        }
    }
}

/// Pre-execution policy decision returned before monotonic guards.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreExecuteDecision {
    Allow,
    Ask { prompt: String },
    Deny { reason: String },
}

/// Decision produced by a [`MonotonicGuard`].
///
/// Guards are strictly monotonic: they may abstain or deny, never promote a
/// previously denied or unapproved call to allowed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuardDecision {
    Abstain,
    Deny { reason: String },
}

/// Asynchronous hook evaluated prior to approval and monotonic guards.
pub trait PreExecuteHook: Send + Sync {
    /// Inspects `ctx`, `request`, and `spec` before dispatch.
    ///
    /// # Errors
    /// Returns [`ToolError`] if policy inspection fails.
    fn before_execute<'a>(
        &'a self,
        ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        spec: &'a ToolSpec,
    ) -> BoxFuture<'a, Result<PreExecuteDecision, ToolError>>;
}

/// Non-bypassable guard enforced after pre-execution and approval checkpoints.
pub trait MonotonicGuard: Send + Sync {
    /// Evaluates whether the invocation must be blocked.
    ///
    /// # Errors
    /// Returns [`ToolError`] if guard evaluation itself errors; callers treat errors as denial.
    fn check(
        &self,
        ctx: &ToolCallContext,
        request: &ToolExecutionRequest,
        spec: &ToolSpec,
    ) -> Result<GuardDecision, ToolError>;
}

/// Asynchronous hook evaluated after tool execution to inspect, redact, or spill output.
pub trait PostExecuteHook: Send + Sync {
    /// Inspects or transforms `output` before persistence and model projection.
    ///
    /// # Errors
    /// Returns [`ToolError`] if post-processing rejects the result.
    fn after_execute<'a>(
        &'a self,
        ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        output: ToolExecutionOutput,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>>;
}

/// Core executable tool abstraction with pre-WAL validation and Effect-First reconciliation support.
pub trait ToolHandler: Send + Sync {
    /// Returns the static tool specification and side-effect declaration.
    fn spec(&self) -> &ToolSpec;

    /// Validates parsed tool arguments prior to WAL `EffectPrepared`, admission, and dispatch.
    ///
    /// Implementations must remain side-effect-free. Returning [`ToolError::InvalidArguments`]
    /// settles the call with an error without creating or dispatching an effect record.
    ///
    /// # Errors
    /// Returns [`ToolError`] if `arguments` fail structural or semantic validation.
    fn validate_arguments(&self, _arguments: &Value) -> Result<(), ToolError> {
        Ok(())
    }

    /// Declares concurrency eligibility for `request`, defaulting to `Concurrent` only for
    /// [`crate::EffectClass::ReadOnly`] tools.
    fn concurrency_mode(&self, _request: &ToolExecutionRequest) -> ConcurrencyMode {
        if self.spec().effect.is_concurrency_safe() {
            ConcurrencyMode::Concurrent
        } else {
            ConcurrencyMode::Exclusive
        }
    }

    /// Executes the tool body for a validated request.
    ///
    /// Implementations should observe `cancel` and return [`ToolError::Cancelled`]
    /// if aborted prior to irreversible side-effect dispatch, or
    /// [`ToolError::UnknownOutcome`] if an external effect may already be in flight.
    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>>;

    /// Attempts to reconcile an interrupted or timed-out invocation.
    fn reconcile<'a>(
        &'a self,
        _call_id: &'a ToolCallId,
    ) -> BoxFuture<'a, Result<ReconcileOutcome, ToolError>> {
        Box::pin(std::future::ready(Ok(
            ReconcileOutcome::RequiresManualReview {
                evidence: "tool does not implement automated reconciliation".to_owned(),
            },
        )))
    }
}

/// Computes the strictly clamped [`ConcurrencyMode`] for `handler` and `request`.
///
/// Mutating tools (`!handler.spec().effect.is_concurrency_safe()`) are always forced
/// to [`ConcurrencyMode::Exclusive`], regardless of what `handler.concurrency_mode()` returns.
#[must_use]
pub fn effective_concurrency_mode(
    handler: &dyn ToolHandler,
    request: &ToolExecutionRequest,
) -> ConcurrencyMode {
    if !handler.spec().effect.is_concurrency_safe() {
        return ConcurrencyMode::Exclusive;
    }
    handler.concurrency_mode(request)
}

/// Result of running the pre-execution, approval, and monotonic guard stages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PipelineDisposition {
    Proceed,
    Denied { reason: String },
}

/// Structured audit record capturing one approval policy/provider checkpoint evaluation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalAuditRecord {
    pub tool_name: String,
    pub summary: String,
    pub effect: EffectDeclaration,
    pub approval_mode: ApprovalMode,
    pub requested: bool,
    pub decision: ApprovalDecision,
    pub source: ApprovalDecisionSource,
}

/// Combined disposition and optional approval audit trail returned by [`ToolPipeline`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdmissionReport {
    pub disposition: PipelineDisposition,
    pub approval_audit: Option<ApprovalAuditRecord>,
}

#[derive(Debug, Default)]
struct SessionGrantState {
    session_tools: HashSet<String>,
    scopes: Vec<ApprovalScope>,
}

/// Ephemeral in-memory authorization cache holding `AllowSession` and `AllowScope` grants.
///
/// Grants stored here are strictly volatile and never persisted across process restarts.
#[derive(Debug, Default)]
pub struct ApprovalGrantStore {
    sessions: RwLock<HashMap<SessionId, SessionGrantState>>,
}

impl ApprovalGrantStore {
    /// Creates an empty in-memory grant store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records an `AllowSession` grant for `tool_name` in `session_id`.
    ///
    /// The grant covers later calls to the same tool only; other tools in the session
    /// still go through the approval matrix and provider.
    pub fn grant_session(&self, session_id: &SessionId, tool_name: &str) {
        let mut guard = match self.sessions.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard
            .entry(session_id.clone())
            .or_default()
            .session_tools
            .insert(tool_name.to_owned());
    }

    /// Records a scoped interactive approval grant in memory for `session_id`.
    pub fn grant_scope(&self, session_id: &SessionId, scope: ApprovalScope) {
        let mut guard = match self.sessions.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let entry = guard.entry(session_id.clone()).or_default();
        if !entry.scopes.contains(&scope) {
            entry.scopes.push(scope);
        }
    }

    /// Checks whether `session_id` has an active cached grant matching `request`.
    #[must_use]
    pub fn check_grant(
        &self,
        session_id: &SessionId,
        request: &ToolExecutionRequest,
    ) -> Option<ApprovalDecision> {
        let guard = match self.sessions.read() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let entry = guard.get(session_id)?;
        if entry.session_tools.contains(&request.tool_name) {
            return Some(ApprovalDecision::AllowSession);
        }
        entry
            .scopes
            .iter()
            .find(|scope| scope_matches_request(scope, request))
            .cloned()
            .map(|scope| ApprovalDecision::AllowScope { scope })
    }

    /// Clears all in-memory grants held for `session_id`.
    pub fn clear_session(&self, session_id: &SessionId) {
        let mut guard = match self.sessions.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.remove(session_id);
    }
}

/// Checks whether `request` satisfies an [`ApprovalScope`] using strict path-component
/// and shell-injection-safe command-prefix boundaries.
#[must_use]
pub fn scope_matches_request(scope: &ApprovalScope, request: &ToolExecutionRequest) -> bool {
    if scope.tool_name.trim().is_empty() || scope.tool_name != request.tool_name {
        return false;
    }

    if let Some(raw_prefix) = &scope.path_prefix {
        let Some(prefix_parts) = normalize_relative_path_components(raw_prefix) else {
            return false;
        };
        if prefix_parts.is_empty() {
            return false;
        }
        let Some(target_paths) = extract_request_paths(&request.arguments) else {
            return false;
        };
        if target_paths.is_empty() {
            return false;
        }
        for target in target_paths {
            let Some(target_parts) = normalize_relative_path_components(target) else {
                return false;
            };
            if !target_parts.starts_with(&prefix_parts) {
                return false;
            }
        }
    }

    if let Some(raw_cmd_prefix) = &scope.command_prefix {
        let prefix = raw_cmd_prefix.trim();
        if prefix.is_empty() || contains_shell_metachar(prefix) {
            return false;
        }
        let Some(cmd) = extract_request_command(&request.arguments) else {
            return false;
        };
        if contains_shell_metachar(&cmd) {
            return false;
        }
        let matches = cmd == prefix
            || cmd
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with(' '));
        if !matches {
            return false;
        }
    }

    true
}

/// Derives a suggested [`ApprovalScope`] from a tool invocation's path or command arguments.
#[must_use]
pub fn suggest_approval_scope(request: &ToolExecutionRequest) -> Option<ApprovalScope> {
    if let Some(raw_path) = request
        .arguments
        .get("path")
        .and_then(Value::as_str)
        .or_else(|| {
            request
                .arguments
                .get("operations")
                .and_then(Value::as_array)
                .and_then(|ops| ops.first())
                .and_then(|op| op.get("path"))
                .and_then(Value::as_str)
        })
        && let Some(parts) = normalize_relative_path_components(raw_path)
        && !parts.is_empty()
    {
        let prefix = if parts.len() > 1 {
            format!("{}/", parts[..parts.len() - 1].join("/"))
        } else {
            parts[0].clone()
        };
        return Some(ApprovalScope {
            tool_name: request.tool_name.clone(),
            path_prefix: Some(prefix),
            command_prefix: None,
        });
    }

    if let Some(program) = request.arguments.get("program").and_then(Value::as_str) {
        let program = program.trim();
        let subcommand = request
            .arguments
            .get("args")
            .and_then(Value::as_array)
            .and_then(|args| args.first())
            .and_then(Value::as_str)
            .map(str::trim);
        // Only "program subcommand" is narrow enough to suggest; a bare program name (or a
        // shell/interpreter, where the first argument is arbitrary code) would approve
        // every later invocation.
        if let Some(subcommand) = subcommand
            && is_plain_command_word(program)
            && is_plain_command_word(subcommand)
            && !subcommand.starts_with('-')
            && !is_code_runner(program)
        {
            return Some(ApprovalScope {
                tool_name: request.tool_name.clone(),
                path_prefix: None,
                command_prefix: Some(format!("{program} {subcommand}")),
            });
        }
    }

    None
}

/// Returns `true` when a client-returned [`ApprovalScope`] actually narrows `request`.
///
/// Rejects scopes with no prefix (a tool-wide grant in disguise), command tools scoped only
/// by path (`cwd` says nothing about what runs), and command prefixes that are a bare
/// program or a shell/interpreter.
fn scope_narrows_request(scope: &ApprovalScope, request: &ToolExecutionRequest) -> bool {
    let runs_command =
        request.arguments.get("program").is_some() || request.arguments.get("command").is_some();
    match (&scope.path_prefix, &scope.command_prefix) {
        (None, None) => false,
        (_, Some(prefix)) => {
            let mut words = prefix.split_whitespace();
            let program = words.next().unwrap_or_default();
            words.next().is_some() && !is_code_runner(program)
        }
        (Some(_), None) => !runs_command,
    }
}

fn is_plain_command_word(word: &str) -> bool {
    !word.is_empty() && !word.chars().any(char::is_whitespace) && !contains_shell_metachar(word)
}

/// Programs whose arguments are themselves code (shells, interpreters, wrappers).
fn is_code_runner(program: &str) -> bool {
    const CODE_RUNNERS: &[&str] = &[
        "sh",
        "bash",
        "zsh",
        "fish",
        "dash",
        "ksh",
        "csh",
        "tcsh",
        "pwsh",
        "powershell",
        "cmd",
        "python",
        "python3",
        "python2",
        "node",
        "deno",
        "bun",
        "ruby",
        "perl",
        "php",
        "lua",
        "env",
        "sudo",
        "doas",
        "xargs",
        "nohup",
        "eval",
        "exec",
        "osascript",
    ];
    let name = program.rsplit('/').next().unwrap_or(program);
    let name = name.strip_suffix(".exe").unwrap_or(name);
    CODE_RUNNERS.contains(&name)
}

/// Renders a process invocation for an approval prompt: program, shell-quoted arguments,
/// and working directory, capped so a huge argument list cannot flood the prompt.
fn describe_invocation(arguments: &Value) -> Option<String> {
    const MAX_CHARS: usize = 400;
    let mut rendered = if let Some(program) = arguments.get("program").and_then(Value::as_str) {
        let mut words = vec![quote_word(program)];
        if let Some(args) = arguments.get("args").and_then(Value::as_array) {
            words.extend(args.iter().map(|arg| match arg.as_str() {
                Some(text) => quote_word(text),
                None => arg.to_string(),
            }));
        }
        words.join(" ")
    } else {
        arguments.get("command").and_then(Value::as_str)?.to_owned()
    };
    if rendered.chars().count() > MAX_CHARS {
        rendered = rendered.chars().take(MAX_CHARS).collect::<String>() + " …[truncated]";
    }
    let cwd = arguments
        .get("cwd")
        .and_then(Value::as_str)
        .unwrap_or("<workspace root>");
    Some(format!("`{rendered}` (cwd: `{cwd}`)"))
}

fn quote_word(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_./=:@%+,-".contains(c));
    if plain {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// Formats a deterministic human-readable summary describing an approval checkpoint.
#[must_use]
pub fn format_approval_summary(request: &ToolExecutionRequest, spec: &ToolSpec) -> String {
    if let Some(ops) = request
        .arguments
        .get("operations")
        .and_then(Value::as_array)
    {
        let preview: Vec<String> = ops
            .iter()
            .take(5)
            .map(|op| {
                let action = op.get("action").and_then(Value::as_str).unwrap_or("op");
                let path = op
                    .get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("<unspecified>");
                match op.get("new_path").and_then(Value::as_str) {
                    Some(new_path) => format!("{action} {path} -> {new_path}"),
                    None => format!("{action} {path}"),
                }
            })
            .collect();
        let suffix = if ops.len() > 5 { ", ..." } else { "" };
        return format!(
            "approve {:?} tool `{}` on {} operation(s): {}{suffix}",
            spec.effect.effect_class,
            request.tool_name,
            ops.len(),
            preview.join(", ")
        );
    }

    if let Some(invocation) = describe_invocation(&request.arguments) {
        return format!(
            "approve {:?} tool `{}` running {invocation}",
            spec.effect.effect_class, request.tool_name
        );
    }

    let target = request
        .arguments
        .get("path")
        .or_else(|| request.arguments.get("process_id"))
        .or_else(|| request.arguments.get("url"))
        .and_then(Value::as_str)
        .unwrap_or("<unspecified>");
    format!(
        "approve {:?} tool `{}` on `{target}`",
        spec.effect.effect_class, request.tool_name
    )
}

fn normalize_relative_path_components(raw: &str) -> Option<Vec<String>> {
    if raw.is_empty() || raw.contains('\0') || raw.starts_with('~') || raw.contains('\\') {
        return None;
    }
    let mut parts = Vec::new();
    for component in Path::new(raw).components() {
        match component {
            Component::CurDir => {}
            Component::Normal(seg) => {
                let s = seg.to_str()?;
                if s.is_empty() {
                    return None;
                }
                parts.push(s.to_owned());
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(parts)
}

fn extract_request_paths(args: &Value) -> Option<Vec<&str>> {
    let mut out = Vec::new();
    if let Some(val) = args.get("path") {
        let s = val.as_str()?;
        out.push(s);
    }
    if let Some(val) = args.get("cwd") {
        let s = val.as_str()?;
        out.push(s);
    }
    if let Some(ops_val) = args.get("operations") {
        let ops = ops_val.as_array()?;
        for op in ops {
            if let Some(p) = op.get("path") {
                out.push(p.as_str()?);
            }
            if let Some(np) = op.get("new_path") {
                out.push(np.as_str()?);
            }
        }
    }
    Some(out)
}

fn extract_request_command(args: &Value) -> Option<String> {
    if let Some(prog_val) = args.get("program") {
        let prog = prog_val.as_str()?.trim();
        if prog.is_empty() {
            return None;
        }
        let mut parts = vec![prog.to_owned()];
        if let Some(arg_val) = args.get("args") {
            let arr = arg_val.as_array()?;
            for item in arr {
                let s = item.as_str()?;
                if s.chars().any(char::is_whitespace) || contains_shell_metachar(s) {
                    return None;
                }
                parts.push(s.to_owned());
            }
        }
        return Some(parts.join(" "));
    }

    if let Some(cmd_val) = args.get("command") {
        let cmd = cmd_val.as_str()?.trim();
        if cmd.is_empty() {
            return None;
        }
        return Some(cmd.to_owned());
    }

    None
}

fn contains_shell_metachar(raw: &str) -> bool {
    raw.contains("&&")
        || raw.contains("||")
        || raw.contains("$(")
        || raw
            .chars()
            .any(|c| matches!(c, ';' | '|' | '&' | '`' | '>' | '<' | '\n' | '\r' | '\0'))
}

fn is_workspace_scoped_write(
    request: &ToolExecutionRequest,
    spec: &ToolSpec,
    policy: Option<&dyn SandboxPolicy>,
) -> bool {
    let Some(policy) = policy else {
        return false;
    };
    // `auto_edit` covers file edits proven to stay in the workspace; other workspace
    // effects (processes, services) and calls without path evidence still ask.
    if !spec.effect.resource_scope.starts_with("workspace:fs") {
        return false;
    }
    let Some(paths) = extract_request_paths(&request.arguments) else {
        return false;
    };
    if paths.is_empty() {
        return false;
    }
    for raw_path in paths {
        let Some(parts) = normalize_relative_path_components(raw_path) else {
            return false;
        };
        if parts.is_empty() || policy.permits_path(raw_path, true).is_err() {
            return false;
        }
    }
    true
}

/// Owned, runtime-injectable tool admission and post-execution pipeline enforcing
/// `pre-execute -> approval mode & provider (fail-closed) -> monotonic guards`.
#[derive(Clone, Default)]
pub struct ToolPipeline {
    pre_hooks: Vec<Arc<dyn PreExecuteHook>>,
    approval_mode: Option<ApprovalMode>,
    workspace_policy: Option<Arc<dyn SandboxPolicy>>,
    grant_store: Arc<ApprovalGrantStore>,
    approval_provider: Option<Arc<dyn ApprovalProvider>>,
    guards: Vec<Arc<dyn MonotonicGuard>>,
    post_hooks: Vec<Arc<dyn PostExecuteHook>>,
}

impl ToolPipeline {
    /// Creates an empty pipeline with no hooks, approver, or guards.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a pre-execution policy hook.
    #[must_use]
    pub fn with_pre_hook(mut self, hook: Arc<dyn PreExecuteHook>) -> Self {
        self.pre_hooks.push(hook);
        self
    }

    /// Configures the default [`ApprovalMode`] policy enforced for this pipeline.
    #[must_use]
    pub const fn with_approval_mode(mut self, mode: ApprovalMode) -> Self {
        self.approval_mode = Some(mode);
        self
    }

    /// Returns the pipeline's configured default [`ApprovalMode`], if any.
    #[must_use]
    pub const fn approval_mode(&self) -> Option<ApprovalMode> {
        self.approval_mode
    }

    /// Installs the workspace [`SandboxPolicy`] used to distinguish workspace-scoped writes
    /// under [`ApprovalMode::AutoEdit`].
    #[must_use]
    pub fn with_workspace_policy(mut self, policy: Arc<dyn SandboxPolicy>) -> Self {
        self.workspace_policy = Some(policy);
        self
    }

    /// Replaces the in-memory [`ApprovalGrantStore`] used for `AllowSession` and `AllowScope`.
    #[must_use]
    pub fn with_grant_store(mut self, store: Arc<ApprovalGrantStore>) -> Self {
        self.grant_store = store;
        self
    }

    /// Returns the active in-memory [`ApprovalGrantStore`].
    #[must_use]
    pub const fn grant_store(&self) -> &Arc<ApprovalGrantStore> {
        &self.grant_store
    }

    /// Installs the approval provider used when a pre-hook or approval mode requires confirmation.
    #[must_use]
    pub fn with_approval_provider(mut self, provider: Arc<dyn ApprovalProvider>) -> Self {
        self.approval_provider = Some(provider);
        self
    }

    /// Registers a non-bypassable [`MonotonicGuard`].
    #[must_use]
    pub fn with_guard(mut self, guard: Arc<dyn MonotonicGuard>) -> Self {
        self.guards.push(guard);
        self
    }

    /// Registers a post-execution output normalization hook.
    #[must_use]
    pub fn with_post_hook(mut self, hook: Arc<dyn PostExecuteHook>) -> Self {
        self.post_hooks.push(hook);
        self
    }

    /// Evaluates the fixed admission sequence (`pre-execute -> approval -> monotonic guards`).
    ///
    /// Approval errors and guard errors fail closed into [`PipelineDisposition::Denied`].
    ///
    /// # Errors
    /// Returns [`ToolError`] if a pre-execute hook raises an internal error.
    pub async fn evaluate_admission(
        &self,
        ctx: &ToolCallContext,
        request: &ToolExecutionRequest,
        spec: &ToolSpec,
    ) -> Result<PipelineDisposition, ToolError> {
        Ok(self
            .evaluate_admission_with_mode(ctx, request, spec, None)
            .await?
            .disposition)
    }

    /// Evaluates admission using the pipeline's configured [`ApprovalMode`], returning both
    /// disposition and any structured [`ApprovalAuditRecord`].
    ///
    /// # Errors
    /// Returns [`ToolError`] if a pre-execute hook raises an internal error.
    pub async fn evaluate_admission_with_audit(
        &self,
        ctx: &ToolCallContext,
        request: &ToolExecutionRequest,
        spec: &ToolSpec,
    ) -> Result<AdmissionReport, ToolError> {
        self.evaluate_admission_with_mode(ctx, request, spec, None)
            .await
    }

    /// Evaluates admission with an optional per-turn [`ApprovalMode`] override, enforcing
    /// `pre-execute -> approval mode & grants -> monotonic guards`.
    ///
    /// Any mode (including [`ApprovalMode::FullAuto`]) and any granted session/scope approval
    /// can never bypass registered [`MonotonicGuard`]s.
    ///
    /// # Errors
    /// Returns [`ToolError`] if a pre-execute hook raises an internal error.
    pub async fn evaluate_admission_with_mode(
        &self,
        ctx: &ToolCallContext,
        request: &ToolExecutionRequest,
        spec: &ToolSpec,
        mode_override: Option<ApprovalMode>,
    ) -> Result<AdmissionReport, ToolError> {
        let mut ask_prompts = Vec::new();

        for hook in &self.pre_hooks {
            match hook.before_execute(ctx, request, spec).await? {
                PreExecuteDecision::Allow => {}
                PreExecuteDecision::Ask { prompt } => ask_prompts.push(prompt),
                PreExecuteDecision::Deny { reason } => {
                    return Ok(AdmissionReport {
                        disposition: PipelineDisposition::Denied { reason },
                        approval_audit: None,
                    });
                }
            }
        }

        let effective_mode = mode_override.or(self.approval_mode);
        let audit_mode = effective_mode.unwrap_or(ApprovalMode::Ask);
        let mut approval_audit: Option<ApprovalAuditRecord> = None;

        if let Some(mode) = effective_mode {
            match (mode, spec.effect.effect_class) {
                (_, EffectClass::ReadOnly) => {}
                (
                    ApprovalMode::ReadOnly,
                    EffectClass::IdempotentWrite | EffectClass::NonIdempotentExternal,
                ) => {
                    let reason = format!(
                        "approval mode `read_only` denies {:?} tool `{}` without prompting",
                        spec.effect.effect_class, request.tool_name
                    );
                    let summary = format_approval_summary(request, spec);
                    return Ok(AdmissionReport {
                        disposition: PipelineDisposition::Denied {
                            reason: reason.clone(),
                        },
                        approval_audit: Some(ApprovalAuditRecord {
                            tool_name: request.tool_name.clone(),
                            summary,
                            effect: spec.effect.clone(),
                            approval_mode: mode,
                            requested: false,
                            decision: ApprovalDecision::deny(reason),
                            source: ApprovalDecisionSource::PolicyAuto,
                        }),
                    });
                }
                (
                    ApprovalMode::FullAuto,
                    EffectClass::IdempotentWrite | EffectClass::NonIdempotentExternal,
                ) => {
                    if ask_prompts.is_empty() {
                        approval_audit = Some(ApprovalAuditRecord {
                            tool_name: request.tool_name.clone(),
                            summary: format_approval_summary(request, spec),
                            effect: spec.effect.clone(),
                            approval_mode: mode,
                            requested: false,
                            decision: ApprovalDecision::AllowOnce,
                            source: ApprovalDecisionSource::PolicyAuto,
                        });
                    }
                }
                (ApprovalMode::AutoEdit, EffectClass::IdempotentWrite) => {
                    if is_workspace_scoped_write(request, spec, self.workspace_policy.as_deref()) {
                        if ask_prompts.is_empty() {
                            approval_audit = Some(ApprovalAuditRecord {
                                tool_name: request.tool_name.clone(),
                                summary: format_approval_summary(request, spec),
                                effect: spec.effect.clone(),
                                approval_mode: mode,
                                requested: false,
                                decision: ApprovalDecision::AllowOnce,
                                source: ApprovalDecisionSource::PolicyAuto,
                            });
                        }
                    } else if ask_prompts.is_empty() {
                        ask_prompts.push(format_approval_summary(request, spec));
                    }
                }
                (ApprovalMode::AutoEdit, EffectClass::NonIdempotentExternal)
                | (
                    ApprovalMode::Ask,
                    EffectClass::IdempotentWrite | EffectClass::NonIdempotentExternal,
                ) => {
                    if ask_prompts.is_empty() {
                        ask_prompts.push(format_approval_summary(request, spec));
                    }
                }
            }
        }

        if !ask_prompts.is_empty() {
            let summary = ask_prompts.join("; ");
            if let Some(cached_decision) = self.grant_store.check_grant(&ctx.session_id, request) {
                approval_audit = Some(ApprovalAuditRecord {
                    tool_name: request.tool_name.clone(),
                    summary,
                    effect: spec.effect.clone(),
                    approval_mode: audit_mode,
                    requested: false,
                    decision: cached_decision,
                    source: ApprovalDecisionSource::CachedGrant,
                });
            } else {
                let Some(approver) = self.approval_provider.as_deref() else {
                    let reason = ToolError::ApprovalUnavailable.to_string();
                    return Ok(AdmissionReport {
                        disposition: PipelineDisposition::Denied {
                            reason: reason.clone(),
                        },
                        approval_audit: Some(ApprovalAuditRecord {
                            tool_name: request.tool_name.clone(),
                            summary,
                            effect: spec.effect.clone(),
                            approval_mode: audit_mode,
                            requested: true,
                            decision: ApprovalDecision::deny(reason),
                            source: ApprovalDecisionSource::FailClosedNoApprover,
                        }),
                    });
                };

                let approval_req = ApprovalRequest {
                    session_id: ctx.session_id.clone(),
                    turn_id: ctx.turn_id.clone(),
                    step_id: ctx.step_id.clone(),
                    call_id: request.call_id.clone(),
                    tool_name: request.tool_name.clone(),
                    summary: summary.clone(),
                    effect: spec.effect.clone(),
                    suggested_scope: suggest_approval_scope(request),
                };

                match approver.request_approval(&approval_req).await {
                    Ok(ApprovalDecision::AllowOnce) => {
                        approval_audit = Some(ApprovalAuditRecord {
                            tool_name: request.tool_name.clone(),
                            summary,
                            effect: spec.effect.clone(),
                            approval_mode: audit_mode,
                            requested: true,
                            decision: ApprovalDecision::AllowOnce,
                            source: ApprovalDecisionSource::ClientResponse,
                        });
                    }
                    Ok(ApprovalDecision::AllowSession) => {
                        self.grant_store
                            .grant_session(&ctx.session_id, &request.tool_name);
                        approval_audit = Some(ApprovalAuditRecord {
                            tool_name: request.tool_name.clone(),
                            summary,
                            effect: spec.effect.clone(),
                            approval_mode: audit_mode,
                            requested: true,
                            decision: ApprovalDecision::AllowSession,
                            source: ApprovalDecisionSource::ClientResponse,
                        });
                    }
                    Ok(ApprovalDecision::AllowScope { scope }) => {
                        if !scope_matches_request(&scope, request)
                            || !scope_narrows_request(&scope, request)
                        {
                            let reason = format!(
                                "approval failed closed: returned scope for `{}` does not match invocation `{}`",
                                scope.tool_name, request.tool_name
                            );
                            return Ok(AdmissionReport {
                                disposition: PipelineDisposition::Denied {
                                    reason: reason.clone(),
                                },
                                approval_audit: Some(ApprovalAuditRecord {
                                    tool_name: request.tool_name.clone(),
                                    summary,
                                    effect: spec.effect.clone(),
                                    approval_mode: audit_mode,
                                    requested: true,
                                    decision: ApprovalDecision::deny(reason),
                                    source: ApprovalDecisionSource::FailClosedError,
                                }),
                            });
                        }
                        self.grant_store.grant_scope(&ctx.session_id, scope.clone());
                        approval_audit = Some(ApprovalAuditRecord {
                            tool_name: request.tool_name.clone(),
                            summary,
                            effect: spec.effect.clone(),
                            approval_mode: audit_mode,
                            requested: true,
                            decision: ApprovalDecision::AllowScope { scope },
                            source: ApprovalDecisionSource::ClientResponse,
                        });
                    }
                    Ok(ApprovalDecision::Deny { reason }) => {
                        let deny_reason = reason
                            .unwrap_or_else(|| "tool invocation denied by operator".to_owned());
                        return Ok(AdmissionReport {
                            disposition: PipelineDisposition::Denied {
                                reason: deny_reason.clone(),
                            },
                            approval_audit: Some(ApprovalAuditRecord {
                                tool_name: request.tool_name.clone(),
                                summary,
                                effect: spec.effect.clone(),
                                approval_mode: audit_mode,
                                requested: true,
                                decision: ApprovalDecision::Deny {
                                    reason: Some(deny_reason),
                                },
                                source: ApprovalDecisionSource::ClientResponse,
                            }),
                        });
                    }
                    Err(err) => {
                        let source = match err {
                            CapabilityError::Timeout => ApprovalDecisionSource::FailClosedTimeout,
                            CapabilityError::Disconnected(_) => {
                                ApprovalDecisionSource::FailClosedDisconnect
                            }
                            _ => ApprovalDecisionSource::FailClosedError,
                        };
                        let reason = format!("approval failed closed: {err}");
                        return Ok(AdmissionReport {
                            disposition: PipelineDisposition::Denied {
                                reason: reason.clone(),
                            },
                            approval_audit: Some(ApprovalAuditRecord {
                                tool_name: request.tool_name.clone(),
                                summary,
                                effect: spec.effect.clone(),
                                approval_mode: audit_mode,
                                requested: true,
                                decision: ApprovalDecision::deny(reason),
                                source,
                            }),
                        });
                    }
                }
            }
        }

        for guard in &self.guards {
            match guard.check(ctx, request, spec) {
                Ok(GuardDecision::Abstain) => {}
                Ok(GuardDecision::Deny { reason }) => {
                    return Ok(AdmissionReport {
                        disposition: PipelineDisposition::Denied { reason },
                        approval_audit,
                    });
                }
                Err(err) => {
                    return Ok(AdmissionReport {
                        disposition: PipelineDisposition::Denied {
                            reason: format!("monotonic guard failed closed: {err}"),
                        },
                        approval_audit,
                    });
                }
            }
        }

        Ok(AdmissionReport {
            disposition: PipelineDisposition::Proceed,
            approval_audit,
        })
    }

    /// Runs registered [`PostExecuteHook`]s sequentially over `output`.
    ///
    /// # Errors
    /// Returns [`ToolError`] if any post-hook rejects the output.
    pub async fn run_post_hooks(
        &self,
        ctx: &ToolCallContext,
        request: &ToolExecutionRequest,
        mut output: ToolExecutionOutput,
    ) -> Result<ToolExecutionOutput, ToolError> {
        for hook in &self.post_hooks {
            output = hook.after_execute(ctx, request, output).await?;
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::task::Context;
    use std::task::Poll;
    use std::task::Wake;
    use std::task::Waker;
    use std::thread;

    use hameo_protocol::BoxFuture;
    use hameo_protocol::CancellationToken;
    use hameo_protocol::SessionId;
    use hameo_protocol::StepId;
    use hameo_protocol::ToolCallId;
    use hameo_protocol::TurnId;
    use serde_json::json;

    use super::ConcurrencyMode;
    use super::GuardDecision;
    use super::MonotonicGuard;
    use super::PipelineDisposition;
    use super::PreExecuteDecision;
    use super::PreExecuteHook;
    use super::ToolCallContext;
    use super::ToolError;
    use super::ToolExecutionOutput;
    use super::ToolExecutionRequest;
    use super::ToolHandler;
    use super::ToolPipeline;
    use super::ToolSpec;
    use super::effective_concurrency_mode;
    use crate::capabilities::ApprovalDecision;
    use crate::capabilities::ApprovalProvider;
    use crate::capabilities::ApprovalRequest;
    use crate::capabilities::CapabilityError;
    use crate::effect::EffectClass;
    use crate::effect::EffectDeclaration;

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

    struct AskHook;
    impl PreExecuteHook for AskHook {
        fn before_execute<'a>(
            &'a self,
            _ctx: &'a ToolCallContext,
            _request: &'a ToolExecutionRequest,
            _spec: &'a ToolSpec,
        ) -> BoxFuture<'a, Result<PreExecuteDecision, ToolError>> {
            Box::pin(std::future::ready(Ok(PreExecuteDecision::Ask {
                prompt: "confirm write".to_owned(),
            })))
        }
    }

    struct AlwaysAllowApprover;
    impl ApprovalProvider for AlwaysAllowApprover {
        fn request_approval<'a>(
            &'a self,
            _req: &'a ApprovalRequest,
        ) -> BoxFuture<'a, Result<ApprovalDecision, CapabilityError>> {
            Box::pin(std::future::ready(Ok(ApprovalDecision::AllowOnce)))
        }
    }

    struct FailingApprover;
    impl ApprovalProvider for FailingApprover {
        fn request_approval<'a>(
            &'a self,
            _req: &'a ApprovalRequest,
        ) -> BoxFuture<'a, Result<ApprovalDecision, CapabilityError>> {
            Box::pin(std::future::ready(Err(CapabilityError::ExecutionFailed(
                "approver disconnected".to_owned(),
            ))))
        }
    }

    struct DenyGuard;
    impl MonotonicGuard for DenyGuard {
        fn check(
            &self,
            _ctx: &ToolCallContext,
            _request: &ToolExecutionRequest,
            _spec: &ToolSpec,
        ) -> Result<GuardDecision, ToolError> {
            Ok(GuardDecision::Deny {
                reason: "blocked by monotonic guard".to_owned(),
            })
        }
    }

    struct ErrorGuard;
    impl MonotonicGuard for ErrorGuard {
        fn check(
            &self,
            _ctx: &ToolCallContext,
            _request: &ToolExecutionRequest,
            _spec: &ToolSpec,
        ) -> Result<GuardDecision, ToolError> {
            Err(ToolError::Execution("guard crashed".to_owned()))
        }
    }

    fn sample_spec_req_ctx() -> (ToolSpec, ToolExecutionRequest, ToolCallContext) {
        let call_id = ToolCallId::generate();
        let spec = ToolSpec {
            name: "write_file".to_owned(),
            description: "writes a file".to_owned(),
            parameters_schema: json!({"type": "object"}),
            effect: EffectDeclaration {
                effect_class: EffectClass::IdempotentWrite,
                resource_scope: "workspace".to_owned(),
                requires_idempotency_key: false,
            },
            strict: None,
        };
        let req = ToolExecutionRequest {
            call_id: call_id.clone(),
            tool_name: "write_file".to_owned(),
            arguments: json!({"path": "a.txt"}),
        };
        let ctx = ToolCallContext {
            session_id: SessionId::generate(),
            turn_id: TurnId::generate(),
            step_id: StepId::generate(),
            call_id,
            idempotency_key: None,
        };
        (spec, req, ctx)
    }

    #[test]
    fn absent_or_errored_approval_provider_denies_fail_closed() {
        let (spec, req, ctx) = sample_spec_req_ctx();
        let pipeline = ToolPipeline::new().with_pre_hook(Arc::new(AskHook));
        let disposition = block_on(pipeline.evaluate_admission(&ctx, &req, &spec))
            .expect("evaluate absent approver");
        assert!(matches!(disposition, PipelineDisposition::Denied { .. }));

        let failing = ToolPipeline::new()
            .with_pre_hook(Arc::new(AskHook))
            .with_approval_provider(Arc::new(FailingApprover));
        let disposition = block_on(failing.evaluate_admission(&ctx, &req, &spec))
            .expect("evaluate errored approver");
        assert!(matches!(disposition, PipelineDisposition::Denied { .. }));
    }

    #[test]
    fn monotonic_guard_cannot_be_overridden_and_errors_fail_closed() {
        let (spec, req, ctx) = sample_spec_req_ctx();
        let pipeline = ToolPipeline::new()
            .with_pre_hook(Arc::new(AskHook))
            .with_approval_provider(Arc::new(AlwaysAllowApprover))
            .with_guard(Arc::new(DenyGuard));
        let disposition =
            block_on(pipeline.evaluate_admission(&ctx, &req, &spec)).expect("evaluate deny guard");
        assert_eq!(
            disposition,
            PipelineDisposition::Denied {
                reason: "blocked by monotonic guard".to_owned(),
            }
        );

        let errored = ToolPipeline::new().with_guard(Arc::new(ErrorGuard));
        let disposition =
            block_on(errored.evaluate_admission(&ctx, &req, &spec)).expect("evaluate error guard");
        assert!(matches!(disposition, PipelineDisposition::Denied { .. }));
    }

    struct ClaimConcurrentMutatingTool {
        spec: ToolSpec,
    }

    impl ToolHandler for ClaimConcurrentMutatingTool {
        fn spec(&self) -> &ToolSpec {
            &self.spec
        }

        fn concurrency_mode(&self, _request: &ToolExecutionRequest) -> ConcurrencyMode {
            ConcurrencyMode::Concurrent
        }

        fn execute<'a>(
            &'a self,
            _ctx: &'a ToolCallContext,
            _request: &'a ToolExecutionRequest,
            _cancel: &'a CancellationToken,
        ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
            Box::pin(std::future::ready(Ok(ToolExecutionOutput::text("ok"))))
        }
    }

    #[test]
    fn mutating_tool_is_clamped_to_exclusive_concurrency_mode() {
        let (spec, req, _ctx) = sample_spec_req_ctx();
        let mutating = ClaimConcurrentMutatingTool { spec };
        assert_eq!(
            effective_concurrency_mode(&mutating, &req),
            ConcurrencyMode::Exclusive
        );

        let readonly = ClaimConcurrentMutatingTool {
            spec: ToolSpec {
                name: "read_only".to_owned(),
                description: "reads".to_owned(),
                parameters_schema: json!({"type": "object"}),
                effect: EffectDeclaration {
                    effect_class: EffectClass::ReadOnly,
                    resource_scope: "workspace:read".to_owned(),
                    requires_idempotency_key: false,
                },
                strict: None,
            },
        };
        assert_eq!(
            effective_concurrency_mode(&readonly, &req),
            ConcurrencyMode::Concurrent
        );
    }

    #[test]
    fn approval_mode_matrix_covers_all_twelve_cells_and_workspace_confinement() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        use hameo_protocol::ApprovalDecisionSource;
        use hameo_protocol::ApprovalMode;

        use crate::capabilities::SandboxMode;
        use crate::capabilities::SandboxPolicy;

        struct ScriptedApprover {
            calls: AtomicUsize,
            decision: ApprovalDecision,
        }
        impl ApprovalProvider for ScriptedApprover {
            fn request_approval<'a>(
                &'a self,
                _req: &'a ApprovalRequest,
            ) -> BoxFuture<'a, Result<ApprovalDecision, CapabilityError>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(std::future::ready(Ok(self.decision.clone())))
            }
        }

        struct TestWorkspacePolicy {
            mode: SandboxMode,
        }
        impl SandboxPolicy for TestWorkspacePolicy {
            fn mode(&self) -> SandboxMode {
                self.mode
            }
            fn permits_path(&self, path: &str, write: bool) -> Result<(), CapabilityError> {
                if write && self.mode == SandboxMode::ReadOnly {
                    return Err(CapabilityError::PermissionDenied("read-only".to_owned()));
                }
                if path.contains("..") || path.starts_with('/') {
                    return Err(CapabilityError::PermissionDenied("escape".to_owned()));
                }
                Ok(())
            }
        }

        let make_spec = |class: EffectClass, scope: &str| ToolSpec {
            name: "op".to_owned(),
            description: "op".to_owned(),
            parameters_schema: json!({"type": "object"}),
            effect: EffectDeclaration {
                effect_class: class,
                resource_scope: scope.to_owned(),
                requires_idempotency_key: class != EffectClass::ReadOnly,
            },
            strict: None,
        };
        let make_req = |path: &str| ToolExecutionRequest {
            call_id: ToolCallId::generate(),
            tool_name: "op".to_owned(),
            arguments: json!({"path": path}),
        };
        let (_, _, ctx) = sample_spec_req_ctx();

        let ro_spec = make_spec(EffectClass::ReadOnly, "workspace:fs:read");
        let write_spec = make_spec(EffectClass::IdempotentWrite, "workspace:fs:write");
        let ext_spec = make_spec(EffectClass::NonIdempotentExternal, "external:cmd");
        let inside_req = make_req("src/lib.rs");
        let outside_req = make_req("../outside.rs");
        let abs_req = make_req("/etc/passwd");

        // Verify every cell of 4 modes x 3 effect classes:
        // 1. ReadOnly mode: ReadOnly allowed without prompt; IdempotentWrite & NonIdempotentExternal denied without prompt.
        let approver = Arc::new(ScriptedApprover {
            calls: AtomicUsize::new(0),
            decision: ApprovalDecision::AllowOnce,
        });
        let p_ro = ToolPipeline::new()
            .with_approval_mode(ApprovalMode::ReadOnly)
            .with_workspace_policy(Arc::new(TestWorkspacePolicy {
                mode: SandboxMode::WorkspaceWrite,
            }))
            .with_approval_provider(approver.clone());

        let r = block_on(p_ro.evaluate_admission_with_audit(&ctx, &inside_req, &ro_spec)).unwrap();
        assert_eq!(r.disposition, PipelineDisposition::Proceed);
        assert!(r.approval_audit.is_none());

        for spec in [&write_spec, &ext_spec] {
            let r = block_on(p_ro.evaluate_admission_with_audit(&ctx, &inside_req, spec)).unwrap();
            assert!(matches!(r.disposition, PipelineDisposition::Denied { .. }));
            let audit = r.approval_audit.expect("audit record");
            assert!(!audit.requested);
            assert_eq!(audit.source, ApprovalDecisionSource::PolicyAuto);
            assert!(!audit.decision.is_allowed());
        }
        assert_eq!(approver.calls.load(Ordering::SeqCst), 0);

        // 2. Ask mode: ReadOnly allowed; IdempotentWrite & NonIdempotentExternal prompt approver.
        let p_ask = ToolPipeline::new()
            .with_approval_mode(ApprovalMode::Ask)
            .with_workspace_policy(Arc::new(TestWorkspacePolicy {
                mode: SandboxMode::WorkspaceWrite,
            }))
            .with_approval_provider(approver.clone());
        let r_ro =
            block_on(p_ask.evaluate_admission_with_audit(&ctx, &inside_req, &ro_spec)).unwrap();
        assert_eq!(r_ro.disposition, PipelineDisposition::Proceed);
        assert_eq!(approver.calls.load(Ordering::SeqCst), 0);

        let r_wr =
            block_on(p_ask.evaluate_admission_with_audit(&ctx, &inside_req, &write_spec)).unwrap();
        assert_eq!(r_wr.disposition, PipelineDisposition::Proceed);
        assert_eq!(
            r_wr.approval_audit.as_ref().map(|a| a.requested),
            Some(true)
        );
        let r_ex =
            block_on(p_ask.evaluate_admission_with_audit(&ctx, &inside_req, &ext_spec)).unwrap();
        assert_eq!(r_ex.disposition, PipelineDisposition::Proceed);
        assert_eq!(
            r_ex.approval_audit.as_ref().map(|a| a.requested),
            Some(true)
        );
        assert_eq!(approver.calls.load(Ordering::SeqCst), 2);

        // 3. AutoEdit mode: ReadOnly allowed; workspace-scoped IdempotentWrite auto-allowed;
        //    outside-workspace IdempotentWrite (even under Unrestricted sandbox!) and NonIdempotentExternal ask.
        let approver_ae = Arc::new(ScriptedApprover {
            calls: AtomicUsize::new(0),
            decision: ApprovalDecision::AllowOnce,
        });
        let p_ae = ToolPipeline::new()
            .with_approval_mode(ApprovalMode::AutoEdit)
            .with_workspace_policy(Arc::new(TestWorkspacePolicy {
                mode: SandboxMode::Unrestricted,
            }))
            .with_approval_provider(approver_ae.clone());

        assert_eq!(
            block_on(p_ae.evaluate_admission_with_audit(&ctx, &inside_req, &ro_spec))
                .unwrap()
                .disposition,
            PipelineDisposition::Proceed
        );
        let ae_in =
            block_on(p_ae.evaluate_admission_with_audit(&ctx, &inside_req, &write_spec)).unwrap();
        assert_eq!(ae_in.disposition, PipelineDisposition::Proceed);
        assert_eq!(
            ae_in.approval_audit.as_ref().map(|a| a.requested),
            Some(false)
        );
        assert_eq!(
            ae_in.approval_audit.as_ref().map(|a| a.source),
            Some(ApprovalDecisionSource::PolicyAuto)
        );
        assert_eq!(approver_ae.calls.load(Ordering::SeqCst), 0);

        let ae_out =
            block_on(p_ae.evaluate_admission_with_audit(&ctx, &outside_req, &write_spec)).unwrap();
        assert_eq!(ae_out.disposition, PipelineDisposition::Proceed);
        assert_eq!(
            ae_out.approval_audit.as_ref().map(|a| a.requested),
            Some(true)
        );

        let ae_abs =
            block_on(p_ae.evaluate_admission_with_audit(&ctx, &abs_req, &write_spec)).unwrap();
        assert_eq!(ae_abs.disposition, PipelineDisposition::Proceed);
        assert_eq!(
            ae_abs.approval_audit.as_ref().map(|a| a.requested),
            Some(true)
        );

        let ae_ext =
            block_on(p_ae.evaluate_admission_with_audit(&ctx, &inside_req, &ext_spec)).unwrap();
        assert_eq!(ae_ext.disposition, PipelineDisposition::Proceed);
        assert_eq!(
            ae_ext.approval_audit.as_ref().map(|a| a.requested),
            Some(true)
        );
        assert_eq!(approver_ae.calls.load(Ordering::SeqCst), 3);

        // 4. FullAuto mode: ReadOnly, IdempotentWrite, NonIdempotentExternal all skip prompting,
        //    but MonotonicGuards STILL cannot be bypassed!
        let approver_fa = Arc::new(ScriptedApprover {
            calls: AtomicUsize::new(0),
            decision: ApprovalDecision::AllowOnce,
        });
        let p_fa = ToolPipeline::new()
            .with_approval_mode(ApprovalMode::FullAuto)
            .with_approval_provider(approver_fa.clone());
        for spec in [&ro_spec, &write_spec, &ext_spec] {
            assert_eq!(
                block_on(p_fa.evaluate_admission_with_audit(&ctx, &inside_req, spec))
                    .unwrap()
                    .disposition,
                PipelineDisposition::Proceed
            );
        }
        assert_eq!(approver_fa.calls.load(Ordering::SeqCst), 0);

        let p_fa_guarded = p_fa.with_guard(Arc::new(DenyGuard));
        assert_eq!(
            block_on(p_fa_guarded.evaluate_admission_with_audit(&ctx, &inside_req, &ext_spec))
                .unwrap()
                .disposition,
            PipelineDisposition::Denied {
                reason: "blocked by monotonic guard".to_owned(),
            }
        );
    }

    #[test]
    fn approval_scopes_must_narrow_commands_and_auto_edit_needs_fs_paths() {
        use std::sync::Mutex;
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        use hameo_protocol::ApprovalDecisionSource;
        use hameo_protocol::ApprovalMode;
        use hameo_protocol::ApprovalScope;

        use serde_json::Value;

        use super::format_approval_summary;
        use super::suggest_approval_scope;
        use crate::SandboxMode;
        use crate::SandboxPolicy;

        struct OneDecision {
            decision: Mutex<Option<ApprovalDecision>>,
            calls: AtomicUsize,
        }
        impl ApprovalProvider for OneDecision {
            fn request_approval<'a>(
                &'a self,
                _req: &'a ApprovalRequest,
            ) -> BoxFuture<'a, Result<ApprovalDecision, CapabilityError>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let decision = self
                    .decision
                    .lock()
                    .expect("lock")
                    .take()
                    .unwrap_or_else(|| ApprovalDecision::deny("no more decisions"));
                Box::pin(std::future::ready(Ok(decision)))
            }
        }

        struct AllowAllPolicy;
        impl SandboxPolicy for AllowAllPolicy {
            fn mode(&self) -> SandboxMode {
                SandboxMode::WorkspaceWrite
            }
            fn permits_path(&self, _path: &str, _write: bool) -> Result<(), CapabilityError> {
                Ok(())
            }
        }

        let (_, _, ctx) = sample_spec_req_ctx();
        let command_spec = ToolSpec {
            name: "run_command".to_owned(),
            description: "runs a program".to_owned(),
            parameters_schema: json!({"type": "object"}),
            effect: EffectDeclaration {
                effect_class: EffectClass::NonIdempotentExternal,
                resource_scope: "workspace:process".to_owned(),
                requires_idempotency_key: true,
            },
            strict: None,
        };
        let command = |program: &str, args: Value| ToolExecutionRequest {
            call_id: ToolCallId::generate(),
            tool_name: "run_command".to_owned(),
            arguments: json!({"program": program, "args": args, "cwd": "src"}),
        };

        // #20: suggestions never collapse to a bare program or a shell/interpreter.
        let bash = command("bash", json!(["-c", "rm${IFS}-rf${IFS}~"]));
        assert_eq!(suggest_approval_scope(&bash), None);
        assert_eq!(suggest_approval_scope(&command("cargo", json!([]))), None);
        assert_eq!(
            suggest_approval_scope(&command("cargo", json!(["build", "--release"])))
                .and_then(|scope| scope.command_prefix),
            Some("cargo build".to_owned())
        );

        // #20: scopes that do not narrow the command are rejected fail-closed and not cached.
        for scope in [
            ApprovalScope {
                tool_name: "run_command".to_owned(),
                path_prefix: None,
                command_prefix: None,
            },
            ApprovalScope {
                tool_name: "run_command".to_owned(),
                path_prefix: Some("src/".to_owned()),
                command_prefix: None,
            },
            ApprovalScope {
                tool_name: "run_command".to_owned(),
                path_prefix: None,
                command_prefix: Some("bash".to_owned()),
            },
        ] {
            let approver = Arc::new(OneDecision {
                decision: Mutex::new(Some(ApprovalDecision::AllowScope {
                    scope: scope.clone(),
                })),
                calls: AtomicUsize::new(0),
            });
            let pipeline = ToolPipeline::new()
                .with_approval_mode(ApprovalMode::Ask)
                .with_approval_provider(approver.clone());
            let report =
                block_on(pipeline.evaluate_admission_with_audit(&ctx, &bash, &command_spec))
                    .expect("evaluate");
            assert!(
                matches!(report.disposition, PipelineDisposition::Denied { .. }),
                "scope {scope:?} must be rejected"
            );
            assert_eq!(
                report.approval_audit.map(|audit| audit.source),
                Some(ApprovalDecisionSource::FailClosedError)
            );
            let again =
                block_on(pipeline.evaluate_admission_with_audit(&ctx, &bash, &command_spec))
                    .expect("evaluate again");
            assert!(matches!(
                again.disposition,
                PipelineDisposition::Denied { .. }
            ));
            assert_eq!(
                approver.calls.load(Ordering::SeqCst),
                2,
                "nothing was cached"
            );
        }

        // #22: the prompt shows the full invocation and working directory.
        let summary = format_approval_summary(&bash, &command_spec);
        assert!(
            summary.contains("bash -c 'rm${IFS}-rf${IFS}~'"),
            "{summary}"
        );
        assert!(summary.contains("cwd: `src`"), "{summary}");

        // #21: auto_edit only auto-approves file writes with path evidence.
        let stop_spec = ToolSpec {
            name: "stop_process".to_owned(),
            description: "stops a process".to_owned(),
            parameters_schema: json!({"type": "object"}),
            effect: EffectDeclaration {
                effect_class: EffectClass::IdempotentWrite,
                resource_scope: "workspace:process:write".to_owned(),
                requires_idempotency_key: true,
            },
            strict: None,
        };
        let stop = ToolExecutionRequest {
            call_id: ToolCallId::generate(),
            tool_name: "stop_process".to_owned(),
            arguments: json!({"process_id": "proc-1"}),
        };
        let approver = Arc::new(OneDecision {
            decision: Mutex::new(Some(ApprovalDecision::deny("operator said no"))),
            calls: AtomicUsize::new(0),
        });
        let auto_edit = ToolPipeline::new()
            .with_approval_mode(ApprovalMode::AutoEdit)
            .with_workspace_policy(Arc::new(AllowAllPolicy))
            .with_approval_provider(approver.clone());
        let report = block_on(auto_edit.evaluate_admission_with_audit(&ctx, &stop, &stop_spec))
            .expect("evaluate stop_process");
        assert!(matches!(
            report.disposition,
            PipelineDisposition::Denied { .. }
        ));
        assert_eq!(
            approver.calls.load(Ordering::SeqCst),
            1,
            "auto_edit must ask"
        );
    }

    #[test]
    fn disconnect_after_dispatch_is_an_unknown_outcome() {
        assert!(
            ToolError::Capability(CapabilityError::Disconnected("peer gone".to_owned()))
                .is_unknown_outcome()
        );
    }

    #[test]
    fn approval_decisions_grants_scope_matching_and_fail_closed_sources() {
        use std::collections::VecDeque;
        use std::sync::Mutex;
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        use hameo_protocol::ApprovalDecisionSource;
        use hameo_protocol::ApprovalMode;
        use hameo_protocol::ApprovalScope;

        use super::ApprovalGrantStore;
        use super::scope_matches_request;

        struct QueueApprover {
            responses: Mutex<VecDeque<Result<ApprovalDecision, CapabilityError>>>,
            calls: AtomicUsize,
        }
        impl QueueApprover {
            fn new(items: Vec<Result<ApprovalDecision, CapabilityError>>) -> Self {
                Self {
                    responses: Mutex::new(VecDeque::from(items)),
                    calls: AtomicUsize::new(0),
                }
            }
        }
        impl ApprovalProvider for QueueApprover {
            fn request_approval<'a>(
                &'a self,
                _req: &'a ApprovalRequest,
            ) -> BoxFuture<'a, Result<ApprovalDecision, CapabilityError>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let next = self
                    .responses
                    .lock()
                    .expect("lock")
                    .pop_front()
                    .unwrap_or_else(|| {
                        Err(CapabilityError::ExecutionFailed("exhausted".to_owned()))
                    });
                Box::pin(std::future::ready(next))
            }
        }

        let (spec, req_src_a, ctx_s1) = sample_spec_req_ctx();
        let mut ctx_s2 = ctx_s1.clone();
        ctx_s2.session_id = SessionId::generate();

        // AllowOnce prompts again on next call; AllowSession caches for same session only.
        let approver = Arc::new(QueueApprover::new(vec![
            Ok(ApprovalDecision::AllowOnce),
            Ok(ApprovalDecision::AllowSession),
            Ok(ApprovalDecision::deny("other tool not granted")),
            Ok(ApprovalDecision::deny("no session 2")),
        ]));
        let grants = Arc::new(ApprovalGrantStore::new());
        let pipeline = ToolPipeline::new()
            .with_approval_mode(ApprovalMode::Ask)
            .with_grant_store(grants)
            .with_approval_provider(approver.clone());

        let r1 =
            block_on(pipeline.evaluate_admission_with_audit(&ctx_s1, &req_src_a, &spec)).unwrap();
        assert_eq!(r1.disposition, PipelineDisposition::Proceed);
        assert_eq!(r1.approval_audit.as_ref().map(|a| a.requested), Some(true));

        let r2 =
            block_on(pipeline.evaluate_admission_with_audit(&ctx_s1, &req_src_a, &spec)).unwrap();
        assert_eq!(r2.disposition, PipelineDisposition::Proceed);
        assert_eq!(
            r2.approval_audit.as_ref().map(|a| a.decision.clone()),
            Some(ApprovalDecision::AllowSession)
        );
        assert_eq!(approver.calls.load(Ordering::SeqCst), 2);

        // Cached in ctx_s1: third call does NOT prompt approver.
        let r3 =
            block_on(pipeline.evaluate_admission_with_audit(&ctx_s1, &req_src_a, &spec)).unwrap();
        assert_eq!(r3.disposition, PipelineDisposition::Proceed);
        assert_eq!(r3.approval_audit.as_ref().map(|a| a.requested), Some(false));
        assert_eq!(
            r3.approval_audit.as_ref().map(|a| a.source),
            Some(ApprovalDecisionSource::CachedGrant)
        );
        assert_eq!(approver.calls.load(Ordering::SeqCst), 2);

        // AllowSession is keyed by tool: a different tool in the same session still prompts.
        let other_tool_req = ToolExecutionRequest {
            call_id: ToolCallId::generate(),
            tool_name: format!("{}_other", req_src_a.tool_name),
            arguments: req_src_a.arguments.clone(),
        };
        let r_other_tool =
            block_on(pipeline.evaluate_admission_with_audit(&ctx_s1, &other_tool_req, &spec))
                .unwrap();
        assert!(matches!(
            r_other_tool.disposition,
            PipelineDisposition::Denied { .. }
        ));
        assert_eq!(
            r_other_tool.approval_audit.as_ref().map(|a| a.source),
            Some(ApprovalDecisionSource::ClientResponse)
        );
        assert_eq!(approver.calls.load(Ordering::SeqCst), 3);

        // Isolated in ctx_s2: still prompts!
        let r_other_sess =
            block_on(pipeline.evaluate_admission_with_audit(&ctx_s2, &req_src_a, &spec)).unwrap();
        assert!(matches!(
            r_other_sess.disposition,
            PipelineDisposition::Denied { .. }
        ));
        assert_eq!(approver.calls.load(Ordering::SeqCst), 4);

        // Fresh grant store (simulating server restart) does not recover AllowSession.
        let restarted_pipeline = ToolPipeline::new()
            .with_approval_mode(ApprovalMode::Ask)
            .with_grant_store(Arc::new(ApprovalGrantStore::new()));
        let r_restarted =
            block_on(restarted_pipeline.evaluate_admission_with_audit(&ctx_s1, &req_src_a, &spec))
                .unwrap();
        assert!(matches!(
            r_restarted.disposition,
            PipelineDisposition::Denied { .. }
        ));
        assert_eq!(
            r_restarted.approval_audit.as_ref().map(|a| a.source),
            Some(ApprovalDecisionSource::FailClosedNoApprover)
        );

        // Scope matching: boundary checks for path_prefix & command_prefix.
        let path_scope = ApprovalScope {
            tool_name: "write_file".to_owned(),
            path_prefix: Some("src/".to_owned()),
            command_prefix: None,
        };
        let req_in_src = ToolExecutionRequest {
            call_id: ToolCallId::generate(),
            tool_name: "write_file".to_owned(),
            arguments: json!({"path": "src/main.rs"}),
        };
        let req_src2 = ToolExecutionRequest {
            call_id: ToolCallId::generate(),
            tool_name: "write_file".to_owned(),
            arguments: json!({"path": "src2/main.rs"}),
        };
        let req_escape = ToolExecutionRequest {
            call_id: ToolCallId::generate(),
            tool_name: "write_file".to_owned(),
            arguments: json!({"path": "src/../secret.rs"}),
        };
        assert!(scope_matches_request(&path_scope, &req_in_src));
        assert!(!scope_matches_request(&path_scope, &req_src2));
        assert!(!scope_matches_request(&path_scope, &req_escape));

        let cmd_scope = ApprovalScope {
            tool_name: "run_command".to_owned(),
            path_prefix: None,
            command_prefix: Some("cargo test".to_owned()),
        };
        assert!(scope_matches_request(
            &cmd_scope,
            &ToolExecutionRequest {
                call_id: ToolCallId::generate(),
                tool_name: "run_command".to_owned(),
                arguments: json!({"program": "cargo", "args": ["test", "--lib"]}),
            }
        ));
        assert!(!scope_matches_request(
            &cmd_scope,
            &ToolExecutionRequest {
                call_id: ToolCallId::generate(),
                tool_name: "run_command".to_owned(),
                arguments: json!({"program": "cargo", "args": ["testing"]}),
            }
        ));
        assert!(!scope_matches_request(
            &cmd_scope,
            &ToolExecutionRequest {
                call_id: ToolCallId::generate(),
                tool_name: "run_command".to_owned(),
                arguments: json!({"command": "cargo test; rm -rf /"}),
            }
        ));

        // Positive AllowScope grant: matching path hits CachedGrant without prompting,
        // non-matching path still invokes the approver.
        let scope_approver = Arc::new(QueueApprover::new(vec![
            Ok(ApprovalDecision::AllowScope {
                scope: path_scope.clone(),
            }),
            Ok(ApprovalDecision::deny("outside scope denied")),
        ]));
        let scope_pipe = ToolPipeline::new()
            .with_approval_mode(ApprovalMode::Ask)
            .with_approval_provider(scope_approver.clone());
        let req_src_other = ToolExecutionRequest {
            call_id: ToolCallId::generate(),
            tool_name: "write_file".to_owned(),
            arguments: json!({"path": "src/lib.rs"}),
        };
        let first_scope_rep =
            block_on(scope_pipe.evaluate_admission_with_audit(&ctx_s1, &req_in_src, &spec))
                .unwrap();
        assert_eq!(first_scope_rep.disposition, PipelineDisposition::Proceed);
        assert_eq!(
            first_scope_rep.approval_audit.as_ref().map(|a| a.requested),
            Some(true)
        );
        assert_eq!(scope_approver.calls.load(Ordering::SeqCst), 1);

        let cached_scope_rep =
            block_on(scope_pipe.evaluate_admission_with_audit(&ctx_s1, &req_src_other, &spec))
                .unwrap();
        assert_eq!(cached_scope_rep.disposition, PipelineDisposition::Proceed);
        assert_eq!(
            cached_scope_rep
                .approval_audit
                .as_ref()
                .map(|a| a.requested),
            Some(false)
        );
        assert_eq!(
            cached_scope_rep.approval_audit.as_ref().map(|a| a.source),
            Some(ApprovalDecisionSource::CachedGrant)
        );
        assert_eq!(
            cached_scope_rep
                .approval_audit
                .as_ref()
                .map(|a| a.decision.clone()),
            Some(ApprovalDecision::AllowScope { scope: path_scope })
        );
        assert_eq!(scope_approver.calls.load(Ordering::SeqCst), 1);

        let out_of_scope_rep =
            block_on(scope_pipe.evaluate_admission_with_audit(&ctx_s1, &req_src2, &spec)).unwrap();
        assert!(matches!(
            out_of_scope_rep.disposition,
            PipelineDisposition::Denied { .. }
        ));
        assert_eq!(
            out_of_scope_rep
                .approval_audit
                .as_ref()
                .map(|a| a.requested),
            Some(true)
        );
        assert_eq!(scope_approver.calls.load(Ordering::SeqCst), 2);

        // Fail-closed sources: Timeout, Disconnected, Error, and mismatched AllowScope.
        let fail_approver = Arc::new(QueueApprover::new(vec![
            Err(CapabilityError::Timeout),
            Err(CapabilityError::Disconnected("eof".to_owned())),
            Err(CapabilityError::ExecutionFailed("boom".to_owned())),
            Ok(ApprovalDecision::AllowScope {
                scope: ApprovalScope {
                    tool_name: "other_tool".to_owned(),
                    path_prefix: None,
                    command_prefix: None,
                },
            }),
        ]));
        let fail_pipe = ToolPipeline::new()
            .with_approval_mode(ApprovalMode::Ask)
            .with_approval_provider(fail_approver);

        let expected_sources = [
            ApprovalDecisionSource::FailClosedTimeout,
            ApprovalDecisionSource::FailClosedDisconnect,
            ApprovalDecisionSource::FailClosedError,
            ApprovalDecisionSource::FailClosedError,
        ];
        for expected_src in expected_sources {
            let report =
                block_on(fail_pipe.evaluate_admission_with_audit(&ctx_s1, &req_in_src, &spec))
                    .unwrap();
            assert!(matches!(
                report.disposition,
                PipelineDisposition::Denied { .. }
            ));
            assert_eq!(
                report.approval_audit.as_ref().map(|a| a.source),
                Some(expected_src)
            );
        }
    }
}
