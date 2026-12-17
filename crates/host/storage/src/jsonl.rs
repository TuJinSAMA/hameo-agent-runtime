use std::collections::HashMap;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::fs::TryLockError;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use hameo_protocol::BoxFuture;
use hameo_protocol::EventSeq;
use hameo_protocol::SessionId;
use hameo_session::SchemaVersion;
use hameo_session::SessionError;
use hameo_session::SessionEventEnvelope;
use hameo_session::SessionStore;
use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

const SESSION_FILE_NAME: &str = "session.v1.jsonl";
const SESSION_LOCK_FILE_NAME: &str = "session.v1.lock";
const HEADER_FORMAT_TAG: &str = "hameo-session-jsonl";
const HEADER_FORMAT_VERSION: u32 = 1;

/// Module-local error type for JSONL storage configuration and file operations.
#[derive(Debug, Error)]
pub enum StorageError {
    #[error("invalid storage configuration: {0}")]
    InvalidConfig(String),

    #[error("corrupt session file header: {0}")]
    CorruptHeader(String),

    #[error("storage IO failure: {0}")]
    Io(#[from] std::io::Error),

    #[error("storage JSON failure: {0}")]
    Json(#[from] serde_json::Error),

    #[error(transparent)]
    Session(#[from] SessionError),
}

/// Unvalidated configuration proposal for [`JsonlSessionStore`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonlStoreRequest {
    pub root_dir: PathBuf,
    pub repair_truncated_tail: Option<bool>,
}

/// Resolved configuration materialized by [`JsonlStoreRequest::resolve`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonlStoreConfig {
    pub root_dir: PathBuf,
    pub repair_truncated_tail: bool,
}

impl JsonlStoreRequest {
    /// Validates and materializes explicit defaults into a [`JsonlStoreConfig`].
    ///
    /// # Errors
    /// Returns [`StorageError::InvalidConfig`] when `root_dir` is empty.
    pub fn resolve(self) -> Result<JsonlStoreConfig, StorageError> {
        if self.root_dir.as_os_str().is_empty() {
            return Err(StorageError::InvalidConfig(
                "root_dir must not be empty".to_owned(),
            ));
        }
        Ok(JsonlStoreConfig {
            root_dir: self.root_dir,
            repair_truncated_tail: self.repair_truncated_tail.unwrap_or(false),
        })
    }
}

/// Versioned header written as the first line of every `session.v1.jsonl` file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JsonlFileHeader {
    pub format: String,
    pub version: u32,
    pub session_id: SessionId,
}

#[derive(Debug, Default)]
struct StoreState {
    writers: HashMap<SessionId, SessionWriterHandle>,
}

/// Explicit RAII guard so advisory locks are released via `unlock()` even if another
/// concurrent subprocess inherited the file descriptor during a `fork`/`exec` window.
#[derive(Debug)]
struct SessionLockFile(File);

impl Drop for SessionLockFile {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[derive(Debug)]
struct SessionWriterHandle {
    _lock_file: SessionLockFile,
    data_file: File,
    next_seq: EventSeq,
}

/// Append-only versioned JSONL implementation of [`SessionStore`].
#[derive(Debug, Clone)]
pub struct JsonlSessionStore {
    config: JsonlStoreConfig,
    state: Arc<Mutex<StoreState>>,
}

impl JsonlSessionStore {
    /// Initializes a store using a resolved [`JsonlStoreConfig`], creating `root_dir` if absent.
    ///
    /// # Errors
    /// Returns [`StorageError::Io`] if the root directory cannot be created.
    pub fn new(config: JsonlStoreConfig) -> Result<Self, StorageError> {
        fs::create_dir_all(&config.root_dir)?;
        Ok(Self {
            config,
            state: Arc::new(Mutex::new(StoreState::default())),
        })
    }

    fn session_dir(&self, session_id: &SessionId) -> Result<PathBuf, SessionError> {
        let raw = session_id.as_str();
        if raw.contains('/') || raw.contains('\\') || raw.contains("..") {
            return Err(SessionError::Storage(format!(
                "unsafe session identifier for filesystem storage: `{raw}`"
            )));
        }
        Ok(self.config.root_dir.join(raw))
    }

    fn session_file_path(&self, session_id: &SessionId) -> Result<PathBuf, SessionError> {
        Ok(self.session_dir(session_id)?.join(SESSION_FILE_NAME))
    }

    fn try_acquire_lock_file(
        dir: &Path,
        session_id: &SessionId,
    ) -> Result<SessionLockFile, SessionError> {
        let lock_path = dir.join(SESSION_LOCK_FILE_NAME);
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|err| SessionError::Storage(err.to_string()))?;

        match lock_file.try_lock() {
            Ok(()) => Ok(SessionLockFile(lock_file)),
            Err(TryLockError::WouldBlock) => Err(SessionError::SessionLocked(session_id.clone())),
            Err(TryLockError::Error(err)) => Err(SessionError::Storage(err.to_string())),
        }
    }

    fn ensure_writer_handle<'a>(
        &self,
        state: &'a mut StoreState,
        session_id: &SessionId,
    ) -> Result<&'a mut SessionWriterHandle, SessionError> {
        if !state.writers.contains_key(session_id) {
            let dir = self.session_dir(session_id)?;
            let path = dir.join(SESSION_FILE_NAME);
            if !path.exists() {
                return Err(SessionError::SessionNotFound(session_id.clone()));
            }
            let lock_file = Self::try_acquire_lock_file(&dir, session_id)?;
            let existing = self.read_and_validate(session_id, true)?;
            let next_seq = EventSeq::new(
                u64::try_from(existing.len())
                    .map_err(|_| SessionError::Storage("event count overflow".to_owned()))?,
            );
            let data_file = OpenOptions::new()
                .append(true)
                .open(&path)
                .map_err(|err| SessionError::Storage(err.to_string()))?;
            state.writers.insert(
                session_id.clone(),
                SessionWriterHandle {
                    _lock_file: lock_file,
                    data_file,
                    next_seq,
                },
            );
        }

        state
            .writers
            .get_mut(session_id)
            .ok_or_else(|| SessionError::Storage("missing session writer handle".to_owned()))
    }

    /// Reads and validates the session log.
    ///
    /// `holds_lock` must be `true` only while this store holds the session's write lock.
    /// Without the lock, a partial final line may be another process's in-flight append: it is
    /// skipped and never truncated, because truncating it would drop a committed event.
    fn read_and_validate(
        &self,
        session_id: &SessionId,
        holds_lock: bool,
    ) -> Result<Vec<SessionEventEnvelope>, SessionError> {
        let path = self.session_file_path(session_id)?;
        if !path.exists() {
            return Err(SessionError::SessionNotFound(session_id.clone()));
        }

        let file = File::open(&path).map_err(|err| SessionError::Storage(err.to_string()))?;
        let mut reader = BufReader::new(file);
        let mut line = String::new();

        let header_bytes = reader
            .read_line(&mut line)
            .map_err(|err| SessionError::Storage(err.to_string()))?;
        if header_bytes == 0 {
            return Err(SessionError::Storage(
                "empty session log missing header".to_owned(),
            ));
        }
        let header: JsonlFileHeader = serde_json::from_str(line.trim_end())
            .map_err(|err| SessionError::Storage(format!("invalid session header: {err}")))?;
        if header.format != HEADER_FORMAT_TAG || header.version > HEADER_FORMAT_VERSION {
            return Err(SessionError::UnsupportedSchemaVersion {
                found: header.version,
                max_supported: HEADER_FORMAT_VERSION,
            });
        }
        if &header.session_id != session_id {
            return Err(SessionError::Storage(format!(
                "header session_id `{}` does not match `{session_id}`",
                header.session_id
            )));
        }

        let mut valid_offset = u64::try_from(header_bytes)
            .map_err(|_| SessionError::Storage("header byte offset overflow".to_owned()))?;
        let mut events = Vec::new();
        let mut truncate_to: Option<u64> = None;

        loop {
            line.clear();
            let bytes_read = reader
                .read_line(&mut line)
                .map_err(|err| SessionError::Storage(err.to_string()))?;
            if bytes_read == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                valid_offset = valid_offset
                    .checked_add(u64::try_from(bytes_read).unwrap_or(0))
                    .ok_or_else(|| SessionError::Storage("file offset overflow".to_owned()))?;
                continue;
            }

            let parsed: Result<SessionEventEnvelope, _> = serde_json::from_str(trimmed);
            match parsed {
                Ok(event) => {
                    if event.schema_version > SchemaVersion::CURRENT {
                        return Err(SessionError::UnsupportedSchemaVersion {
                            found: event.schema_version.0,
                            max_supported: SchemaVersion::CURRENT.0,
                        });
                    }
                    let expected =
                        EventSeq::new(u64::try_from(events.len()).map_err(|_| {
                            SessionError::Storage("event count overflow".to_owned())
                        })?);
                    if event.seq != expected {
                        return Err(SessionError::NonContiguousSequence {
                            expected,
                            actual: event.seq,
                        });
                    }
                    events.push(event);
                    valid_offset = valid_offset
                        .checked_add(u64::try_from(bytes_read).unwrap_or(0))
                        .ok_or_else(|| SessionError::Storage("file offset overflow".to_owned()))?;
                }
                Err(err) => {
                    // Check whether we are at EOF so partial tail writes can be repaired safely.
                    let mut lookahead = String::new();
                    let more = reader
                        .read_line(&mut lookahead)
                        .map_err(|io_err| SessionError::Storage(io_err.to_string()))?;
                    if more == 0 && !holds_lock {
                        break;
                    }
                    if more == 0 && self.config.repair_truncated_tail {
                        truncate_to = Some(valid_offset);
                        break;
                    }
                    return Err(SessionError::Storage(format!(
                        "corrupt session event record: {err}"
                    )));
                }
            }
        }

        if let Some(offset) = truncate_to {
            let writable = OpenOptions::new()
                .write(true)
                .open(&path)
                .map_err(|err| SessionError::Storage(err.to_string()))?;
            writable
                .set_len(offset)
                .map_err(|err| SessionError::Storage(err.to_string()))?;
        }

        Ok(events)
    }
}

/// Appends one complete record, rolling the file back to its previous length on failure.
///
/// The record is written with a single `write_all` so no newline-only or JSON-only fragment is
/// left behind by a split write; if the write or flush still fails, the rollback keeps the log
/// ending on a record boundary.
fn write_record(file: &mut File, record: &[u8]) -> std::io::Result<()> {
    let previous_len = file.metadata()?.len();
    let written = write_all_and_flush(file, record);
    if written.is_err() {
        let _ = file.set_len(previous_len);
    }
    written
}

fn write_all_and_flush(file: &mut File, record: &[u8]) -> std::io::Result<()> {
    #[cfg(test)]
    if let Some(bytes) = tests::take_injected_write_failure() {
        file.write_all(&record[..bytes.min(record.len())])?;
        return Err(std::io::Error::other("injected write failure"));
    }
    file.write_all(record)?;
    file.flush()
}

impl SessionStore for JsonlSessionStore {
    fn create_session<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<(), SessionError>> {
        let res = (|| {
            let mut state = self.state.lock().map_err(|_| {
                SessionError::Storage("jsonl session store mutex poisoned".to_owned())
            })?;
            if state.writers.contains_key(session_id) {
                return Err(SessionError::SessionAlreadyExists(session_id.clone()));
            }
            let dir = self.session_dir(session_id)?;
            let path = dir.join(SESSION_FILE_NAME);
            if path.exists() {
                return Err(SessionError::SessionAlreadyExists(session_id.clone()));
            }
            fs::create_dir_all(&dir).map_err(|err| SessionError::Storage(err.to_string()))?;
            let lock_file = Self::try_acquire_lock_file(&dir, session_id)?;
            if path.exists() {
                return Err(SessionError::SessionAlreadyExists(session_id.clone()));
            }
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&path)
                .map_err(|err| SessionError::Storage(err.to_string()))?;
            let header = JsonlFileHeader {
                format: HEADER_FORMAT_TAG.to_owned(),
                version: HEADER_FORMAT_VERSION,
                session_id: session_id.clone(),
            };
            let encoded = serde_json::to_string(&header)
                .map_err(|err| SessionError::Storage(err.to_string()))?;
            writeln!(file, "{encoded}").map_err(|err| SessionError::Storage(err.to_string()))?;
            file.flush()
                .map_err(|err| SessionError::Storage(err.to_string()))?;
            drop(file);

            let data_file = OpenOptions::new()
                .append(true)
                .open(&path)
                .map_err(|err| SessionError::Storage(err.to_string()))?;
            state.writers.insert(
                session_id.clone(),
                SessionWriterHandle {
                    _lock_file: lock_file,
                    data_file,
                    next_seq: EventSeq::ZERO,
                },
            );
            Ok(())
        })();
        Box::pin(std::future::ready(res))
    }

    fn append<'a>(
        &'a self,
        session_id: &'a SessionId,
        event: SessionEventEnvelope,
    ) -> BoxFuture<'a, Result<(), SessionError>> {
        let res = (|| {
            if event.schema_version > SchemaVersion::CURRENT {
                return Err(SessionError::UnsupportedSchemaVersion {
                    found: event.schema_version.0,
                    max_supported: SchemaVersion::CURRENT.0,
                });
            }
            let mut state = self.state.lock().map_err(|_| {
                SessionError::Storage("jsonl session store mutex poisoned".to_owned())
            })?;
            let handle = self.ensure_writer_handle(&mut state, session_id)?;
            if event.seq != handle.next_seq {
                return Err(SessionError::NonContiguousSequence {
                    expected: handle.next_seq,
                    actual: event.seq,
                });
            }
            let next = handle
                .next_seq
                .next()
                .map_err(|err| SessionError::Storage(err.to_string()))?;
            let mut line = serde_json::to_string(&event)
                .map_err(|err| SessionError::Storage(err.to_string()))?;
            line.push('\n');
            if let Err(err) = write_record(&mut handle.data_file, line.as_bytes()) {
                // The cached handle may sit after partial bytes; drop it so the next append
                // re-locks and re-validates (repairing the tail) instead of writing after them.
                state.writers.remove(session_id);
                return Err(SessionError::Storage(err.to_string()));
            }
            handle.next_seq = next;
            Ok(())
        })();
        Box::pin(std::future::ready(res))
    }

    fn read_all<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<Vec<SessionEventEnvelope>, SessionError>> {
        let res = (|| {
            let mut state = self.state.lock().map_err(|_| {
                SessionError::Storage("jsonl session store mutex poisoned".to_owned())
            })?;
            let holds_lock = state.writers.contains_key(session_id);
            let events = self.read_and_validate(session_id, holds_lock)?;
            if let Some(handle) = state.writers.get_mut(session_id) {
                handle.next_seq = EventSeq::new(
                    u64::try_from(events.len())
                        .map_err(|_| SessionError::Storage("event count overflow".to_owned()))?,
                );
            }
            Ok(events)
        })();
        Box::pin(std::future::ready(res))
    }

    fn list_sessions(&self) -> BoxFuture<'_, Result<Vec<SessionId>, SessionError>> {
        let res = (|| {
            let _state = self.state.lock().map_err(|_| {
                SessionError::Storage("jsonl session store mutex poisoned".to_owned())
            })?;
            let mut ids = Vec::new();
            let entries = fs::read_dir(&self.config.root_dir)
                .map_err(|err| SessionError::Storage(err.to_string()))?;
            for entry in entries {
                let entry = entry.map_err(|err| SessionError::Storage(err.to_string()))?;
                let path = entry.path();
                if path.is_dir()
                    && path.join(SESSION_FILE_NAME).exists()
                    && let Some(name) = path.file_name().and_then(|s| s.to_str())
                    && let Ok(sid) = SessionId::new(name)
                {
                    ids.push(sid);
                }
            }
            ids.sort();
            Ok(ids)
        })();
        Box::pin(std::future::ready(res))
    }

    fn acquire_write_lock<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<(), SessionError>> {
        let res = (|| {
            let mut state = self.state.lock().map_err(|_| {
                SessionError::Storage("jsonl session store mutex poisoned".to_owned())
            })?;
            let _handle = self.ensure_writer_handle(&mut state, session_id)?;
            Ok(())
        })();
        Box::pin(std::future::ready(res))
    }

    fn release_write_lock<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<(), SessionError>> {
        let res = (|| {
            let mut state = self.state.lock().map_err(|_| {
                SessionError::Storage("jsonl session store mutex poisoned".to_owned())
            })?;
            state.writers.remove(session_id);
            Ok(())
        })();
        Box::pin(std::future::ready(res))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::task::Context;
    use std::task::Poll;
    use std::task::Wake;
    use std::task::Waker;
    use std::thread;

    use hameo_protocol::EventSeq;
    use hameo_protocol::SessionId;
    use hameo_session::SchemaVersion;
    use hameo_session::SessionEventEnvelope;
    use hameo_session::SessionEventPayload;
    use hameo_session::SessionStore;
    use hameo_session::VisibilityScope;

    use super::JsonlSessionStore;
    use super::JsonlStoreRequest;
    use super::SESSION_FILE_NAME;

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

    thread_local! {
        static INJECTED_WRITE_FAILURE: std::cell::Cell<Option<usize>> =
            const { std::cell::Cell::new(None) };
    }

    /// Makes the next append on this thread write `bytes` bytes and then fail.
    fn inject_write_failure(bytes: usize) {
        INJECTED_WRITE_FAILURE.with(|cell| cell.set(Some(bytes)));
    }

    pub(super) fn take_injected_write_failure() -> Option<usize> {
        INJECTED_WRITE_FAILURE.with(std::cell::Cell::take)
    }

    fn note_event(seq: u64) -> SessionEventEnvelope {
        SessionEventEnvelope {
            seq: EventSeq::new(seq),
            timestamp_ms: 1_000 + seq,
            schema_version: SchemaVersion::CURRENT,
            visibility: VisibilityScope::AuditOnly,
            ignorable: false,
            payload: SessionEventPayload::AuditNote {
                category: "test".to_owned(),
                detail: format!("event {seq}"),
            },
        }
    }

    #[test]
    fn failed_append_leaves_log_readable_and_retry_succeeds() {
        let root = temp_root("failed-append");
        let cfg = JsonlStoreRequest {
            root_dir: root.clone(),
            repair_truncated_tail: Some(true),
        }
        .resolve()
        .expect("resolve store config");
        let store = JsonlSessionStore::new(cfg.clone()).expect("create jsonl store");
        let sid = SessionId::generate();
        block_on(store.create_session(&sid)).expect("create session");
        block_on(store.append(&sid, note_event(0))).expect("append seq 0");

        inject_write_failure(12);
        block_on(store.append(&sid, note_event(1))).expect_err("injected failure");
        block_on(store.append(&sid, note_event(1))).expect("retry seq 1");
        block_on(store.append(&sid, note_event(2))).expect("append seq 2");
        drop(store);

        let reopened = JsonlSessionStore::new(cfg).expect("reopen store");
        let events = block_on(reopened.read_all(&sid)).expect("log must stay readable");
        let seqs: Vec<u64> = events.iter().map(|ev| ev.seq.value()).collect();
        assert_eq!(seqs, vec![0, 1, 2]);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reader_without_lock_never_truncates_in_flight_append() {
        let root = temp_root("unlocked-reader");
        let cfg = JsonlStoreRequest {
            root_dir: root.clone(),
            repair_truncated_tail: Some(true),
        }
        .resolve()
        .expect("resolve store config");
        let writer = JsonlSessionStore::new(cfg.clone()).expect("writer store");
        let reader = JsonlSessionStore::new(cfg).expect("reader store");
        let sid = SessionId::generate();
        block_on(writer.create_session(&sid)).expect("create session");
        block_on(writer.append(&sid, note_event(0))).expect("append seq 0");

        let file_path = root.join(sid.as_str()).join(SESSION_FILE_NAME);
        let mut f = OpenOptions::new()
            .append(true)
            .open(&file_path)
            .expect("open for partial write");
        write!(f, "{{\"seq\":1,\"in_flight\":").expect("write in-flight bytes");
        f.flush().expect("flush in-flight bytes");
        let len_before = fs::metadata(&file_path).expect("metadata").len();

        let events = block_on(reader.read_all(&sid)).expect("unlocked read");
        assert_eq!(events.len(), 1);
        assert_eq!(
            fs::metadata(&file_path).expect("metadata").len(),
            len_before,
            "a reader without the write lock must not truncate another writer's record"
        );

        let _ = fs::remove_dir_all(&root);
    }

    fn temp_root(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "hameo-storage-test-{tag}-{}",
            SessionId::generate()
        ))
    }

    #[test]
    fn creates_appends_and_repairs_truncated_tail() {
        let root = temp_root("tail");
        let cfg = JsonlStoreRequest {
            root_dir: root.clone(),
            repair_truncated_tail: Some(true),
        }
        .resolve()
        .expect("resolve store config");
        let store = JsonlSessionStore::new(cfg).expect("create jsonl store");

        let sid = SessionId::generate();
        block_on(store.create_session(&sid)).expect("create session");
        block_on(store.append(
            &sid,
            SessionEventEnvelope {
                seq: EventSeq::ZERO,
                timestamp_ms: 10,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::AuditOnly,
                ignorable: false,
                payload: SessionEventPayload::SessionCreated {
                    session_id: sid.clone(),
                    approval_mode: None,
                },
            },
        ))
        .expect("append seq 0");

        let file_path = root.join(sid.as_str()).join(SESSION_FILE_NAME);
        let mut f = OpenOptions::new()
            .append(true)
            .open(&file_path)
            .expect("open for partial write");
        write!(f, "{{\"seq\":1,\"partial\":").expect("write truncated tail");
        f.flush().expect("flush truncated tail");

        let recovered = block_on(store.read_all(&sid)).expect("recover valid prefix");
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].seq, EventSeq::ZERO);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn append_is_o1_over_ten_thousand_events() {
        use std::time::Instant;

        let root = temp_root("o1-bench");
        let cfg = JsonlStoreRequest {
            root_dir: root.clone(),
            repair_truncated_tail: Some(false),
        }
        .resolve()
        .expect("resolve store config");
        let store = JsonlSessionStore::new(cfg.clone()).expect("create jsonl store");
        let sid = SessionId::generate();
        block_on(store.create_session(&sid)).expect("create session");

        let mut first_1000 = std::time::Duration::ZERO;
        let mut last_1000 = std::time::Duration::ZERO;
        for seq in 0_u64..10_000 {
            let ev = SessionEventEnvelope {
                seq: EventSeq::new(seq),
                timestamp_ms: 1_000 + seq,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::AuditOnly,
                ignorable: false,
                payload: SessionEventPayload::AuditNote {
                    category: "bench".to_owned(),
                    detail: "fixed-size-audit-entry-for-o1-append-verification".to_owned(),
                },
            };
            let t0 = Instant::now();
            block_on(store.append(&sid, ev)).expect("append event");
            let dt = t0.elapsed();
            if seq < 1_000 {
                first_1000 += dt;
            } else if seq >= 9_000 {
                last_1000 += dt;
            }
        }

        let allowed = first_1000
            .saturating_mul(2)
            .max(std::time::Duration::from_micros(1));
        assert!(
            last_1000 <= allowed,
            "last 1,000 appends took {last_1000:?}, more than 2x first 1,000 ({first_1000:?})"
        );

        let all = block_on(store.read_all(&sid)).expect("read all 10k events");
        assert_eq!(all.len(), 10_000);
        drop(store);

        let reopened = JsonlSessionStore::new(cfg).expect("reopen jsonl store");
        block_on(reopened.append(
            &sid,
            SessionEventEnvelope {
                seq: EventSeq::new(10_000),
                timestamp_ms: 11_000,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::AuditOnly,
                ignorable: false,
                payload: SessionEventPayload::AuditNote {
                    category: "reopen".to_owned(),
                    detail: "appended after reopen".to_owned(),
                },
            },
        ))
        .expect("append seq 10_000 after reopen");
        assert_eq!(
            block_on(reopened.read_all(&sid)).expect("read 10001").len(),
            10_001
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn second_store_instance_gets_session_locked_until_released() {
        use hameo_protocol::ErrorCode;
        use hameo_protocol::ProtocolError;
        use hameo_session::SessionError;

        let root = temp_root("instance-lock");
        let cfg = JsonlStoreRequest {
            root_dir: root.clone(),
            repair_truncated_tail: Some(false),
        }
        .resolve()
        .expect("resolve store config");
        let store_a = JsonlSessionStore::new(cfg.clone()).expect("create store_a");
        let store_b = JsonlSessionStore::new(cfg).expect("create store_b");

        let sid = SessionId::generate();
        block_on(store_a.create_session(&sid)).expect("create session in store_a");
        block_on(store_a.append(
            &sid,
            SessionEventEnvelope {
                seq: EventSeq::ZERO,
                timestamp_ms: 10,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::AuditOnly,
                ignorable: false,
                payload: SessionEventPayload::SessionCreated {
                    session_id: sid.clone(),
                    approval_mode: None,
                },
            },
        ))
        .expect("append seq 0 in store_a");

        // Second independent store instance fails with SessionLocked on write or lock acquire.
        let ev1 = SessionEventEnvelope {
            seq: EventSeq::new(1),
            timestamp_ms: 20,
            schema_version: SchemaVersion::CURRENT,
            visibility: VisibilityScope::AuditOnly,
            ignorable: false,
            payload: SessionEventPayload::AuditNote {
                category: "conflict".to_owned(),
                detail: "should be blocked".to_owned(),
            },
        };
        let err = block_on(store_b.append(&sid, ev1.clone())).expect_err("store_b must be locked");
        assert_eq!(err, SessionError::SessionLocked(sid.clone()));
        let proto: ProtocolError = err.into();
        assert_eq!(proto.code(), ErrorCode::SessionLocked);

        let lock_err = block_on(store_b.acquire_write_lock(&sid))
            .expect_err("store_b acquire_write_lock must fail");
        assert_eq!(lock_err, SessionError::SessionLocked(sid.clone()));

        // Read-only inspection remains available while locked.
        assert_eq!(
            block_on(store_b.read_all(&sid))
                .expect("read_all while locked")
                .len(),
            1
        );

        // Once store_a releases its lock, store_b acquires and appends cleanly.
        block_on(store_a.release_write_lock(&sid)).expect("release lock");
        block_on(store_b.append(&sid, ev1)).expect("store_b appends after release");
        assert_eq!(
            block_on(store_b.read_all(&sid))
                .expect("read_all after release")
                .len(),
            2
        );

        let _ = fs::remove_dir_all(&root);
    }
}
