use std::sync::Arc;

use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_tools::EffectClass;
use hameo_tools::EffectDeclaration;
use hameo_tools::SandboxPolicy;
use hameo_tools::ToolCallContext;
use hameo_tools::ToolError;
use hameo_tools::ToolExecutionOutput;
use hameo_tools::ToolExecutionRequest;
use hameo_tools::ToolHandler;
use hameo_tools::ToolSpec;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;

use super::fs_tools::check_non_empty;
use super::fs_tools::parse_args_value;
use crate::process_session::LocalProcessSessionManager;
use crate::process_session::ManagedProcessId;
use crate::process_session::ManagedProcessReadOutput;
use crate::process_session::ManagedProcessStatus;
use crate::process_session::ProcessLaunchMode;
use crate::sandbox::LocalSandboxPolicy;

const MAX_WAIT_MS: u64 = 30_000;
const DEFAULT_START_WAIT_MS: u64 = 500;
const DEFAULT_WRITE_WAIT_MS: u64 = 200;
const DEFAULT_READ_MAX_BYTES: usize = 65_536;
const MAX_READ_OUTPUT_BYTES: usize = 262_144;
const DEFAULT_STOP_GRACE_MS: u64 = 1_000;
const MAX_STOP_GRACE_MS: u64 = 10_000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartProcessArgs {
    program: String,
    #[serde(default)]
    args: Option<Vec<String>>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    cols: Option<u16>,
    #[serde(default)]
    rows: Option<u16>,
    #[serde(default)]
    wait_ms: Option<u64>,
}

/// Starts a managed background (`pipe`) or interactive (`pty`) subprocess inside the workspace.
#[derive(Debug)]
pub struct StartProcessTool {
    spec: ToolSpec,
    manager: Arc<LocalProcessSessionManager>,
    policy: Arc<LocalSandboxPolicy>,
    max_output_bytes: usize,
}

impl StartProcessTool {
    /// Creates a new `start_process` tool backed by `manager`.
    #[must_use]
    pub fn new(
        manager: Arc<LocalProcessSessionManager>,
        policy: Arc<LocalSandboxPolicy>,
        max_output_bytes: usize,
    ) -> Self {
        Self {
            spec: ToolSpec {
                name: "start_process".to_owned(),
                description: "Starts a long-lived background subprocess (`pipe` or interactive `pty`) confined to the workspace and returns its process_id plus initial output.".to_owned(),
                parameters_schema: json!({
                    "type": "object",
                    "properties": {
                        "program": { "type": "string", "description": "Executable name or path (no shell interpolation)" },
                        "args": { "type": "array", "items": { "type": "string" } },
                        "cwd": { "type": "string", "description": "Optional workspace-relative working directory" },
                        "mode": { "type": "string", "enum": ["pipe", "pty"], "description": "Execution mode: 'pipe' (default) or interactive 'pty'" },
                        "cols": { "type": "integer", "minimum": 20, "maximum": 500 },
                        "rows": { "type": "integer", "minimum": 5, "maximum": 200 },
                        "wait_ms": { "type": "integer", "minimum": 0, "maximum": 30000 }
                    },
                    "required": ["program"],
                    "additionalProperties": false
                }),
                effect: EffectDeclaration {
                    effect_class: EffectClass::NonIdempotentExternal,
                    resource_scope: "workspace:process".to_owned(),
                    requires_idempotency_key: true,
                },
                strict: None,
            },
            manager,
            policy,
            max_output_bytes: max_output_bytes.max(1024),
        }
    }

    fn parse_and_validate(
        arguments: &Value,
    ) -> Result<(StartProcessArgs, ProcessLaunchMode, u64), ToolError> {
        let args: StartProcessArgs = parse_args_value("start_process", arguments)?;
        check_non_empty(&args.program, "program")?;
        if args.program.contains('\0') {
            return Err(ToolError::InvalidArguments(
                "field `program` must not contain NUL bytes".to_owned(),
            ));
        }

        let cols = args.cols.unwrap_or(120);
        if !(20..=500).contains(&cols) {
            return Err(ToolError::InvalidArguments(format!(
                "cols ({cols}) must be within 20..=500"
            )));
        }
        let rows = args.rows.unwrap_or(40);
        if !(5..=200).contains(&rows) {
            return Err(ToolError::InvalidArguments(format!(
                "rows ({rows}) must be within 5..=200"
            )));
        }

        let mode = match args.mode.as_deref() {
            None | Some("pipe") => ProcessLaunchMode::Pipe,
            Some("pty") => ProcessLaunchMode::Pty { cols, rows },
            Some(other) => {
                return Err(ToolError::InvalidArguments(format!(
                    "unsupported mode `{other}` (expected 'pipe' or 'pty')"
                )));
            }
        };

        let wait_ms = args.wait_ms.unwrap_or(DEFAULT_START_WAIT_MS);
        if wait_ms > MAX_WAIT_MS {
            return Err(ToolError::InvalidArguments(format!(
                "wait_ms ({wait_ms}) must be <= {MAX_WAIT_MS}"
            )));
        }

        Ok((args, mode, wait_ms))
    }
}

impl ToolHandler for StartProcessTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn validate_arguments(&self, arguments: &Value) -> Result<(), ToolError> {
        Self::parse_and_validate(arguments).map(|_| ())
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let (args, mode, wait_ms) = Self::parse_and_validate(&request.arguments)?;
            if let Some(ref cwd) = args.cwd {
                if !cwd.trim().is_empty() && cwd.trim() != "." {
                    self.policy.permits_path(cwd, true)?;
                }
            } else {
                self.policy.permits_path(".", true)?;
            }

            let proc_args = args.args.unwrap_or_default();
            let out = self
                .manager
                .start_process(
                    &ctx.session_id,
                    &args.program,
                    &proc_args,
                    args.cwd.as_deref(),
                    mode,
                    wait_ms,
                    self.max_output_bytes,
                    cancel,
                )
                .await?;

            Ok(render_process_output("start_process", &out))
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadProcessOutputArgs {
    process_id: String,
    #[serde(default)]
    wait_ms: Option<u64>,
    #[serde(default)]
    max_bytes: Option<usize>,
}

/// Reads incremental buffered output from a managed background or PTY process.
#[derive(Debug)]
pub struct ReadProcessOutputTool {
    spec: ToolSpec,
    manager: Arc<LocalProcessSessionManager>,
}

impl ReadProcessOutputTool {
    /// Creates a new `read_process_output` tool backed by `manager`.
    #[must_use]
    pub fn new(manager: Arc<LocalProcessSessionManager>) -> Self {
        Self {
            spec: ToolSpec {
                name: "read_process_output".to_owned(),
                description: "Reads unread output from a managed background/PTY process, optionally waiting for new bytes or exit.".to_owned(),
                parameters_schema: json!({
                    "type": "object",
                    "properties": {
                        "process_id": { "type": "string" },
                        "wait_ms": { "type": "integer", "minimum": 0, "maximum": 30000 },
                        "max_bytes": { "type": "integer", "minimum": 1, "maximum": 262144 }
                    },
                    "required": ["process_id"],
                    "additionalProperties": false
                }),
                effect: EffectDeclaration {
                    effect_class: EffectClass::ReadOnly,
                    resource_scope: "workspace:process:read".to_owned(),
                    requires_idempotency_key: false,
                },
                strict: None,
            },
            manager,
        }
    }

    fn parse_and_validate(arguments: &Value) -> Result<(ManagedProcessId, u64, usize), ToolError> {
        let args: ReadProcessOutputArgs = parse_args_value("read_process_output", arguments)?;
        let pid = ManagedProcessId::new(args.process_id)?;
        let wait_ms = args.wait_ms.unwrap_or(0);
        if wait_ms > MAX_WAIT_MS {
            return Err(ToolError::InvalidArguments(format!(
                "wait_ms ({wait_ms}) must be <= {MAX_WAIT_MS}"
            )));
        }
        let max_bytes = match args.max_bytes {
            Some(0) => {
                return Err(ToolError::InvalidArguments(
                    "max_bytes must be >= 1".to_owned(),
                ));
            }
            Some(n) => n.min(MAX_READ_OUTPUT_BYTES),
            None => DEFAULT_READ_MAX_BYTES,
        };
        Ok((pid, wait_ms, max_bytes))
    }
}

impl ToolHandler for ReadProcessOutputTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn validate_arguments(&self, arguments: &Value) -> Result<(), ToolError> {
        Self::parse_and_validate(arguments).map(|_| ())
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let (pid, wait_ms, max_bytes) = Self::parse_and_validate(&request.arguments)?;
            let out = self
                .manager
                .read_output(&ctx.session_id, &pid, wait_ms, max_bytes, cancel)
                .await?;
            Ok(render_process_output("read_process_output", &out))
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteProcessInputArgs {
    process_id: String,
    input: String,
    #[serde(default)]
    append_newline: Option<bool>,
    #[serde(default)]
    wait_ms: Option<u64>,
}

/// Sends input text to a running managed background or PTY process.
#[derive(Debug)]
pub struct WriteProcessInputTool {
    spec: ToolSpec,
    manager: Arc<LocalProcessSessionManager>,
    policy: Arc<LocalSandboxPolicy>,
    max_output_bytes: usize,
}

impl WriteProcessInputTool {
    /// Creates a new `write_process_input` tool backed by `manager`.
    #[must_use]
    pub fn new(
        manager: Arc<LocalProcessSessionManager>,
        policy: Arc<LocalSandboxPolicy>,
        max_output_bytes: usize,
    ) -> Self {
        Self {
            spec: ToolSpec {
                name: "write_process_input".to_owned(),
                description: "Writes input text to a running managed process stdin or PTY and optionally waits for immediate output.".to_owned(),
                parameters_schema: json!({
                    "type": "object",
                    "properties": {
                        "process_id": { "type": "string" },
                        "input": { "type": "string" },
                        "append_newline": { "type": "boolean" },
                        "wait_ms": { "type": "integer", "minimum": 0, "maximum": 30000 }
                    },
                    "required": ["process_id", "input"],
                    "additionalProperties": false
                }),
                effect: EffectDeclaration {
                    effect_class: EffectClass::NonIdempotentExternal,
                    resource_scope: "workspace:process:write".to_owned(),
                    requires_idempotency_key: true,
                },
                strict: None,
            },
            manager,
            policy,
            max_output_bytes: max_output_bytes.max(1024),
        }
    }

    fn parse_and_validate(
        arguments: &Value,
    ) -> Result<(ManagedProcessId, Vec<u8>, u64), ToolError> {
        let args: WriteProcessInputArgs = parse_args_value("write_process_input", arguments)?;
        let pid = ManagedProcessId::new(args.process_id)?;
        let append_newline = args.append_newline.unwrap_or(false);
        if args.input.is_empty() && !append_newline {
            return Err(ToolError::InvalidArguments(
                "input must not be empty unless append_newline=true".to_owned(),
            ));
        }
        let wait_ms = args.wait_ms.unwrap_or(DEFAULT_WRITE_WAIT_MS);
        if wait_ms > MAX_WAIT_MS {
            return Err(ToolError::InvalidArguments(format!(
                "wait_ms ({wait_ms}) must be <= {MAX_WAIT_MS}"
            )));
        }
        let mut payload = args.input.into_bytes();
        if append_newline {
            payload.push(b'\n');
        }
        Ok((pid, payload, wait_ms))
    }
}

impl ToolHandler for WriteProcessInputTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn validate_arguments(&self, arguments: &Value) -> Result<(), ToolError> {
        Self::parse_and_validate(arguments).map(|_| ())
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            self.policy.permits_path(".", true)?;
            let (pid, payload, wait_ms) = Self::parse_and_validate(&request.arguments)?;
            let out = self
                .manager
                .write_input(
                    &ctx.session_id,
                    &pid,
                    payload,
                    wait_ms,
                    self.max_output_bytes,
                    cancel,
                )
                .await?;
            Ok(render_process_output("write_process_input", &out))
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StopProcessArgs {
    process_id: String,
    #[serde(default)]
    grace_ms: Option<u64>,
}

/// Gracefully stops a managed background or PTY process and drains final output.
#[derive(Debug)]
pub struct StopProcessTool {
    spec: ToolSpec,
    manager: Arc<LocalProcessSessionManager>,
    policy: Arc<LocalSandboxPolicy>,
    max_output_bytes: usize,
}

impl StopProcessTool {
    /// Creates a new `stop_process` tool backed by `manager`.
    #[must_use]
    pub fn new(
        manager: Arc<LocalProcessSessionManager>,
        policy: Arc<LocalSandboxPolicy>,
        max_output_bytes: usize,
    ) -> Self {
        Self {
            spec: ToolSpec {
                name: "stop_process".to_owned(),
                description: "Stops a running managed background or PTY process (SIGTERM then SIGKILL) and returns remaining buffered output.".to_owned(),
                parameters_schema: json!({
                    "type": "object",
                    "properties": {
                        "process_id": { "type": "string" },
                        "grace_ms": { "type": "integer", "minimum": 0, "maximum": 10000 }
                    },
                    "required": ["process_id"],
                    "additionalProperties": false
                }),
                effect: EffectDeclaration {
                    effect_class: EffectClass::IdempotentWrite,
                    resource_scope: "workspace:process:write".to_owned(),
                    requires_idempotency_key: true,
                },
                strict: None,
            },
            manager,
            policy,
            max_output_bytes: max_output_bytes.max(1024),
        }
    }

    fn parse_and_validate(arguments: &Value) -> Result<(ManagedProcessId, u64), ToolError> {
        let args: StopProcessArgs = parse_args_value("stop_process", arguments)?;
        let pid = ManagedProcessId::new(args.process_id)?;
        let grace_ms = args.grace_ms.unwrap_or(DEFAULT_STOP_GRACE_MS);
        if grace_ms > MAX_STOP_GRACE_MS {
            return Err(ToolError::InvalidArguments(format!(
                "grace_ms ({grace_ms}) must be <= {MAX_STOP_GRACE_MS}"
            )));
        }
        Ok((pid, grace_ms))
    }
}

impl ToolHandler for StopProcessTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn validate_arguments(&self, arguments: &Value) -> Result<(), ToolError> {
        Self::parse_and_validate(arguments).map(|_| ())
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            self.policy.permits_path(".", true)?;
            let (pid, grace_ms) = Self::parse_and_validate(&request.arguments)?;
            let out = self
                .manager
                .stop_process(&ctx.session_id, &pid, grace_ms, self.max_output_bytes)
                .await?;
            Ok(render_process_output("stop_process", &out))
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListProcessesArgs {}

/// Lists managed background and PTY processes owned by the active session.
#[derive(Debug)]
pub struct ListProcessesTool {
    spec: ToolSpec,
    manager: Arc<LocalProcessSessionManager>,
}

impl ListProcessesTool {
    /// Creates a new `list_processes` tool backed by `manager`.
    #[must_use]
    pub fn new(manager: Arc<LocalProcessSessionManager>) -> Self {
        Self {
            spec: ToolSpec {
                name: "list_processes".to_owned(),
                description: "Lists managed background and PTY processes started in the current session along with their statuses and unread output counts.".to_owned(),
                parameters_schema: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
                effect: EffectDeclaration {
                    effect_class: EffectClass::ReadOnly,
                    resource_scope: "workspace:process:read".to_owned(),
                    requires_idempotency_key: false,
                },
                strict: None,
            },
            manager,
        }
    }
}

impl ToolHandler for ListProcessesTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn validate_arguments(&self, arguments: &Value) -> Result<(), ToolError> {
        let _: ListProcessesArgs = parse_args_value("list_processes", arguments)?;
        Ok(())
    }

    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let _: ListProcessesArgs = parse_args_value("list_processes", &request.arguments)?;
            let items = self.manager.list_processes(&ctx.session_id)?;
            let content = if items.is_empty() {
                "(no managed processes)".to_owned()
            } else {
                items
                    .iter()
                    .map(|p| {
                        format!(
                            "{} | {} | {:?} | {} | unread={} bytes | uptime={}ms",
                            p.process_id,
                            p.program,
                            p.mode,
                            format_status(&p.status),
                            p.unread_bytes,
                            p.uptime_ms
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            Ok(ToolExecutionOutput::text(content)
                .with_audit_summary(format!("list_processes count={}", items.len()))
                .with_metadata(json!({ "count": items.len() })))
        })
    }
}

fn format_status(status: &ManagedProcessStatus) -> String {
    match status {
        ManagedProcessStatus::Running => "running".to_owned(),
        ManagedProcessStatus::Exited { exit_code } => format!("exited(exit_code={exit_code})"),
        ManagedProcessStatus::Terminated { exit_code, reason } => match exit_code {
            Some(code) => format!("terminated(exit_code={code}, reason={reason})"),
            None => format!("terminated(reason={reason})"),
        },
    }
}

fn render_process_output(tool_name: &str, out: &ManagedProcessReadOutput) -> ToolExecutionOutput {
    let status_str = format_status(&out.status);
    let mut sections = vec![
        format!("process_id: {}", out.process_id),
        format!("status: {status_str}"),
    ];
    if out.dropped_stdout_bytes > 0 || out.dropped_stderr_bytes > 0 {
        sections.push(format!(
            "dropped_bytes: stdout={}, stderr={}",
            out.dropped_stdout_bytes, out.dropped_stderr_bytes
        ));
    }
    if !out.stdout.is_empty() {
        sections.push(format!("stdout:\n{}", out.stdout));
    }
    if !out.stderr.is_empty() {
        sections.push(format!("stderr:\n{}", out.stderr));
    }
    if out.remaining_unread_bytes > 0 {
        sections.push(format!(
            "remaining_unread_bytes: {}",
            out.remaining_unread_bytes
        ));
    }

    let is_error = matches!(
        out.status,
        ManagedProcessStatus::Exited { exit_code } if exit_code != 0
    );
    let body = sections.join("\n");
    let result = if is_error {
        ToolExecutionOutput::error(body)
    } else {
        ToolExecutionOutput::text(body)
    };

    result
        .with_audit_summary(format!(
            "{tool_name} process_id={} status={status_str}",
            out.process_id
        ))
        .with_metadata(json!({
            "process_id": out.process_id.as_str(),
            "mode": out.mode,
            "status": out.status,
            "dropped_stdout_bytes": out.dropped_stdout_bytes,
            "dropped_stderr_bytes": out.dropped_stderr_bytes,
            "remaining_unread_bytes": out.remaining_unread_bytes,
        }))
}
