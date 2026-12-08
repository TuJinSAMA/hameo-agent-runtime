use std::collections::HashMap;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fmt;
use std::io::Read as _;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::Duration;
use std::time::Instant;

use hameo_protocol::CancellationToken;
use hameo_protocol::SessionId;
use hameo_tools::CapabilityError;
use portable_pty::ChildKiller;
use portable_pty::CommandBuilder;
use portable_pty::MasterPty;
use portable_pty::PtySize;
use portable_pty::native_pty_system;
use serde::Deserialize;
use serde::Serialize;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

use crate::config::RedactedSecrets;
use crate::os_sandbox::OsSandboxSpec;
use crate::process::collect_scrubbed_env;
use crate::process::resolve_confined_cwd;

const DEFAULT_PTY_COLS: u16 = 120;
const DEFAULT_PTY_ROWS: u16 = 40;
const STDIN_CHANNEL_CAPACITY: usize = 64;

/// Unique identifier for a long-lived background or PTY process session.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ManagedProcessId(String);

impl ManagedProcessId {
    /// Validates and wraps a non-empty managed process identifier.
    ///
    /// # Errors
    /// Returns [`CapabilityError::ExecutionFailed`] if `raw` is empty or whitespace-only.
    pub fn new(raw: impl Into<String>) -> Result<Self, CapabilityError> {
        let value = raw.into();
        if value.trim().is_empty() {
            return Err(CapabilityError::ExecutionFailed(
                "process_id must not be blank".to_owned(),
            ));
        }
        Ok(Self(value))
    }

    /// Generates a new unique managed process identifier.
    #[must_use]
    pub fn generate() -> Self {
        Self(format!("proc-{}", SessionId::generate()))
    }

    /// Returns the underlying identifier string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ManagedProcessId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Launch mode for a managed background process.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ProcessLaunchMode {
    Pipe,
    Pty { cols: u16, rows: u16 },
}

/// Lifecycle state of a managed background process.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ManagedProcessStatus {
    Running,
    Exited {
        exit_code: i32,
    },
    Terminated {
        exit_code: Option<i32>,
        reason: String,
    },
}

impl ManagedProcessStatus {
    /// Returns `true` while the child process is still active.
    #[must_use]
    pub const fn is_running(&self) -> bool {
        matches!(self, Self::Running)
    }
}

/// Captured chunk read from a managed process's output rings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedProcessReadOutput {
    pub process_id: ManagedProcessId,
    pub mode: ProcessLaunchMode,
    pub status: ManagedProcessStatus,
    pub stdout: String,
    pub stderr: String,
    pub dropped_stdout_bytes: u64,
    pub dropped_stderr_bytes: u64,
    pub remaining_unread_bytes: usize,
}

/// Summary descriptor returned by [`LocalProcessSessionManager::list_processes`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedProcessInfo {
    pub process_id: ManagedProcessId,
    pub program: String,
    pub args: Vec<String>,
    pub mode: ProcessLaunchMode,
    pub status: ManagedProcessStatus,
    pub unread_bytes: usize,
    pub total_output_bytes: u64,
    pub uptime_ms: u64,
}

#[derive(Debug)]
struct ByteRingBuffer {
    buf: VecDeque<u8>,
    capacity: usize,
    total_written: u64,
    read_cursor: u64,
}

impl ByteRingBuffer {
    fn new(capacity: usize) -> Self {
        Self {
            buf: VecDeque::with_capacity(capacity.min(64 * 1024)),
            capacity: capacity.max(1),
            total_written: 0,
            read_cursor: 0,
        }
    }

    fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if data.len() >= self.capacity {
            self.buf.clear();
            let tail = &data[data.len() - self.capacity..];
            self.buf.extend(tail.iter().copied());
        } else {
            let overflow = (self.buf.len() + data.len()).saturating_sub(self.capacity);
            for _ in 0..overflow {
                let _ = self.buf.pop_front();
            }
            self.buf.extend(data.iter().copied());
        }
        let added = u64::try_from(data.len()).unwrap_or(u64::MAX);
        self.total_written = self.total_written.saturating_add(added);
    }

    fn oldest_available(&self) -> u64 {
        let len_u64 = u64::try_from(self.buf.len()).unwrap_or(u64::MAX);
        self.total_written.saturating_sub(len_u64)
    }

    fn unread_bytes(&self) -> usize {
        let unread_u64 = self.total_written.saturating_sub(self.read_cursor);
        usize::try_from(unread_u64)
            .unwrap_or(usize::MAX)
            .min(self.buf.len())
    }

    fn drain_unread(&mut self, max_bytes: usize) -> (Vec<u8>, u64, usize) {
        let oldest = self.oldest_available();
        let dropped = oldest.saturating_sub(self.read_cursor);
        let effective_cursor = self.read_cursor.max(oldest);
        let offset = usize::try_from(effective_cursor.saturating_sub(oldest)).unwrap_or(0);
        let avail = self.buf.len().saturating_sub(offset);
        let take = avail.min(max_bytes);
        let out: Vec<u8> = self.buf.iter().skip(offset).take(take).copied().collect();
        let taken_u64 = u64::try_from(take).unwrap_or(u64::MAX);
        self.read_cursor = effective_cursor.saturating_add(taken_u64);
        let remaining = avail.saturating_sub(take);
        (out, dropped, remaining)
    }
}

struct ProcessState {
    status: ManagedProcessStatus,
    stdout: ByteRingBuffer,
    stderr: ByteRingBuffer,
}

impl ProcessState {
    fn new(buffer_bytes: usize) -> Self {
        Self {
            status: ManagedProcessStatus::Running,
            stdout: ByteRingBuffer::new(buffer_bytes),
            stderr: ByteRingBuffer::new(buffer_bytes),
        }
    }

    fn has_unread(&self) -> bool {
        self.stdout.unread_bytes() > 0 || self.stderr.unread_bytes() > 0
    }

    fn total_unread(&self) -> usize {
        self.stdout
            .unread_bytes()
            .saturating_add(self.stderr.unread_bytes())
    }

    fn total_written(&self) -> u64 {
        self.stdout
            .total_written
            .saturating_add(self.stderr.total_written)
    }
}

struct PipeStopRequest {
    grace_ms: u64,
    reason: String,
    done_tx: oneshot::Sender<()>,
}

enum ProcessControl {
    Pipe {
        pgid: Option<i32>,
        stdin_tx: StdMutex<Option<mpsc::Sender<Vec<u8>>>>,
        stop_tx: StdMutex<Option<oneshot::Sender<PipeStopRequest>>>,
    },
    Pty {
        write_tx: StdMutex<Option<mpsc::Sender<Vec<u8>>>>,
        killer: StdMutex<Option<Box<dyn ChildKiller + Send + Sync>>>,
    },
}

struct ManagedProcessEntry {
    process_id: ManagedProcessId,
    owner_session_id: SessionId,
    program: String,
    args: Vec<String>,
    mode: ProcessLaunchMode,
    started_at: Instant,
    state: StdMutex<ProcessState>,
    notify: Arc<Notify>,
    control: ProcessControl,
}

impl ManagedProcessEntry {
    fn close_input_channel(&self) {
        match &self.control {
            ProcessControl::Pipe { stdin_tx, .. } => {
                if let Ok(mut guard) = stdin_tx.lock() {
                    *guard = None;
                }
            }
            ProcessControl::Pty { write_tx, .. } => {
                if let Ok(mut guard) = write_tx.lock() {
                    *guard = None;
                }
            }
        }
    }

    fn force_kill_sync(&self) {
        self.close_input_channel();
        match &self.control {
            ProcessControl::Pipe { pgid, stop_tx, .. } => {
                #[cfg(unix)]
                if let Some(raw_pgid) = *pgid {
                    let _ = nix::sys::signal::killpg(
                        nix::unistd::Pid::from_raw(raw_pgid),
                        nix::sys::signal::Signal::SIGKILL,
                    );
                }
                #[cfg(not(unix))]
                let _ = pgid;
                if let Ok(mut guard) = stop_tx.lock()
                    && let Some(tx) = guard.take()
                {
                    let (done_tx, _done_rx) = oneshot::channel();
                    let _ = tx.send(PipeStopRequest {
                        grace_ms: 0,
                        reason: "manager dropped".to_owned(),
                        done_tx,
                    });
                }
            }
            ProcessControl::Pty { killer, .. } => {
                if let Ok(mut guard) = killer.lock()
                    && let Some(mut k) = guard.take()
                {
                    let _ = k.kill();
                }
            }
        }
    }
}

/// Manages per-session background (`Pipe`) and interactive pseudo-terminal (`Pty`) child processes.
pub struct LocalProcessSessionManager {
    workspace_root: PathBuf,
    scrubbed_secrets: RedactedSecrets,
    os_sandbox: Option<OsSandboxSpec>,
    max_managed_processes: usize,
    buffer_bytes: usize,
    max_lifetime_ms: u64,
    entries: StdMutex<HashMap<ManagedProcessId, Arc<ManagedProcessEntry>>>,
}

impl fmt::Debug for LocalProcessSessionManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalProcessSessionManager")
            .field("workspace_root", &self.workspace_root)
            .field("max_managed_processes", &self.max_managed_processes)
            .field("buffer_bytes", &self.buffer_bytes)
            .field("max_lifetime_ms", &self.max_lifetime_ms)
            .field("os_sandbox", &self.os_sandbox.is_some())
            .finish_non_exhaustive()
    }
}

impl Drop for LocalProcessSessionManager {
    fn drop(&mut self) {
        if let Ok(guard) = self.entries.lock() {
            for entry in guard.values() {
                entry.force_kill_sync();
            }
        }
    }
}

impl LocalProcessSessionManager {
    /// Creates a process session manager confined to `workspace_root`.
    #[must_use]
    pub fn new(
        workspace_root: PathBuf,
        scrubbed_secrets: RedactedSecrets,
        os_sandbox: Option<OsSandboxSpec>,
        max_managed_processes: usize,
        buffer_bytes: usize,
        max_lifetime_ms: u64,
    ) -> Self {
        Self {
            workspace_root,
            scrubbed_secrets,
            os_sandbox,
            max_managed_processes: max_managed_processes.max(1),
            buffer_bytes: buffer_bytes.max(1024),
            max_lifetime_ms: max_lifetime_ms.max(1),
            entries: StdMutex::new(HashMap::new()),
        }
    }

    /// Starts a managed background or PTY process owned by `session_id` and waits up to `wait_ms`
    /// for initial output or early exit.
    ///
    /// # Errors
    /// Returns [`CapabilityError`] on invalid command/cwd, quota exhaustion, OS sandbox failure, or spawn error.
    #[allow(clippy::too_many_arguments)]
    pub async fn start_process(
        &self,
        session_id: &SessionId,
        program: &str,
        args: &[String],
        cwd: Option<&str>,
        mode: ProcessLaunchMode,
        wait_ms: u64,
        max_initial_bytes: usize,
        cancel: &CancellationToken,
    ) -> Result<ManagedProcessReadOutput, CapabilityError> {
        if cancel.is_cancelled() {
            return Err(CapabilityError::ExecutionFailed(
                "process start cancelled".to_owned(),
            ));
        }
        if program.trim().is_empty() || program.contains('\0') {
            return Err(CapabilityError::ExecutionFailed(
                "process program must be non-empty without NUL bytes".to_owned(),
            ));
        }
        for arg in args {
            if arg.contains('\0') {
                return Err(CapabilityError::ExecutionFailed(
                    "process args must not contain NUL bytes".to_owned(),
                ));
            }
        }

        let resolved_cwd = resolve_confined_cwd(Some(&self.workspace_root), cwd)?
            .unwrap_or_else(|| self.workspace_root.clone());

        self.ensure_capacity()?;

        let process_id = ManagedProcessId::generate();
        let entry = match mode {
            ProcessLaunchMode::Pipe => self.spawn_pipe_entry(
                process_id.clone(),
                session_id.clone(),
                program,
                args,
                &resolved_cwd,
            )?,
            ProcessLaunchMode::Pty { cols, rows } => {
                let effective_cols = if cols == 0 { DEFAULT_PTY_COLS } else { cols };
                let effective_rows = if rows == 0 { DEFAULT_PTY_ROWS } else { rows };
                self.spawn_pty_entry(
                    process_id.clone(),
                    session_id.clone(),
                    program,
                    args,
                    &resolved_cwd,
                    effective_cols,
                    effective_rows,
                )?
            }
        };

        {
            let mut guard = self.entries.lock().map_err(|_| {
                CapabilityError::ExecutionFailed("process table lock poisoned".to_owned())
            })?;
            guard.insert(process_id, Arc::clone(&entry));
        }

        if wait_ms > 0 {
            let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
            wait_for_exit_or_deadline(&entry, deadline, cancel).await;
        }

        Ok(snapshot_unread(&entry, max_initial_bytes))
    }

    /// Reads unread stdout/stderr (or terminal output) from `process_id`, optionally waiting up to `wait_ms`.
    ///
    /// # Errors
    /// Returns [`CapabilityError`] when `process_id` is unknown or owned by another session.
    pub async fn read_output(
        &self,
        session_id: &SessionId,
        process_id: &ManagedProcessId,
        wait_ms: u64,
        max_bytes: usize,
        cancel: &CancellationToken,
    ) -> Result<ManagedProcessReadOutput, CapabilityError> {
        let entry = self.lookup_owned(session_id, process_id)?;
        if wait_ms > 0 {
            let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
            wait_for_output_or_exit(&entry, deadline, cancel).await;
        }
        Ok(snapshot_unread(&entry, max_bytes))
    }

    /// Writes `bytes` to a running managed process's stdin or PTY and optionally waits `wait_ms`
    /// before reading new output.
    ///
    /// # Errors
    /// Returns [`CapabilityError`] when the process does not exist, belongs to another session,
    /// has already exited, or input delivery fails.
    pub async fn write_input(
        &self,
        session_id: &SessionId,
        process_id: &ManagedProcessId,
        bytes: Vec<u8>,
        wait_ms: u64,
        max_response_bytes: usize,
        cancel: &CancellationToken,
    ) -> Result<ManagedProcessReadOutput, CapabilityError> {
        if cancel.is_cancelled() {
            return Err(CapabilityError::ExecutionFailed(
                "process write cancelled".to_owned(),
            ));
        }
        let entry = self.lookup_owned(session_id, process_id)?;
        {
            let guard = entry.state.lock().map_err(|_| {
                CapabilityError::ExecutionFailed("process state lock poisoned".to_owned())
            })?;
            if !guard.status.is_running() {
                return Err(CapabilityError::ExecutionFailed(format!(
                    "process `{process_id}` is no longer running"
                )));
            }
        }

        let tx_opt = match &entry.control {
            ProcessControl::Pipe { stdin_tx, .. } => stdin_tx
                .lock()
                .map_err(|_| CapabilityError::ExecutionFailed("stdin lock poisoned".to_owned()))?
                .clone(),
            ProcessControl::Pty { write_tx, .. } => write_tx
                .lock()
                .map_err(|_| {
                    CapabilityError::ExecutionFailed("pty write lock poisoned".to_owned())
                })?
                .clone(),
        };

        let Some(tx) = tx_opt else {
            return Err(CapabilityError::ExecutionFailed(format!(
                "process `{process_id}` input stream is closed"
            )));
        };

        tx.send(bytes).await.map_err(|_| {
            CapabilityError::ExecutionFailed(format!(
                "failed sending input to process `{process_id}` (process closed stdin)"
            ))
        })?;

        if wait_ms > 0 {
            let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
            wait_for_output_or_exit(&entry, deadline, cancel).await;
        }
        Ok(snapshot_unread(&entry, max_response_bytes))
    }

    /// Gracefully stops a managed process (SIGTERM -> `grace_ms` -> SIGKILL) and drains unread output.
    ///
    /// Idempotent on already-exited or already-terminated processes belonging to `session_id`.
    ///
    /// # Errors
    /// Returns [`CapabilityError`] when `process_id` is unknown or owned by another session.
    pub async fn stop_process(
        &self,
        session_id: &SessionId,
        process_id: &ManagedProcessId,
        grace_ms: u64,
        max_output_bytes: usize,
    ) -> Result<ManagedProcessReadOutput, CapabilityError> {
        let entry = self.lookup_owned(session_id, process_id)?;
        let already_stopped = {
            let guard = entry.state.lock().map_err(|_| {
                CapabilityError::ExecutionFailed("process state lock poisoned".to_owned())
            })?;
            !guard.status.is_running()
        };
        if already_stopped {
            return Ok(snapshot_unread(&entry, max_output_bytes));
        }

        entry.close_input_channel();

        match &entry.control {
            ProcessControl::Pipe { stop_tx, .. } => {
                let sender = stop_tx
                    .lock()
                    .map_err(|_| CapabilityError::ExecutionFailed("stop lock poisoned".to_owned()))?
                    .take();
                if let Some(tx) = sender {
                    let (done_tx, done_rx) = oneshot::channel();
                    let _ = tx.send(PipeStopRequest {
                        grace_ms,
                        reason: "stopped by tool request".to_owned(),
                        done_tx,
                    });
                    let wait_cap = Duration::from_millis(grace_ms.saturating_add(2_000));
                    let _ = tokio::time::timeout(wait_cap, done_rx).await;
                }
            }
            ProcessControl::Pty { killer, .. } => {
                let killer_opt = killer
                    .lock()
                    .map_err(|_| {
                        CapabilityError::ExecutionFailed("pty killer lock poisoned".to_owned())
                    })?
                    .take();
                if let Some(mut k) = killer_opt {
                    let _ = tokio::task::spawn_blocking(move || k.kill()).await;
                }
                {
                    let mut guard = entry.state.lock().map_err(|_| {
                        CapabilityError::ExecutionFailed("process state lock poisoned".to_owned())
                    })?;
                    if guard.status.is_running() {
                        guard.status = ManagedProcessStatus::Terminated {
                            exit_code: None,
                            reason: "stopped by tool request".to_owned(),
                        };
                    }
                }
                entry.notify.notify_waiters();
            }
        }

        Ok(snapshot_unread(&entry, max_output_bytes))
    }

    /// Lists all managed processes belonging to `session_id`.
    ///
    /// # Errors
    /// Returns [`CapabilityError`] if the internal table lock is poisoned.
    pub fn list_processes(
        &self,
        session_id: &SessionId,
    ) -> Result<Vec<ManagedProcessInfo>, CapabilityError> {
        let entries_snapshot: Vec<Arc<ManagedProcessEntry>> = {
            let guard = self.entries.lock().map_err(|_| {
                CapabilityError::ExecutionFailed("process table lock poisoned".to_owned())
            })?;
            guard
                .values()
                .filter(|entry| &entry.owner_session_id == session_id)
                .cloned()
                .collect()
        };

        let mut list: Vec<ManagedProcessInfo> = entries_snapshot
            .into_iter()
            .map(|entry| {
                let (status, unread_bytes, total_output_bytes) = if let Ok(st) = entry.state.lock()
                {
                    (st.status.clone(), st.total_unread(), st.total_written())
                } else {
                    (
                        ManagedProcessStatus::Terminated {
                            exit_code: None,
                            reason: "state unavailable".to_owned(),
                        },
                        0,
                        0,
                    )
                };
                ManagedProcessInfo {
                    process_id: entry.process_id.clone(),
                    program: entry.program.clone(),
                    args: entry.args.clone(),
                    mode: entry.mode,
                    status,
                    unread_bytes,
                    total_output_bytes,
                    uptime_ms: u64::try_from(entry.started_at.elapsed().as_millis())
                        .unwrap_or(u64::MAX),
                }
            })
            .collect();

        list.sort_by(|a, b| a.process_id.cmp(&b.process_id));
        Ok(list)
    }

    fn lookup_owned(
        &self,
        session_id: &SessionId,
        process_id: &ManagedProcessId,
    ) -> Result<Arc<ManagedProcessEntry>, CapabilityError> {
        let guard = self.entries.lock().map_err(|_| {
            CapabilityError::ExecutionFailed("process table lock poisoned".to_owned())
        })?;
        let Some(entry) = guard.get(process_id) else {
            return Err(CapabilityError::NotFound(format!(
                "managed process `{process_id}` not found"
            )));
        };
        if &entry.owner_session_id != session_id {
            return Err(CapabilityError::PermissionDenied(format!(
                "managed process `{process_id}` belongs to another session"
            )));
        }
        Ok(Arc::clone(entry))
    }

    fn ensure_capacity(&self) -> Result<(), CapabilityError> {
        let mut guard = self.entries.lock().map_err(|_| {
            CapabilityError::ExecutionFailed("process table lock poisoned".to_owned())
        })?;

        if guard.len() < self.max_managed_processes {
            return Ok(());
        }

        // Reclaim finished entries before rejecting new launches.
        let mut finished_ids: Vec<(ManagedProcessId, Instant)> = guard
            .iter()
            .filter_map(|(id, entry)| {
                let is_running = entry
                    .state
                    .lock()
                    .map(|st| st.status.is_running())
                    .unwrap_or(false);
                if is_running {
                    None
                } else {
                    Some((id.clone(), entry.started_at))
                }
            })
            .collect();
        finished_ids.sort_by_key(|(_, started)| *started);

        for (finished_id, _) in finished_ids {
            if guard.len() < self.max_managed_processes {
                break;
            }
            guard.remove(&finished_id);
        }

        if guard.len() >= self.max_managed_processes {
            return Err(CapabilityError::PermissionDenied(format!(
                "maximum concurrent managed processes limit ({}) reached; stop an existing process first",
                self.max_managed_processes
            )));
        }
        Ok(())
    }

    fn spawn_pipe_entry(
        &self,
        process_id: ManagedProcessId,
        owner_session_id: SessionId,
        program: &str,
        args: &[String],
        cwd: &Path,
    ) -> Result<Arc<ManagedProcessEntry>, CapabilityError> {
        let (eff_program, eff_args, eff_cwd): (OsString, Vec<OsString>, PathBuf) =
            if let Some(sb) = &self.os_sandbox {
                let wrapped = sb.wrap_command(program, args, cwd)?;
                (
                    wrapped.program,
                    wrapped.args,
                    wrapped.cwd.unwrap_or_else(|| cwd.to_path_buf()),
                )
            } else {
                (
                    OsString::from(program),
                    args.iter().map(OsString::from).collect(),
                    cwd.to_path_buf(),
                )
            };

        let env = collect_scrubbed_env(&self.scrubbed_secrets);
        let mut cmd = tokio::process::Command::new(&eff_program);
        cmd.args(&eff_args)
            .current_dir(&eff_cwd)
            .env_clear()
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);

        let mut child = cmd.spawn().map_err(|err| {
            CapabilityError::ExecutionFailed(format!(
                "failed spawning background process `{}`: {err}",
                eff_program.to_string_lossy()
            ))
        })?;

        let pgid = child.id().and_then(|pid| i32::try_from(pid).ok());
        let child_stdin = child.stdin.take();
        let child_stdout = child.stdout.take();
        let child_stderr = child.stderr.take();

        let (stdin_tx, mut stdin_rx) = mpsc::channel::<Vec<u8>>(STDIN_CHANNEL_CAPACITY);
        let (stop_tx, stop_rx) = oneshot::channel::<PipeStopRequest>();

        let entry = Arc::new(ManagedProcessEntry {
            process_id,
            owner_session_id,
            program: program.to_owned(),
            args: args.to_vec(),
            mode: ProcessLaunchMode::Pipe,
            started_at: Instant::now(),
            state: StdMutex::new(ProcessState::new(self.buffer_bytes)),
            notify: Arc::new(Notify::new()),
            control: ProcessControl::Pipe {
                pgid,
                stdin_tx: StdMutex::new(Some(stdin_tx)),
                stop_tx: StdMutex::new(Some(stop_tx)),
            },
        });

        if let Some(mut stdin_pipe) = child_stdin {
            tokio::spawn(async move {
                while let Some(chunk) = stdin_rx.recv().await {
                    if stdin_pipe.write_all(&chunk).await.is_err() {
                        break;
                    }
                    if stdin_pipe.flush().await.is_err() {
                        break;
                    }
                }
            });
        }

        if let Some(stdout_pipe) = child_stdout {
            spawn_pipe_reader(stdout_pipe, Arc::clone(&entry), true);
        }
        if let Some(stderr_pipe) = child_stderr {
            spawn_pipe_reader(stderr_pipe, Arc::clone(&entry), false);
        }

        let max_lifetime = Duration::from_millis(self.max_lifetime_ms);
        let wait_entry = Arc::clone(&entry);
        tokio::spawn(async move {
            let lifetime_sleep = tokio::time::sleep(max_lifetime);
            tokio::pin!(lifetime_sleep);
            tokio::pin!(stop_rx);

            enum ExitTrigger {
                Natural(std::io::Result<std::process::ExitStatus>),
                Stopped(PipeStopRequest),
                StopDropped,
                LifetimeExpired,
            }

            let trigger = {
                let wait_fut = child.wait();
                tokio::pin!(wait_fut);
                tokio::select! {
                    biased;
                    res = &mut wait_fut => ExitTrigger::Natural(res),
                    stop_res = &mut stop_rx => match stop_res {
                        Ok(req) => ExitTrigger::Stopped(req),
                        Err(_) => ExitTrigger::StopDropped,
                    },
                    () = &mut lifetime_sleep => ExitTrigger::LifetimeExpired,
                }
            };

            let final_status = match trigger {
                ExitTrigger::Natural(Ok(st)) => ManagedProcessStatus::Exited {
                    exit_code: st.code().unwrap_or(-1),
                },
                ExitTrigger::Natural(Err(err)) => ManagedProcessStatus::Terminated {
                    exit_code: None,
                    reason: format!("wait error: {err}"),
                },
                ExitTrigger::StopDropped => match child.wait().await {
                    Ok(st) => ManagedProcessStatus::Exited {
                        exit_code: st.code().unwrap_or(-1),
                    },
                    Err(err) => ManagedProcessStatus::Terminated {
                        exit_code: None,
                        reason: format!("wait error: {err}"),
                    },
                },
                ExitTrigger::Stopped(req) => {
                    let code = terminate_pipe_child(&mut child, pgid, req.grace_ms).await;
                    let _ = req.done_tx.send(());
                    ManagedProcessStatus::Terminated {
                        exit_code: code,
                        reason: req.reason,
                    }
                }
                ExitTrigger::LifetimeExpired => {
                    let code = terminate_pipe_child(&mut child, pgid, 500).await;
                    ManagedProcessStatus::Terminated {
                        exit_code: code,
                        reason: "process exceeded maximum lifetime".to_owned(),
                    }
                }
            };

            wait_entry.close_input_channel();
            if let Ok(mut st) = wait_entry.state.lock()
                && st.status.is_running()
            {
                st.status = final_status;
            }
            wait_entry.notify.notify_waiters();
        });

        Ok(entry)
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_pty_entry(
        &self,
        process_id: ManagedProcessId,
        owner_session_id: SessionId,
        program: &str,
        args: &[String],
        cwd: &Path,
        cols: u16,
        rows: u16,
    ) -> Result<Arc<ManagedProcessEntry>, CapabilityError> {
        let (eff_program, eff_args, eff_cwd): (OsString, Vec<OsString>, PathBuf) =
            if let Some(sb) = &self.os_sandbox {
                let wrapped = sb.wrap_command_for_pty(program, args, cwd)?;
                (
                    wrapped.program,
                    wrapped.args,
                    wrapped.cwd.unwrap_or_else(|| cwd.to_path_buf()),
                )
            } else {
                (
                    OsString::from(program),
                    args.iter().map(OsString::from).collect(),
                    cwd.to_path_buf(),
                )
            };

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| {
                CapabilityError::ExecutionFailed(format!("failed opening PTY pair: {err}"))
            })?;

        let mut cmd = CommandBuilder::new(&eff_program);
        cmd.args(&eff_args);
        cmd.cwd(&eff_cwd);
        cmd.env_clear();
        for (k, v) in collect_scrubbed_env(&self.scrubbed_secrets) {
            cmd.env(k, v);
        }

        let mut child = pair.slave.spawn_command(cmd).map_err(|err| {
            CapabilityError::ExecutionFailed(format!(
                "failed spawning PTY process `{}`: {err}",
                eff_program.to_string_lossy()
            ))
        })?;
        // Drop slave in parent immediately so EOF propagates when the child exits.
        drop(pair.slave);

        let reader = pair.master.try_clone_reader().map_err(|err| {
            CapabilityError::ExecutionFailed(format!("failed cloning PTY reader: {err}"))
        })?;
        let writer = pair.master.take_writer().map_err(|err| {
            CapabilityError::ExecutionFailed(format!("failed acquiring PTY writer: {err}"))
        })?;
        let master_guard: Box<dyn MasterPty + Send> = pair.master;
        let killer = child.clone_killer();

        let (write_tx, mut write_rx) = mpsc::channel::<Vec<u8>>(STDIN_CHANNEL_CAPACITY);

        let entry = Arc::new(ManagedProcessEntry {
            process_id,
            owner_session_id,
            program: program.to_owned(),
            args: args.to_vec(),
            mode: ProcessLaunchMode::Pty { cols, rows },
            started_at: Instant::now(),
            state: StdMutex::new(ProcessState::new(self.buffer_bytes)),
            notify: Arc::new(Notify::new()),
            control: ProcessControl::Pty {
                write_tx: StdMutex::new(Some(write_tx)),
                killer: StdMutex::new(Some(killer)),
            },
        });

        // Writer loop keeps master alive while input channel remains open.
        tokio::task::spawn_blocking(move || {
            let _master = master_guard;
            let mut writer = writer;
            while let Some(chunk) = write_rx.blocking_recv() {
                if writer.write_all(&chunk).is_err() {
                    break;
                }
                if writer.flush().is_err() {
                    break;
                }
            }
        });

        // Reader loop streams PTY bytes into the stdout ring buffer.
        let reader_entry = Arc::clone(&entry);
        tokio::task::spawn_blocking(move || {
            let mut reader = reader;
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Ok(mut st) = reader_entry.state.lock() {
                            st.stdout.push(&buf[..n]);
                        }
                        reader_entry.notify.notify_waiters();
                    }
                }
            }
        });

        // Child exit + TTL supervisor.
        let wait_entry = Arc::clone(&entry);
        let max_lifetime = Duration::from_millis(self.max_lifetime_ms);
        let mut ttl_killer = child.clone_killer();
        let child_wait_handle = tokio::task::spawn_blocking(move || child.wait());
        tokio::spawn(async move {
            tokio::pin!(child_wait_handle);
            let final_status = tokio::select! {
                biased;
                join_res = &mut child_wait_handle => match join_res {
                    Ok(Ok(exit)) => {
                        let code = i32::try_from(exit.exit_code()).unwrap_or(-1);
                        ManagedProcessStatus::Exited { exit_code: code }
                    }
                    Ok(Err(err)) => ManagedProcessStatus::Terminated {
                        exit_code: None,
                        reason: format!("PTY wait error: {err}"),
                    },
                    Err(join_err) => ManagedProcessStatus::Terminated {
                        exit_code: None,
                        reason: format!("PTY supervisor join error: {join_err}"),
                    },
                },
                () = tokio::time::sleep(max_lifetime) => {
                    let _ = tokio::task::spawn_blocking(move || ttl_killer.kill()).await;
                    let _ = child_wait_handle.await;
                    ManagedProcessStatus::Terminated {
                        exit_code: None,
                        reason: "PTY process exceeded maximum lifetime".to_owned(),
                    }
                }
            };

            wait_entry.close_input_channel();
            if let Ok(mut st) = wait_entry.state.lock()
                && st.status.is_running()
            {
                st.status = final_status;
            }
            wait_entry.notify.notify_waiters();
        });

        Ok(entry)
    }
}

fn spawn_pipe_reader<R: AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    entry: Arc<ManagedProcessEntry>,
    is_stdout: bool,
) {
    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut st) = entry.state.lock() {
                        if is_stdout {
                            st.stdout.push(&buf[..n]);
                        } else {
                            st.stderr.push(&buf[..n]);
                        }
                    }
                    entry.notify.notify_waiters();
                }
            }
        }
    });
}

async fn terminate_pipe_child(
    child: &mut tokio::process::Child,
    pgid: Option<i32>,
    grace_ms: u64,
) -> Option<i32> {
    #[cfg(unix)]
    {
        if let Some(raw_pgid) = pgid {
            let pid = nix::unistd::Pid::from_raw(raw_pgid);
            let _ = nix::sys::signal::killpg(pid, nix::sys::signal::Signal::SIGTERM);
        } else {
            let _ = child.start_kill();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pgid;
        let _ = child.start_kill();
    }

    if grace_ms > 0
        && let Ok(Ok(status)) =
            tokio::time::timeout(Duration::from_millis(grace_ms), child.wait()).await
    {
        return Some(status.code().unwrap_or(-1));
    }

    #[cfg(unix)]
    if let Some(raw_pgid) = pgid {
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(raw_pgid),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
    let _ = child.kill().await;
    child
        .wait()
        .await
        .ok()
        .map(|status| status.code().unwrap_or(-1))
}

async fn wait_for_exit_or_deadline(
    entry: &ManagedProcessEntry,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
) {
    loop {
        let notified = entry.notify.notified();
        tokio::pin!(notified);
        let done = entry
            .state
            .lock()
            .map(|st| !st.status.is_running())
            .unwrap_or(true);
        if done || cancel.is_cancelled() {
            break;
        }
        tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            () = tokio::time::sleep_until(deadline) => break,
            () = &mut notified => {}
        }
    }
}

async fn wait_for_output_or_exit(
    entry: &ManagedProcessEntry,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
) {
    loop {
        let notified = entry.notify.notified();
        tokio::pin!(notified);
        let ready = entry
            .state
            .lock()
            .map(|st| !st.status.is_running() || st.has_unread())
            .unwrap_or(true);
        if ready || cancel.is_cancelled() {
            break;
        }
        tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            () = tokio::time::sleep_until(deadline) => break,
            () = &mut notified => {}
        }
    }
}

fn snapshot_unread(entry: &ManagedProcessEntry, max_bytes: usize) -> ManagedProcessReadOutput {
    let mut state = match entry.state.lock() {
        Ok(guard) => guard,
        Err(_) => {
            return ManagedProcessReadOutput {
                process_id: entry.process_id.clone(),
                mode: entry.mode,
                status: ManagedProcessStatus::Terminated {
                    exit_code: None,
                    reason: "state unavailable".to_owned(),
                },
                stdout: String::new(),
                stderr: String::new(),
                dropped_stdout_bytes: 0,
                dropped_stderr_bytes: 0,
                remaining_unread_bytes: 0,
            };
        }
    };

    let (out_bytes, dropped_out, rem_out) = state.stdout.drain_unread(max_bytes);
    let stderr_budget = max_bytes.saturating_sub(out_bytes.len());
    let (err_bytes, dropped_err, rem_err) = if stderr_budget > 0 {
        state.stderr.drain_unread(stderr_budget)
    } else {
        (Vec::new(), 0, state.stderr.unread_bytes())
    };

    ManagedProcessReadOutput {
        process_id: entry.process_id.clone(),
        mode: entry.mode,
        status: state.status.clone(),
        stdout: String::from_utf8_lossy(&out_bytes).into_owned(),
        stderr: String::from_utf8_lossy(&err_bytes).into_owned(),
        dropped_stdout_bytes: dropped_out,
        dropped_stderr_bytes: dropped_err,
        remaining_unread_bytes: rem_out.saturating_add(rem_err),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use hameo_protocol::CancellationToken;
    use hameo_protocol::SessionId;
    use hameo_tools::CapabilityError;

    use super::ByteRingBuffer;
    use super::LocalProcessSessionManager;
    use super::ManagedProcessStatus;
    use super::ProcessLaunchMode;
    use crate::config::RedactedSecrets;

    #[test]
    fn ring_buffer_tracks_dropped_and_partial_unread_bytes() {
        let mut ring = ByteRingBuffer::new(8);
        ring.push(b"abcd");
        let (first, dropped, rem) = ring.drain_unread(2);
        assert_eq!(first, b"ab");
        assert_eq!(dropped, 0);
        assert_eq!(rem, 2);

        ring.push(b"efghijkl");
        // Total written = 12, capacity = 8 -> oldest available = 4 ("efghijkl"), cursor = 2 -> 2 bytes dropped!
        let (rest, dropped_after, rem_after) = ring.drain_unread(16);
        assert_eq!(dropped_after, 2);
        assert_eq!(rest, b"efghijkl");
        assert_eq!(rem_after, 0);
    }

    #[tokio::test]
    async fn pipe_session_supports_start_write_read_isolation_quota_and_graceful_stop() {
        let root = std::env::temp_dir().join(format!("hameo-proc-sess-{}", SessionId::generate()));
        std::fs::create_dir_all(&root).expect("create root");
        let canonical = std::fs::canonicalize(&root).expect("canonical");

        let mgr = LocalProcessSessionManager::new(
            canonical,
            RedactedSecrets::from_raw(["secret-pipe-val".to_owned()]),
            None,
            2,
            4096,
            60_000,
        );
        let sess_a = SessionId::generate();
        let sess_b = SessionId::generate();
        let cancel = CancellationToken::new();

        // Start interactive sh loop echoing lines until exit.
        let started = mgr
            .start_process(
                &sess_a,
                "sh",
                &[
                    "-c".to_owned(),
                    "while IFS= read -r line; do echo \"ACK:$line\"; done".to_owned(),
                ],
                None,
                ProcessLaunchMode::Pipe,
                100,
                4096,
                &cancel,
            )
            .await
            .expect("start pipe");
        assert!(started.status.is_running());

        // Cross-session read/write/stop must fail closed.
        let iso_err = mgr
            .read_output(&sess_b, &started.process_id, 0, 4096, &cancel)
            .await
            .expect_err("cross session denied");
        assert!(matches!(iso_err, CapabilityError::PermissionDenied(_)));

        // Write input and observe output via Notify.
        let written = mgr
            .write_input(
                &sess_a,
                &started.process_id,
                b"hello-repl\n".to_vec(),
                2000,
                4096,
                &cancel,
            )
            .await
            .expect("write input");
        assert!(written.stdout.contains("ACK:hello-repl"));

        // Second running process fills quota = 2.
        let second = mgr
            .start_process(
                &sess_a,
                "sleep",
                &["10".to_owned()],
                None,
                ProcessLaunchMode::Pipe,
                20,
                4096,
                &cancel,
            )
            .await
            .expect("start second");
        let quota_err = mgr
            .start_process(
                &sess_a,
                "sleep",
                &["10".to_owned()],
                None,
                ProcessLaunchMode::Pipe,
                20,
                4096,
                &cancel,
            )
            .await
            .expect_err("quota enforced");
        assert!(matches!(quota_err, CapabilityError::PermissionDenied(_)));

        let listed = mgr.list_processes(&sess_a).expect("list a");
        assert_eq!(listed.len(), 2);
        assert!(mgr.list_processes(&sess_b).expect("list b").is_empty());

        // Graceful stop + idempotent second stop.
        let stopped = mgr
            .stop_process(&sess_a, &started.process_id, 500, 4096)
            .await
            .expect("stop first");
        assert!(!stopped.status.is_running());
        assert!(matches!(
            stopped.status,
            ManagedProcessStatus::Terminated { .. }
        ));
        let idempotent = mgr
            .stop_process(&sess_a, &started.process_id, 500, 4096)
            .await
            .expect("idempotent stop");
        assert!(!idempotent.status.is_running());

        let _ = mgr
            .stop_process(&sess_a, &second.process_id, 200, 4096)
            .await
            .expect("stop second");
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn pty_session_smoke_when_host_permits_pty_allocation() {
        use portable_pty::PtySize;
        use portable_pty::native_pty_system;

        let require_live = std::env::var_os("HAMEO_REQUIRE_LIVE_HOST_TESTS")
            .is_some_and(|v| !v.is_empty() && v != "0");
        let pty_probe = native_pty_system().openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        });
        let probe_pair = match pty_probe {
            Ok(pair) => pair,
            Err(err) => {
                assert!(
                    !require_live,
                    "HAMEO_REQUIRE_LIVE_HOST_TESTS is set, but PTY allocation failed: {err}"
                );
                // Nested sandboxes may deny /dev/ptmx allocation; skip cleanly when unavailable.
                return;
            }
        };
        drop(probe_pair);

        let root = std::env::temp_dir().join(format!("hameo-pty-sess-{}", SessionId::generate()));
        std::fs::create_dir_all(&root).expect("create root");
        let canonical = std::fs::canonicalize(&root).expect("canonical");

        let mgr = LocalProcessSessionManager::new(
            canonical,
            RedactedSecrets::empty(),
            None,
            4,
            8192,
            30_000,
        );
        let sess = SessionId::generate();
        let cancel = CancellationToken::new();

        let started = mgr
            .start_process(
                &sess,
                "sh",
                &[
                    "-c".to_owned(),
                    "IFS= read -r v && echo \"PTY:$v\"".to_owned(),
                ],
                None,
                ProcessLaunchMode::Pty { cols: 80, rows: 24 },
                100,
                4096,
                &cancel,
            )
            .await
            .expect("start pty");

        let res = mgr
            .write_input(
                &sess,
                &started.process_id,
                b"ping_pty\n".to_vec(),
                2000,
                4096,
                &cancel,
            )
            .await
            .expect("write pty");
        let mut combined = format!("{}{}", started.stdout, res.stdout);
        if !combined.contains("PTY:ping_pty") {
            let tail = mgr
                .read_output(&sess, &started.process_id, 1000, 4096, &cancel)
                .await
                .expect("read pty tail");
            combined.push_str(&tail.stdout);
        }
        assert!(combined.contains("PTY:ping_pty"), "got: {combined:?}");

        let _ = mgr
            .stop_process(&sess, &started.process_id, 200, 4096)
            .await;
        let _ = std::fs::remove_dir_all(&root);
    }
}
