//! Child `hameo-server` process spawning, stderr log routing, and zero-orphan shutdown.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;

use tokio::io::AsyncReadExt as _;
use tokio::io::AsyncWriteExt as _;
use tokio::process::Child;
use tokio::process::ChildStderr;
use tokio::process::ChildStdin;
use tokio::process::ChildStdout;
use tokio::process::Command;
use tokio::task::JoinHandle;

use crate::cli::ServerLaunchSpec;
use crate::discovery::ResolvedServerBinary;
use crate::error::CliError;

/// Time granted to `hameo-server` to exit cleanly after `stdin` reaches EOF (Gate P9).
pub const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(5_500);

/// Additional grace window after sending `SIGTERM` before escalating to `SIGKILL`.
pub const SIGTERM_GRACE_TIMEOUT: Duration = Duration::from_secs(1);

/// Maximum number of recent bytes retained from `hameo-server` `stderr` for diagnostics.
pub const STDERR_TAIL_LIMIT_BYTES: usize = 4096;

/// Prefix printed by `hameo-server` when exiting with status code `2` due to invalid config.
pub const SERVER_CONFIG_ERROR_PREFIX: &str = "hameo-server configuration error:";

const STDERR_DRAIN_JOIN_TIMEOUT: Duration = Duration::from_millis(250);

/// Resolves the target log file path for child `hameo-server` `stderr` output.
#[must_use]
pub fn resolve_server_log_path_with<F>(
    explicit_log_file: Option<&Path>,
    pid: u32,
    env_lookup: &F,
    temp_dir: &Path,
) -> PathBuf
where
    F: Fn(&str) -> Option<OsString>,
{
    if let Some(path) = explicit_log_file {
        return path.to_path_buf();
    }

    let filename = format!("hameo-server-{pid}.log");
    if let Some(xdg) = env_lookup("XDG_STATE_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg)
            .join("hameo")
            .join("logs")
            .join(&filename);
    }

    if let Some(home) = env_lookup("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home)
            .join(".hameo")
            .join("logs")
            .join(&filename);
    }

    temp_dir.join("hameo-logs").join(filename)
}

/// Active child `hameo-server` process alongside its separated stdio handles.
pub struct SpawnedServer {
    pub process: ServerProcess,
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
}

/// Managed `hameo-server` child process isolated in its own process group.
pub struct ServerProcess {
    child: Child,
    pid: Option<u32>,
    binary_path: PathBuf,
    log_path: Option<PathBuf>,
    stderr_tail: Arc<Mutex<VecDeque<u8>>>,
    stderr_task: Option<JoinHandle<()>>,
    exited: bool,
    exit_status: Option<ExitStatus>,
}

impl ServerProcess {
    /// Spawns `hameo-server` in an isolated Unix process group (`process_group(0)`),
    /// wiring `stderr` to a log file and/or CLI `stderr` (never `stdout`).
    ///
    /// # Errors
    /// Returns [`CliError::InvalidConfig`] when an explicit `--log-file` cannot be opened,
    /// or [`CliError::ServerSpawnFailed`] when spawning the child executable fails.
    pub fn spawn(
        binary: &ResolvedServerBinary,
        spec: &ServerLaunchSpec,
    ) -> Result<SpawnedServer, CliError> {
        // Validate explicit `--log-file` before spawning so we never leave an unattached child.
        let explicit_log_file = if let Some(path) = &spec.log_file {
            Some(open_log_file(path).map_err(|err| CliError::InvalidConfig {
                field: "log_file".to_owned(),
                reason: format!("unable to open server log file: {err}"),
            })?)
        } else {
            None
        };

        let mut cmd = Command::new(&binary.path);
        cmd.args(spec.to_server_args())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        #[cfg(unix)]
        {
            // Keep `hameo-server` out of the foreground terminal process group so Ctrl-C
            // reaches `hameo` first and gets forwarded cleanly as `turn/interrupt`.
            cmd.process_group(0);
        }

        let mut child = cmd.spawn().map_err(|err| CliError::ServerSpawnFailed {
            path: binary.path.clone(),
            reason: err.to_string(),
        })?;

        let pid = child.id();
        let (log_path, log_file) = match explicit_log_file {
            Some(file) => (spec.log_file.clone(), Some(file)),
            None if !spec.verbose => open_auto_log_file(pid.unwrap_or(0)),
            None => (None, None),
        };

        let Some(stdin) = child.stdin.take() else {
            return Err(CliError::ServerSpawnFailed {
                path: binary.path.clone(),
                reason: "child stdin handle was not piped".to_owned(),
            });
        };
        let Some(stdout) = child.stdout.take() else {
            return Err(CliError::ServerSpawnFailed {
                path: binary.path.clone(),
                reason: "child stdout handle was not piped".to_owned(),
            });
        };
        let Some(stderr) = child.stderr.take() else {
            return Err(CliError::ServerSpawnFailed {
                path: binary.path.clone(),
                reason: "child stderr handle was not piped".to_owned(),
            });
        };

        let stderr_tail = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL_LIMIT_BYTES)));
        let stderr_task = tokio::spawn(drain_server_stderr(
            stderr,
            Arc::clone(&stderr_tail),
            log_file,
            spec.verbose,
        ));

        Ok(SpawnedServer {
            process: Self {
                child,
                pid,
                binary_path: binary.path.clone(),
                log_path,
                stderr_tail,
                stderr_task: Some(stderr_task),
                exited: false,
                exit_status: None,
            },
            stdin,
            stdout,
        })
    }

    /// Returns the OS process ID of the spawned server, if available.
    #[must_use]
    pub const fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Returns the resolved executable path used to spawn the server.
    #[must_use]
    pub fn binary_path(&self) -> &Path {
        &self.binary_path
    }

    /// Returns the log file path capturing `hameo-server` `stderr`, if enabled.
    #[must_use]
    pub fn log_path(&self) -> Option<&Path> {
        self.log_path.as_deref()
    }

    /// Returns a lossy UTF-8 snapshot of the bounded `stderr` diagnostic tail.
    #[must_use]
    pub fn stderr_tail(&self) -> String {
        let guard = self
            .stderr_tail
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let bytes: Vec<u8> = guard.iter().copied().collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Waits for `hameo-server` to shut down gracefully after its `stdin` was closed,
    /// escalating to `SIGTERM` and `SIGKILL` against the child process group if needed.
    ///
    /// # Errors
    /// Returns [`CliError::Io`] if waiting on the child process fails unexpectedly.
    pub async fn shutdown(&mut self) -> Result<Option<ExitStatus>, CliError> {
        self.shutdown_with_timeouts(GRACEFUL_SHUTDOWN_TIMEOUT, SIGTERM_GRACE_TIMEOUT)
            .await
    }

    pub(crate) async fn shutdown_with_timeouts(
        &mut self,
        graceful: Duration,
        sigterm: Duration,
    ) -> Result<Option<ExitStatus>, CliError> {
        if self.exited {
            return Ok(self.exit_status);
        }

        let wait_result = match tokio::time::timeout(graceful, self.child.wait()).await {
            Ok(res) => res,
            Err(_) => {
                self.signal_process_group_term();
                match tokio::time::timeout(sigterm, self.child.wait()).await {
                    Ok(res) => res,
                    Err(_) => {
                        self.signal_process_group_kill();
                        let _ = self.child.start_kill();
                        self.child.wait().await
                    }
                }
            }
        };

        self.exited = true;
        if let Some(mut handle) = self.stderr_task.take() {
            tokio::select! {
                _ = &mut handle => {}
                _ = tokio::time::sleep(STDERR_DRAIN_JOIN_TIMEOUT) => {
                    handle.abort();
                }
            }
        }

        let status = wait_result?;
        self.exit_status = Some(status);
        Ok(Some(status))
    }

    /// Classifies an early server failure during startup/handshake into either exit code `2`
    /// (`ServerConfigError`) or exit code `6` (`HandshakeFailed`).
    #[must_use]
    pub fn classify_startup_failure(
        &self,
        status: Option<ExitStatus>,
        fallback_reason: String,
    ) -> CliError {
        let tail = self.stderr_tail();
        let trimmed_tail = tail.trim();
        if status.and_then(|s| s.code()) == Some(2)
            && trimmed_tail.contains(SERVER_CONFIG_ERROR_PREFIX)
        {
            let detail =
                extract_config_error_line(trimmed_tail).unwrap_or_else(|| trimmed_tail.to_owned());
            return CliError::ServerConfigError { detail };
        }

        let mut reason = fallback_reason;
        if let Some(exit) = status {
            reason = format!("{reason} (server exited with {exit})");
        }
        if !trimmed_tail.is_empty() {
            reason = format!("{reason}; server stderr: {trimmed_tail}");
        } else if let Some(path) = &self.log_path {
            reason = format!("{reason}; see log {}", path.display());
        }
        CliError::HandshakeFailed { reason }
    }

    fn signal_process_group_term(&self) {
        #[cfg(unix)]
        if let Some(raw_pgid) = self.pid.and_then(|id| i32::try_from(id).ok()) {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(raw_pgid),
                nix::sys::signal::Signal::SIGTERM,
            );
        }
    }

    fn signal_process_group_kill(&self) {
        #[cfg(unix)]
        if let Some(raw_pgid) = self.pid.and_then(|id| i32::try_from(id).ok()) {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(raw_pgid),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        if !self.exited {
            self.signal_process_group_kill();
            let _ = self.child.start_kill();
        }
        if let Some(handle) = self.stderr_task.take() {
            handle.abort();
        }
    }
}

fn open_log_file(path: &Path) -> std::io::Result<File> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    OpenOptions::new().create(true).append(true).open(path)
}

fn open_auto_log_file(pid: u32) -> (Option<PathBuf>, Option<File>) {
    let temp = std::env::temp_dir();
    let preferred = resolve_server_log_path_with(None, pid, &|k| std::env::var_os(k), &temp);
    if let Ok(file) = open_log_file(&preferred) {
        return (Some(preferred), Some(file));
    }

    let fallback = resolve_server_log_path_with(None, pid, &|_| None, &temp);
    if fallback != preferred
        && let Ok(file) = open_log_file(&fallback)
    {
        return (Some(fallback), Some(file));
    }

    (None, None)
}

async fn drain_server_stderr(
    mut stderr: ChildStderr,
    tail: Arc<Mutex<VecDeque<u8>>>,
    mut log_file: Option<File>,
    verbose: bool,
) {
    let mut cli_stderr = verbose.then(tokio::io::stderr);
    let mut buf = [0_u8; 4096];

    loop {
        match stderr.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let chunk = &buf[..n];
                append_tail(&tail, chunk);
                if let Some(file) = log_file.as_mut() {
                    let _ = file.write_all(chunk);
                    let _ = file.flush();
                }
                if let Some(out) = cli_stderr.as_mut() {
                    let _ = out.write_all(chunk).await;
                    let _ = out.flush().await;
                }
            }
        }
    }
}

fn append_tail(tail: &Arc<Mutex<VecDeque<u8>>>, chunk: &[u8]) {
    let mut guard = tail.lock().unwrap_or_else(PoisonError::into_inner);
    if chunk.len() >= STDERR_TAIL_LIMIT_BYTES {
        guard.clear();
        let start = chunk.len() - STDERR_TAIL_LIMIT_BYTES;
        guard.extend(chunk[start..].iter().copied());
        return;
    }
    let total = guard.len().saturating_add(chunk.len());
    if total > STDERR_TAIL_LIMIT_BYTES {
        let excess = total - STDERR_TAIL_LIMIT_BYTES;
        for _ in 0..excess {
            let _ = guard.pop_front();
        }
    }
    guard.extend(chunk.iter().copied());
}

fn extract_config_error_line(tail: &str) -> Option<String> {
    tail.lines()
        .find_map(|line| {
            line.split_once(SERVER_CONFIG_ERROR_PREFIX)
                .map(|(_, msg)| msg.trim().to_owned())
        })
        .filter(|msg| !msg.is_empty())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::path::Path;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::time::Duration;

    use super::STDERR_TAIL_LIMIT_BYTES;
    use super::ServerProcess;
    use super::append_tail;
    use super::resolve_server_log_path_with;
    use crate::cli::ServerLaunchSpec;
    use crate::discovery::DiscoverySource;
    use crate::discovery::ResolvedServerBinary;
    use crate::error::CliExitCode;

    #[test]
    fn resolves_server_log_path_priority() {
        let mut env = BTreeMap::new();
        env.insert("XDG_STATE_HOME", OsString::from("/xdg"));
        env.insert("HOME", OsString::from("/home/u"));
        let temp = Path::new("/tmp/t");

        assert_eq!(
            resolve_server_log_path_with(
                Some(Path::new("/custom/my.log")),
                42,
                &|k| env.get(k).cloned(),
                temp,
            ),
            PathBuf::from("/custom/my.log")
        );
        assert_eq!(
            resolve_server_log_path_with(None, 42, &|k| env.get(k).cloned(), temp),
            PathBuf::from("/xdg/hameo/logs/hameo-server-42.log")
        );

        env.remove("XDG_STATE_HOME");
        assert_eq!(
            resolve_server_log_path_with(None, 42, &|k| env.get(k).cloned(), temp),
            PathBuf::from("/home/u/.hameo/logs/hameo-server-42.log")
        );

        env.remove("HOME");
        assert_eq!(
            resolve_server_log_path_with(None, 42, &|k| env.get(k).cloned(), temp),
            PathBuf::from("/tmp/t/hameo-logs/hameo-server-42.log")
        );
    }

    #[test]
    fn append_tail_bounds_buffer_to_limit() {
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let first = vec![b'a'; STDERR_TAIL_LIMIT_BYTES];
        append_tail(&tail, &first);
        append_tail(&tail, b"xyz");

        let guard = tail.lock().expect("lock tail");
        assert_eq!(guard.len(), STDERR_TAIL_LIMIT_BYTES);
        let collected: Vec<u8> = guard.iter().copied().collect();
        assert!(collected.ends_with(b"xyz"));
        assert_eq!(collected[0], b'a');
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn graceful_eof_shutdown_and_timeout_escalation_leave_no_process() {
        // 1. Graceful stdin EOF exit returns exit code 0 cleanly.
        let cat_bin = ResolvedServerBinary {
            path: PathBuf::from("/bin/cat"),
            source: DiscoverySource::CliFlag,
        };
        let spec = ServerLaunchSpec {
            verbose: true,
            ..ServerLaunchSpec::default()
        };
        let mut spawned = ServerProcess::spawn(&cat_bin, &spec).expect("spawn cat");
        drop(spawned.stdin);
        let status = spawned
            .process
            .shutdown_with_timeouts(Duration::from_secs(2), Duration::from_millis(200))
            .await
            .expect("shutdown cat")
            .expect("cat status");
        assert!(status.success());

        // 2. Unresponsive child that ignores SIGTERM/EOF is escalated and reaped.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let script = std::env::temp_dir().join(format!(
            "hameo-cli-proc-test-{}-{nanos}.sh",
            std::process::id()
        ));
        std::fs::write(
            &script,
            "#!/bin/sh\ntrap '' TERM\necho 'hameo-server configuration error: missing config' >&2\nsleep 30\n",
        )
        .expect("write script");
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("chmod script");
        }

        let script_bin = ResolvedServerBinary {
            path: script.clone(),
            source: DiscoverySource::CliFlag,
        };
        let mut spawned2 = ServerProcess::spawn(
            &script_bin,
            &ServerLaunchSpec {
                verbose: true,
                ..ServerLaunchSpec::default()
            },
        )
        .expect("spawn script");
        let pid =
            i32::try_from(spawned2.process.pid().expect("pid present")).expect("pid fits i32");

        // Wait deterministically for the helper script to emit its stderr line.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !spawned2
            .process
            .stderr_tail()
            .contains("hameo-server configuration error:")
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for script stderr; got: {:?}",
                spawned2.process.stderr_tail()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        drop(spawned2.stdin);
        let escalated = spawned2
            .process
            .shutdown_with_timeouts(Duration::from_millis(50), Duration::from_millis(50))
            .await
            .expect("escalated shutdown");
        assert!(escalated.is_some());
        let _ = std::fs::remove_file(&script);

        // Verify process group no longer exists.
        let alive = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None);
        assert!(alive.is_err(), "reaped child should no longer exist");

        // Verify classify_startup_failure distinguishes config exit 2 vs handshake error 6.
        let fake_exit2 = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 2"])
            .status()
            .expect("exit 2");
        let cfg_err = spawned2
            .process
            .classify_startup_failure(Some(fake_exit2), "disconnected".to_owned());
        assert_eq!(cfg_err.exit_code(), CliExitCode::UsageOrConfig);

        let fake_exit1 = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 1"])
            .status()
            .expect("exit 1");
        let conn_err = spawned2
            .process
            .classify_startup_failure(Some(fake_exit1), "disconnected".to_owned());
        assert_eq!(conn_err.exit_code(), CliExitCode::ServerConnection);
    }
}
