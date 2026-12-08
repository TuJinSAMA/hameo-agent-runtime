use std::sync::Arc;

use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_tools::CapabilityError;
use hameo_tools::EffectClass;
use hameo_tools::EffectDeclaration;
use hameo_tools::ProcessSpec;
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

use crate::process::AsyncProcessExecutor;
use crate::process::ProcessRunError;
use crate::sandbox::LocalSandboxPolicy;

#[derive(Deserialize)]
struct RunCommandArgs {
    program: String,
    #[serde(default)]
    args: Option<Vec<String>>,
    cwd: Option<String>,
    timeout_ms: Option<u64>,
}

/// Executes a structured command (`program` + `args`) via [`AsyncProcessExecutor`] inside the workspace.
pub struct RunCommandTool {
    spec: ToolSpec,
    executor: Arc<dyn AsyncProcessExecutor>,
    policy: Arc<LocalSandboxPolicy>,
    default_timeout_ms: u64,
    max_timeout_ms: u64,
    max_output_bytes: usize,
}

impl std::fmt::Debug for RunCommandTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunCommandTool")
            .field("default_timeout_ms", &self.default_timeout_ms)
            .field("max_timeout_ms", &self.max_timeout_ms)
            .field("max_output_bytes", &self.max_output_bytes)
            .finish_non_exhaustive()
    }
}

impl RunCommandTool {
    /// Creates a new structured `run_command` tool declared as [`EffectClass::NonIdempotentExternal`].
    #[must_use]
    pub fn new(
        executor: Arc<dyn AsyncProcessExecutor>,
        policy: Arc<LocalSandboxPolicy>,
        default_timeout_ms: u64,
        max_timeout_ms: u64,
        max_output_bytes: usize,
    ) -> Self {
        Self {
            spec: ToolSpec {
                name: "run_command".to_owned(),
                description: "Executes a structured subprocess (`program` + `args`, without shell interpolation) confined to the workspace.".to_owned(),
                parameters_schema: json!({
                    "type": "object",
                    "properties": {
                        "program": { "type": "string" },
                        "args": { "type": "array", "items": { "type": "string" } },
                        "cwd": { "type": "string", "description": "Optional workspace-relative working directory" },
                        "timeout_ms": { "type": "integer", "minimum": 1 }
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
            executor,
            policy,
            default_timeout_ms,
            max_timeout_ms,
            max_output_bytes,
        }
    }

    fn parse_and_validate(&self, arguments: &Value) -> Result<ProcessSpec, ToolError> {
        let args: RunCommandArgs = serde_json::from_value(arguments.clone()).map_err(|err| {
            ToolError::InvalidArguments(format!("invalid `run_command` arguments: {err}"))
        })?;
        if args.program.trim().is_empty() {
            return Err(ToolError::InvalidArguments(
                "field `program` must not be empty".to_owned(),
            ));
        }

        let timeout_ms = args.timeout_ms.unwrap_or(self.default_timeout_ms);
        if timeout_ms == 0 || timeout_ms > self.max_timeout_ms {
            return Err(ToolError::InvalidArguments(format!(
                "timeout_ms ({timeout_ms}) must be within 1..={}",
                self.max_timeout_ms
            )));
        }

        Ok(ProcessSpec {
            program: args.program,
            args: args.args.unwrap_or_default(),
            cwd: args.cwd,
            timeout_ms,
        })
    }
}

impl ToolHandler for RunCommandTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn validate_arguments(&self, arguments: &Value) -> Result<(), ToolError> {
        self.parse_and_validate(arguments).map(|_| ())
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let proc_spec = self.parse_and_validate(&request.arguments)?;

            if let Some(ref cwd) = proc_spec.cwd {
                if !cwd.trim().is_empty() && cwd.trim() != "." {
                    self.policy.permits_path(cwd, true)?;
                }
            } else {
                // Ensure read-only sandboxes fail closed even without explicit cwd.
                self.policy.permits_path(".", true)?;
            }

            match self
                .executor
                .run_async(&proc_spec, cancel, self.max_output_bytes)
                .await
            {
                Ok(out) => {
                    let mut sections = vec![format!("exit_code: {}", out.exit_code)];
                    if !out.stdout.is_empty() {
                        let suffix = if out.stdout_truncated {
                            "\n...[stdout truncated]"
                        } else {
                            ""
                        };
                        sections.push(format!("stdout:\n{}{suffix}", out.stdout));
                    }
                    if !out.stderr.is_empty() {
                        let suffix = if out.stderr_truncated {
                            "\n...[stderr truncated]"
                        } else {
                            ""
                        };
                        sections.push(format!("stderr:\n{}{suffix}", out.stderr));
                    }

                    let body = sections.join("\n");
                    let output = if out.exit_code == 0 {
                        ToolExecutionOutput::text(body)
                    } else {
                        ToolExecutionOutput::error(body)
                    };
                    Ok(output
                        .with_audit_summary(format!(
                            "run_command program={} exit_code={} stdout_truncated={} stderr_truncated={}",
                            proc_spec.program,
                            out.exit_code,
                            out.stdout_truncated,
                            out.stderr_truncated
                        ))
                        .with_metadata(json!({
                            "exit_code": out.exit_code,
                            "stdout_truncated": out.stdout_truncated,
                            "stderr_truncated": out.stderr_truncated,
                        })))
                }
                Err(ProcessRunError::Timeout) => {
                    Err(ToolError::Capability(CapabilityError::Timeout))
                }
                Err(ProcessRunError::Cancelled) => Err(ToolError::Cancelled),
                Err(ProcessRunError::Capability(err)) => Err(ToolError::Capability(err)),
            }
        })
    }
}
