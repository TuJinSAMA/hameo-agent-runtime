//! Reusable pseudo-terminal (PTY) test driver and Unix process helpers for Gate C end-to-end tests.

use std::ffi::OsString;
use std::io::Read as _;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use portable_pty::ChildKiller;
use portable_pty::CommandBuilder;
use portable_pty::PtySize;
use portable_pty::native_pty_system;
use thiserror::Error;
use tokio::sync::oneshot;
use tokio::sync::watch;

const DEFAULT_PTY_COLS: u16 = 160;
const DEFAULT_PTY_ROWS: u16 = 40;
const TAIL_PREVIEW_BYTES: usize = 2048;
const EOF_DRAIN_BUDGET: Duration = Duration::from_millis(250);
#[cfg(unix)]
const PROCESS_GONE_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Errors produced by [`PtySession`] operations and Unix process checks.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum PtyError {
    #[error("failed to open PTY pair: {0}")]
    OpenPty(String),

    #[error("failed to spawn PTY command: {0}")]
    Spawn(String),

    #[error("PTY I/O error: {0}")]
    Io(String),

    #[error("PTY input stream is already closed")]
    WriteClosed,

    #[error("timed out after {timeout:?} waiting for `{pattern}`; recent output:\n{recent_output}")]
    ExpectTimeout {
        pattern: String,
        timeout: Duration,
        recent_output: String,
    },

    #[error(
        "timed out after {timeout:?} waiting for PTY process exit; recent output:\n{recent_output}"
    )]
    WaitTimeout {
        timeout: Duration,
        recent_output: String,
    },

    #[error("process {pid} was still alive after {timeout:?}")]
    ProcessGoneTimeout { pid: u32, timeout: Duration },
}

/// Configuration for spawning a child process attached to a pseudo-terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PtySpawnConfig {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub cwd: Option<PathBuf>,
    pub env_set: Vec<(OsString, OsString)>,
    pub env_remove: Vec<OsString>,
    pub cols: u16,
    pub rows: u16,
}

impl PtySpawnConfig {
    /// Creates a PTY spawn configuration for `program` with wide (`160x40`) terminal geometry.
    #[must_use]
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            env_set: Vec::new(),
            env_remove: Vec::new(),
            cols: DEFAULT_PTY_COLS,
            rows: DEFAULT_PTY_ROWS,
        }
    }

    /// Appends one command-line argument.
    #[must_use]
    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Appends an iterator of command-line arguments.
    #[must_use]
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// Sets the working directory for the spawned child process.
    #[must_use]
    pub fn cwd(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }

    /// Sets or overrides an environment variable for the spawned child process.
    #[must_use]
    pub fn env(mut self, key: impl Into<OsString>, val: impl Into<OsString>) -> Self {
        self.env_set.push((key.into(), val.into()));
        self
    }

    /// Removes an environment variable from the spawned child process.
    #[must_use]
    pub fn env_remove(mut self, key: impl Into<OsString>) -> Self {
        self.env_remove.push(key.into());
        self
    }

    /// Overrides the PTY window dimensions in columns and rows.
    #[must_use]
    pub const fn size(mut self, cols: u16, rows: u16) -> Self {
        self.cols = cols;
        self.rows = rows;
        self
    }
}

/// Interactive pseudo-terminal session with monotonic cursor matching and clean child teardown.
pub struct PtySession {
    pid: Option<u32>,
    output_buf: Arc<StdMutex<Vec<u8>>>,
    eof: Arc<AtomicBool>,
    change_rx: watch::Receiver<u64>,
    write_tx: Option<std_mpsc::Sender<Vec<u8>>>,
    killer: Option<Box<dyn ChildKiller + Send + Sync>>,
    exit_rx: Option<oneshot::Receiver<Result<u32, String>>>,
    exit_code: Option<u32>,
    exited: bool,
    cursor: usize,
}

impl PtySession {
    /// Spawns a child process attached to a fresh native PTY pair.
    ///
    /// # Errors
    /// Returns [`PtyError`] if allocating the PTY pair, spawning the process, or starting
    /// the background I/O threads fails.
    pub fn spawn(config: PtySpawnConfig) -> Result<Self, PtyError> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: config.rows,
                cols: config.cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| PtyError::OpenPty(err.to_string()))?;

        let mut cmd = CommandBuilder::new(&config.program);
        for arg in &config.args {
            cmd.arg(arg);
        }
        if let Some(cwd) = &config.cwd {
            cmd.cwd(cwd);
        }
        for key in &config.env_remove {
            cmd.env_remove(key);
        }
        for (key, val) in &config.env_set {
            cmd.env(key, val);
        }

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|err| PtyError::Spawn(err.to_string()))?;
        // Drop the slave handle immediately in the parent so master reads observe EOF at child exit.
        drop(pair.slave);

        let pid = child.process_id();
        let killer = child.clone_killer();
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|err| PtyError::Io(format!("clone PTY reader: {err}")))?;
        let mut writer = pair
            .master
            .take_writer()
            .map_err(|err| PtyError::Io(format!("take PTY writer: {err}")))?;
        let master = pair.master;

        let output_buf = Arc::new(StdMutex::new(Vec::new()));
        let eof = Arc::new(AtomicBool::new(false));
        let (change_tx, change_rx) = watch::channel(0_u64);
        let (write_tx, write_rx) = std_mpsc::channel::<Vec<u8>>();
        let (exit_tx, exit_rx) = oneshot::channel::<Result<u32, String>>();

        // Keep `master` alive in the writer thread until shutdown so buffered slave output drains.
        std::thread::Builder::new()
            .name("hameo-e2e-pty-writer".to_owned())
            .spawn(move || {
                let _master_guard = master;
                while let Ok(bytes) = write_rx.recv() {
                    if writer.write_all(&bytes).is_err() || writer.flush().is_err() {
                        break;
                    }
                }
            })
            .map_err(|err| PtyError::Spawn(format!("spawn PTY writer thread: {err}")))?;

        let reader_buf = Arc::clone(&output_buf);
        let reader_eof = Arc::clone(&eof);
        let reader_tx = change_tx.clone();
        std::thread::Builder::new()
            .name("hameo-e2e-pty-reader".to_owned())
            .spawn(move || {
                let mut chunk = [0_u8; 4096];
                loop {
                    match reader.read(&mut chunk) {
                        Ok(0) | Err(_) => {
                            reader_eof.store(true, Ordering::Release);
                            reader_tx.send_modify(|seq| *seq = seq.wrapping_add(1));
                            break;
                        }
                        Ok(n) => {
                            {
                                let mut guard =
                                    reader_buf.lock().unwrap_or_else(PoisonError::into_inner);
                                guard.extend_from_slice(&chunk[..n]);
                            }
                            reader_tx.send_modify(|seq| *seq = seq.wrapping_add(1));
                        }
                    }
                }
            })
            .map_err(|err| PtyError::Spawn(format!("spawn PTY reader thread: {err}")))?;

        std::thread::Builder::new()
            .name("hameo-e2e-pty-waiter".to_owned())
            .spawn(move || {
                let res = child
                    .wait()
                    .map(|status| status.exit_code())
                    .map_err(|err| err.to_string());
                let _ = exit_tx.send(res);
                change_tx.send_modify(|seq| *seq = seq.wrapping_add(1));
            })
            .map_err(|err| PtyError::Spawn(format!("spawn PTY waiter thread: {err}")))?;

        Ok(Self {
            pid,
            output_buf,
            eof,
            change_rx,
            write_tx: Some(write_tx),
            killer: Some(killer),
            exit_rx: Some(exit_rx),
            exit_code: None,
            exited: false,
            cursor: 0,
        })
    }

    /// Returns the OS process ID of the spawned PTY child, if available.
    #[must_use]
    pub const fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Returns all PTY output accumulated so far decoded as lossy UTF-8.
    #[must_use]
    pub fn output(&self) -> String {
        let bytes = {
            let guard = self
                .output_buf
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.clone()
        };
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Returns PTY output produced strictly after the current monotonic cursor.
    #[must_use]
    pub fn output_since_cursor(&self) -> String {
        let full = self.output();
        let start = clamp_char_boundary(&full, self.cursor);
        full.get(start..).unwrap_or_default().to_owned()
    }

    /// Advances the monotonic match cursor to the end of all currently buffered output.
    pub fn advance_cursor_to_end(&mut self) {
        self.cursor = self.output().len();
    }

    /// Waits up to `timeout` for `needle` to appear after the monotonic cursor, advancing the
    /// cursor immediately past the matched substring and returning the newly scanned segment.
    ///
    /// # Errors
    /// Returns [`PtyError::ExpectTimeout`] if `needle` does not appear before `timeout` or EOF.
    pub async fn expect_text(
        &mut self,
        needle: &str,
        timeout: Duration,
    ) -> Result<String, PtyError> {
        self.expect_predicate(needle, timeout, |tail| {
            tail.find(needle).map(|idx| idx + needle.len())
        })
        .await
    }

    /// Waits up to `timeout` for `predicate` to return `Some(end_offset)` over output strictly
    /// after the monotonic cursor, advancing the cursor by `end_offset` and returning the segment.
    ///
    /// # Errors
    /// Returns [`PtyError::ExpectTimeout`] if `predicate` never matches before `timeout` or EOF.
    pub async fn expect_predicate<F>(
        &mut self,
        description: &str,
        timeout: Duration,
        predicate: F,
    ) -> Result<String, PtyError>
    where
        F: Fn(&str) -> Option<usize>,
    {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let _ = self.change_rx.borrow_and_update();
            let is_eof = self.eof.load(Ordering::Acquire);
            let full = self.output();
            let start = clamp_char_boundary(&full, self.cursor);
            if let Some(tail) = full.get(start..)
                && let Some(end_rel) = predicate(tail)
            {
                let clamped_end = clamp_char_boundary(tail, end_rel);
                let matched = tail.get(..clamped_end).unwrap_or_default().to_owned();
                self.cursor = start + clamped_end;
                return Ok(matched);
            }

            if is_eof {
                return Err(PtyError::ExpectTimeout {
                    pattern: description.to_owned(),
                    timeout,
                    recent_output: tail_preview(&full, TAIL_PREVIEW_BYTES),
                });
            }

            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(PtyError::ExpectTimeout {
                    pattern: description.to_owned(),
                    timeout,
                    recent_output: tail_preview(&full, TAIL_PREVIEW_BYTES),
                });
            }

            let remaining = deadline.saturating_duration_since(now);
            match tokio::time::timeout(remaining, self.change_rx.changed()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) | Err(_) => {
                    let final_full = self.output();
                    let final_start = clamp_char_boundary(&final_full, self.cursor);
                    if let Some(tail) = final_full.get(final_start..)
                        && let Some(end_rel) = predicate(tail)
                    {
                        let clamped_end = clamp_char_boundary(tail, end_rel);
                        let matched = tail.get(..clamped_end).unwrap_or_default().to_owned();
                        self.cursor = final_start + clamped_end;
                        return Ok(matched);
                    }
                    return Err(PtyError::ExpectTimeout {
                        pattern: description.to_owned(),
                        timeout,
                        recent_output: tail_preview(&final_full, TAIL_PREVIEW_BYTES),
                    });
                }
            }
        }
    }

    /// Writes raw bytes to the PTY input stream.
    ///
    /// # Errors
    /// Returns [`PtyError::WriteClosed`] if the PTY writer channel has already closed.
    pub fn send_bytes(&self, bytes: &[u8]) -> Result<(), PtyError> {
        let Some(tx) = &self.write_tx else {
            return Err(PtyError::WriteClosed);
        };
        tx.send(bytes.to_vec()).map_err(|_| PtyError::WriteClosed)
    }

    /// Writes one line (`line + "\n"`) to the PTY input stream.
    ///
    /// # Errors
    /// Returns [`PtyError::WriteClosed`] if the PTY writer channel has already closed.
    pub fn send_line(&self, line: &str) -> Result<(), PtyError> {
        let mut payload = line.as_bytes().to_vec();
        payload.push(b'\n');
        self.send_bytes(&payload)
    }

    /// Sends ASCII `ETX` (`\x03`, Ctrl-C) to the PTY input stream.
    ///
    /// # Errors
    /// Returns [`PtyError::WriteClosed`] if the PTY writer channel has already closed.
    pub fn send_ctrl_c(&self) -> Result<(), PtyError> {
        self.send_bytes(b"\x03")
    }

    /// Waits up to `timeout` for the child process to exit and drains trailing PTY output.
    ///
    /// # Errors
    /// Returns [`PtyError::WaitTimeout`] if the child does not exit within `timeout`, or
    /// [`PtyError::Io`] if waiting on the child fails.
    pub async fn wait_for_exit(&mut self, timeout: Duration) -> Result<u32, PtyError> {
        if let Some(code) = self.exit_code {
            return Ok(code);
        }
        let Some(rx) = self.exit_rx.as_mut() else {
            return Err(PtyError::Io(
                "PTY exit receiver already consumed".to_owned(),
            ));
        };

        let wait_res = match tokio::time::timeout(timeout, rx).await {
            Ok(joined) => joined,
            Err(_) => {
                let recent_output = tail_preview(&self.output(), TAIL_PREVIEW_BYTES);
                return Err(PtyError::WaitTimeout {
                    timeout,
                    recent_output,
                });
            }
        };

        self.exit_rx = None;
        self.exited = true;

        let code = match wait_res {
            Ok(Ok(code)) => code,
            Ok(Err(err)) => return Err(PtyError::Io(format!("wait PTY child: {err}"))),
            Err(_) => return Err(PtyError::Io("PTY waiter thread terminated".to_owned())),
        };
        self.exit_code = Some(code);

        // Wait briefly for the PTY reader to finish draining trailing output before closing master.
        let drain_deadline = tokio::time::Instant::now() + EOF_DRAIN_BUDGET;
        while !self.eof.load(Ordering::Acquire) {
            let now = tokio::time::Instant::now();
            if now >= drain_deadline {
                break;
            }
            let _ = self.change_rx.borrow_and_update();
            if self.eof.load(Ordering::Acquire) {
                break;
            }
            let remaining = drain_deadline.saturating_duration_since(now);
            match tokio::time::timeout(remaining, self.change_rx.changed()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) | Err(_) => break,
            }
        }
        self.write_tx = None;
        Ok(code)
    }

    /// Terminates the PTY child process best-effort and closes the PTY input stream.
    pub fn kill(&mut self) {
        self.write_tx = None;
        if let Some(mut killer) = self.killer.take() {
            let _ = killer.kill();
        }
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        if !self.exited {
            self.kill();
        } else {
            self.write_tx = None;
        }
    }
}

/// Returns `true` when OS process `pid` still exists (`kill(pid, 0)` does not fail with `ESRCH`).
#[cfg(unix)]
#[must_use]
pub fn is_process_alive(pid: u32) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    if raw <= 0 {
        return false;
    }
    match nix::sys::signal::kill(nix::unistd::Pid::from_raw(raw), None) {
        Ok(()) => true,
        Err(nix::errno::Errno::ESRCH) => false,
        Err(_) => true,
    }
}

/// Polls `is_process_alive(pid)` until the OS reports `ESRCH` or `timeout` expires.
///
/// # Errors
/// Returns [`PtyError::ProcessGoneTimeout`] if `pid` remains alive past `timeout`.
#[cfg(unix)]
pub async fn wait_until_process_gone(pid: u32, timeout: Duration) -> Result<(), PtyError> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if !is_process_alive(pid) {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(PtyError::ProcessGoneTimeout { pid, timeout });
        }
        tokio::time::sleep(PROCESS_GONE_POLL_INTERVAL).await;
    }
}

/// Sends `SIGINT` to the Unix process `pid`.
///
/// # Errors
/// Returns [`std::io::Error`] if `pid` is invalid or `kill(pid, SIGINT)` fails.
#[cfg(unix)]
pub fn send_sigint(pid: u32) -> Result<(), std::io::Error> {
    send_unix_signal(pid, nix::sys::signal::Signal::SIGINT)
}

/// Sends `SIGKILL` to the Unix process `pid`.
///
/// # Errors
/// Returns [`std::io::Error`] if `pid` is invalid or `kill(pid, SIGKILL)` fails.
#[cfg(unix)]
pub fn send_sigkill(pid: u32) -> Result<(), std::io::Error> {
    send_unix_signal(pid, nix::sys::signal::Signal::SIGKILL)
}

#[cfg(unix)]
fn send_unix_signal(pid: u32, sig: nix::sys::signal::Signal) -> Result<(), std::io::Error> {
    let raw = i32::try_from(pid).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("pid {pid} out of i32 range"),
        )
    })?;
    if raw <= 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("pid {pid} must be positive"),
        ));
    }
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(raw), sig)
        .map_err(|errno| std::io::Error::from_raw_os_error(errno as i32))
}

fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let mut pos = idx.min(s.len());
    while pos > 0 && !s.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

fn tail_preview(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut start = s.len().saturating_sub(max_bytes);
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    s.get(start..).unwrap_or_default().to_owned()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::PtySession;
    use super::PtySpawnConfig;

    #[cfg(unix)]
    #[tokio::test]
    async fn spawns_pty_reads_output_and_reaps_process() {
        let cfg = PtySpawnConfig::new("/bin/sh")
            .arg("-c")
            .arg("printf 'pty_smoke_ok\\n'; exit 0");
        let mut session = PtySession::spawn(cfg).expect("spawn PTY shell");
        let pid = session.pid().expect("child pid");
        let matched = session
            .expect_text("pty_smoke_ok", Duration::from_secs(5))
            .await
            .expect("observe expected PTY output");
        assert!(matched.contains("pty_smoke_ok"));
        let code = session
            .wait_for_exit(Duration::from_secs(5))
            .await
            .expect("wait for exit");
        assert_eq!(code, 0);
        super::wait_until_process_gone(pid, Duration::from_secs(2))
            .await
            .expect("child process reaped");
    }
}
