use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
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

/// Append-only versioned JSONL implementation of [`SessionStore`].
#[derive(Debug, Clone)]
pub struct JsonlSessionStore {
    config: JsonlStoreConfig,
    io_lock: Arc<Mutex<()>>,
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
            io_lock: Arc::new(Mutex::new(())),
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

    fn read_and_validate(
        &self,
        session_id: &SessionId,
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

impl SessionStore for JsonlSessionStore {
    fn create_session<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<(), SessionError>> {
        let res = (|| {
            let _guard = self.io_lock.lock().map_err(|_| {
                SessionError::Storage("jsonl session store mutex poisoned".to_owned())
            })?;
            let dir = self.session_dir(session_id)?;
            let path = dir.join(SESSION_FILE_NAME);
            if path.exists() {
                return Err(SessionError::SessionAlreadyExists(session_id.clone()));
            }
            fs::create_dir_all(&dir).map_err(|err| SessionError::Storage(err.to_string()))?;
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
            let _guard = self.io_lock.lock().map_err(|_| {
                SessionError::Storage("jsonl session store mutex poisoned".to_owned())
            })?;
            let existing = self.read_and_validate(session_id)?;
            let expected = EventSeq::new(
                u64::try_from(existing.len())
                    .map_err(|_| SessionError::Storage("event count overflow".to_owned()))?,
            );
            if event.seq != expected {
                return Err(SessionError::NonContiguousSequence {
                    expected,
                    actual: event.seq,
                });
            }
            let path = self.session_file_path(session_id)?;
            let mut file = OpenOptions::new()
                .append(true)
                .open(&path)
                .map_err(|err| SessionError::Storage(err.to_string()))?;
            let encoded = serde_json::to_string(&event)
                .map_err(|err| SessionError::Storage(err.to_string()))?;
            writeln!(file, "{encoded}").map_err(|err| SessionError::Storage(err.to_string()))?;
            file.flush()
                .map_err(|err| SessionError::Storage(err.to_string()))?;
            Ok(())
        })();
        Box::pin(std::future::ready(res))
    }

    fn read_all<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<Vec<SessionEventEnvelope>, SessionError>> {
        let res = (|| {
            let _guard = self.io_lock.lock().map_err(|_| {
                SessionError::Storage("jsonl session store mutex poisoned".to_owned())
            })?;
            self.read_and_validate(session_id)
        })();
        Box::pin(std::future::ready(res))
    }

    fn list_sessions(&self) -> BoxFuture<'_, Result<Vec<SessionId>, SessionError>> {
        let res = (|| {
            let _guard = self.io_lock.lock().map_err(|_| {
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
}
