use std::ffi::OsStr;
use std::ffi::OsString;
use std::fmt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_tools::CapabilityError;
use hameo_tools::ProcessSpec;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;

use crate::config::RedactedSecrets;

/// Bounded captured output from an asynchronous subprocess run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AsyncProcessOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

/// Failure modes surfaced by [`AsyncProcessExecutor`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessRunError {
    Timeout,
    Cancelled,
    Capability(CapabilityError),
}

/// Environment-agnostic async subprocess seam, allowing future replacement with OS sandboxes.
pub trait AsyncProcessExecutor: Send + Sync {
    /// Executes `spec` asynchronously while respecting `cancel`, timeout, and output bounds.
    fn run_async<'a>(
        &'a self,
        spec: &'a ProcessSpec,
        cancel: &'a CancellationToken,
        max_output_bytes: usize,
    ) -> BoxFuture<'a, Result<AsyncProcessOutput, ProcessRunError>>;
}

/// Host subprocess runner executing resolved [`ProcessSpec`] commands with timeout,
/// cancellation kills, bounded pipes, and credential environment scrubbing.
#[derive(Clone, Default)]
pub struct LocalProcessRunner {
    workspace_root: Option<PathBuf>,
    scrubbed_secrets: RedactedSecrets,
}

impl fmt::Debug for LocalProcessRunner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalProcessRunner")
            .field("workspace_root", &self.workspace_root)
            .field("scrubbed_secrets", &self.scrubbed_secrets)
            .finish()
    }
}

impl LocalProcessRunner {
    /// Creates an unconfined default process runner (with credential env scrubbing).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a process runner confined to `workspace_root` with extra secret values scrubbed.
    #[must_use]
    pub fn with_workspace(workspace_root: PathBuf, scrubbed_secrets: RedactedSecrets) -> Self {
        Self {
            workspace_root: Some(workspace_root),
            scrubbed_secrets,
        }
    }
}

pub(crate) fn validate_process_spec(spec: &ProcessSpec) -> Result<(), CapabilityError> {
    if spec.program.trim().is_empty() {
        return Err(CapabilityError::ExecutionFailed(
            "process program must not be empty".to_owned(),
        ));
    }
    if spec.timeout_ms == 0 {
        return Err(CapabilityError::ExecutionFailed(
            "process timeout_ms must be greater than zero".to_owned(),
        ));
    }
    Ok(())
}

pub(crate) fn resolve_confined_cwd(
    workspace_root: Option<&Path>,
    requested: Option<&str>,
) -> Result<Option<PathBuf>, CapabilityError> {
    let Some(root) = workspace_root else {
        return Ok(requested.map(PathBuf::from));
    };

    let Some(raw) = requested
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != ".")
    else {
        return Ok(Some(root.to_path_buf()));
    };

    for component in Path::new(raw).components() {
        if matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(CapabilityError::PermissionDenied(format!(
                "process cwd `{raw}` escapes workspace root"
            )));
        }
    }

    let candidate = root.join(raw);
    let canonical = std::fs::canonicalize(&candidate).map_err(|err| {
        CapabilityError::InvalidPath(format!("invalid process cwd `{raw}`: {err}"))
    })?;
    if !canonical.starts_with(root) {
        return Err(CapabilityError::PermissionDenied(format!(
            "resolved process cwd `{}` escapes workspace root",
            canonical.display()
        )));
    }
    if !canonical.is_dir() {
        return Err(CapabilityError::InvalidPath(format!(
            "process cwd `{raw}` is not a directory"
        )));
    }
    Ok(Some(canonical))
}

/// Collects parent process environment variables after stripping credential-like keys and
/// configured secret substrings.
#[must_use]
pub fn scrub_process_env(scrubbed_secrets: &RedactedSecrets) -> Vec<(OsString, OsString)> {
    collect_scrubbed_env(scrubbed_secrets)
}

pub(crate) fn collect_scrubbed_env(
    scrubbed_secrets: &RedactedSecrets,
) -> Vec<(OsString, OsString)> {
    std::env::vars_os()
        .filter(|(k, v)| !is_sensitive_env(k, v, scrubbed_secrets))
        .collect()
}

fn is_sensitive_env(key: &OsStr, val: &OsStr, scrubbed_secrets: &RedactedSecrets) -> bool {
    let upper = key.to_string_lossy().to_ascii_uppercase();
    if upper.contains("API_KEY")
        || upper.contains("SECRET")
        || upper.contains("TOKEN")
        || upper.contains("PASSWORD")
        || upper.contains("PRIVATE_KEY")
        || upper.contains("CREDENTIAL")
    {
        return true;
    }
    let val_str = val.to_string_lossy();
    scrubbed_secrets
        .as_slices()
        .iter()
        .any(|secret| !secret.is_empty() && val_str.contains(secret.as_str()))
}

fn map_execution_spawn_err(program: &OsStr, err: std::io::Error) -> CapabilityError {
    CapabilityError::ExecutionFailed(format!(
        "failed to spawn `{}`: {err}",
        program.to_string_lossy()
    ))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_prepared_command(
    program: &OsStr,
    args: &[OsString],
    cwd: Option<&Path>,
    env: Vec<(OsString, OsString)>,
    timeout_ms: u64,
    cancel: &CancellationToken,
    max_output_bytes: usize,
    map_spawn_err: fn(&OsStr, std::io::Error) -> CapabilityError,
) -> Result<AsyncProcessOutput, ProcessRunError> {
    if cancel.is_cancelled() {
        return Err(ProcessRunError::Cancelled);
    }

    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }

    let mut child = cmd
        .spawn()
        .map_err(|err| ProcessRunError::Capability(map_spawn_err(program, err)))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_handle = tokio::spawn(async move {
        match stdout_pipe {
            Some(pipe) => read_bounded_and_drain(pipe, max_output_bytes).await,
            None => (String::new(), false),
        }
    });
    let stderr_handle = tokio::spawn(async move {
        match stderr_pipe {
            Some(pipe) => read_bounded_and_drain(pipe, max_output_bytes).await,
            None => (String::new(), false),
        }
    });

    let timeout = Duration::from_millis(timeout_ms);
    let wait_res = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            stdout_handle.abort();
            stderr_handle.abort();
            return Err(ProcessRunError::Cancelled);
        }
        () = tokio::time::sleep(timeout) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            stdout_handle.abort();
            stderr_handle.abort();
            return Err(ProcessRunError::Timeout);
        }
        status = child.wait() => status,
    };

    let status = wait_res.map_err(|err| {
        stdout_handle.abort();
        stderr_handle.abort();
        ProcessRunError::Capability(CapabilityError::ExecutionFailed(format!(
            "failed waiting for `{}`: {err}",
            program.to_string_lossy()
        )))
    })?;

    let (stdout, stdout_truncated) = stdout_handle.await.unwrap_or_default();
    let (stderr, stderr_truncated) = stderr_handle.await.unwrap_or_default();

    Ok(AsyncProcessOutput {
        exit_code: status.code().unwrap_or(-1),
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
    })
}

impl AsyncProcessExecutor for LocalProcessRunner {
    fn run_async<'a>(
        &'a self,
        spec: &'a ProcessSpec,
        cancel: &'a CancellationToken,
        max_output_bytes: usize,
    ) -> BoxFuture<'a, Result<AsyncProcessOutput, ProcessRunError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(ProcessRunError::Cancelled);
            }
            validate_process_spec(spec).map_err(ProcessRunError::Capability)?;
            let cwd = resolve_confined_cwd(self.workspace_root.as_deref(), spec.cwd.as_deref())
                .map_err(ProcessRunError::Capability)?;
            let env = collect_scrubbed_env(&self.scrubbed_secrets);
            let args: Vec<OsString> = spec.args.iter().map(OsString::from).collect();

            execute_prepared_command(
                OsStr::new(&spec.program),
                &args,
                cwd.as_deref(),
                env,
                spec.timeout_ms,
                cancel,
                max_output_bytes,
                map_execution_spawn_err,
            )
            .await
        })
    }
}

async fn read_bounded_and_drain<R: AsyncRead + Unpin>(
    mut reader: R,
    max_bytes: usize,
) -> (String, bool) {
    let mut buf = Vec::new();
    let mut truncated = false;
    let mut scratch = [0u8; 4096];

    loop {
        match reader.read(&mut scratch).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if buf.len() < max_bytes {
                    let remaining = max_bytes - buf.len();
                    let take = remaining.min(n);
                    buf.extend_from_slice(&scratch[..take]);
                    if n > remaining {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
        }
    }

    (String::from_utf8_lossy(&buf).into_owned(), truncated)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use hameo_protocol::CancellationToken;
    use hameo_protocol::SessionId;
    use hameo_tools::CapabilityError;
    use hameo_tools::ProcessSpec;

    use super::AsyncProcessExecutor;
    use super::LocalProcessRunner;
    use super::ProcessRunError;
    use crate::config::RedactedSecrets;

    #[tokio::test]
    async fn rejects_blank_program_and_zero_timeout() {
        let runner = LocalProcessRunner::new();
        let blank_err = runner
            .run_async(
                &ProcessSpec {
                    program: String::new(),
                    args: Vec::new(),
                    cwd: None,
                    timeout_ms: 1000,
                },
                &CancellationToken::new(),
                4096,
            )
            .await;
        assert!(matches!(
            blank_err,
            Err(ProcessRunError::Capability(
                CapabilityError::ExecutionFailed(_)
            ))
        ));

        let timeout_err = runner
            .run_async(
                &ProcessSpec {
                    program: "echo".to_owned(),
                    args: vec!["hi".to_owned()],
                    cwd: None,
                    timeout_ms: 0,
                },
                &CancellationToken::new(),
                4096,
            )
            .await;
        assert!(matches!(
            timeout_err,
            Err(ProcessRunError::Capability(
                CapabilityError::ExecutionFailed(_)
            ))
        ));
    }

    #[tokio::test]
    async fn async_runner_enforces_timeout_cancel_bounds_and_env_scrubbing() {
        let root = std::env::temp_dir().join(format!("hameo-proc-{}", SessionId::generate()));
        std::fs::create_dir_all(&root).expect("create root");
        let canonical_root = std::fs::canonicalize(&root).expect("canonical root");
        let runner = LocalProcessRunner::with_workspace(
            canonical_root,
            RedactedSecrets::from_raw(["secret-token-value-123".to_owned()]),
        );

        // Normal stdout + output cap truncation without pipe deadlock.
        let out = runner
            .run_async(
                &ProcessSpec {
                    program: "sh".to_owned(),
                    args: vec![
                        "-c".to_owned(),
                        "printf '0123456789abcdefghijklmnopqrstuvwxyz'".to_owned(),
                    ],
                    cwd: None,
                    timeout_ms: 2000,
                },
                &CancellationToken::new(),
                10,
            )
            .await
            .expect("bounded stdout");
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout, "0123456789");
        assert!(out.stdout_truncated);

        // Sensitive env vars are stripped before spawning.
        let env_out = runner
            .run_async(
                &ProcessSpec {
                    program: "sh".to_owned(),
                    args: vec![
                        "-c".to_owned(),
                        "printf '%s|%s' \"${OPENAI_API_KEY:-missing}\" \"${PATH:+present}\""
                            .to_owned(),
                    ],
                    cwd: None,
                    timeout_ms: 2000,
                },
                &CancellationToken::new(),
                4096,
            )
            .await
            .expect("env check");
        assert!(env_out.stdout.starts_with("missing|"));

        // Timeout kills long-running child.
        let err = runner
            .run_async(
                &ProcessSpec {
                    program: "sleep".to_owned(),
                    args: vec!["5".to_owned()],
                    cwd: None,
                    timeout_ms: 50,
                },
                &CancellationToken::new(),
                4096,
            )
            .await
            .expect_err("must timeout");
        assert_eq!(err, ProcessRunError::Timeout);

        // Cancellation kills child promptly.
        let token = CancellationToken::new();
        let canceller = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            canceller.cancel();
        });
        let cancel_err = runner
            .run_async(
                &ProcessSpec {
                    program: "sleep".to_owned(),
                    args: vec!["5".to_owned()],
                    cwd: None,
                    timeout_ms: 5000,
                },
                &token,
                4096,
            )
            .await
            .expect_err("must cancel");
        assert_eq!(cancel_err, ProcessRunError::Cancelled);

        let _ = std::fs::remove_dir_all(&root);
    }
}
