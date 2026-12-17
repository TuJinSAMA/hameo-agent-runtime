use std::collections::BTreeMap;
use std::sync::RwLock;

use hameo_protocol::BoxFuture;
use hameo_protocol::ErrorCode;
use hameo_protocol::EventSeq;
use hameo_protocol::FailureKind;
use hameo_protocol::ProtocolError;
use hameo_protocol::SessionId;
use thiserror::Error;

use crate::event::SchemaVersion;
use crate::event::SessionEventEnvelope;

/// Module-local error type for session log storage and sequencing invariants.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum SessionError {
    #[error("session `{0}` already exists")]
    SessionAlreadyExists(SessionId),

    #[error("session `{0}` not found")]
    SessionNotFound(SessionId),

    #[error("session `{0}` is locked by another writer")]
    SessionLocked(SessionId),

    #[error("non-contiguous event sequence: expected {expected}, got {actual}")]
    NonContiguousSequence {
        expected: EventSeq,
        actual: EventSeq,
    },

    #[error("unsupported session schema version {found} (max supported: {max_supported})")]
    UnsupportedSchemaVersion { found: u32, max_supported: u32 },

    #[error("session storage error: {0}")]
    Storage(String),
}

impl From<SessionError> for ProtocolError {
    fn from(err: SessionError) -> Self {
        match err {
            SessionError::SessionAlreadyExists(_) | SessionError::NonContiguousSequence { .. } => {
                Self::Boundary {
                    code: ErrorCode::Conflict,
                    kind: FailureKind::StateTransitionViolation,
                    message: err.to_string(),
                }
            }
            SessionError::SessionNotFound(_) => Self::Boundary {
                code: ErrorCode::NotFound,
                kind: FailureKind::InvalidInput,
                message: err.to_string(),
            },
            SessionError::SessionLocked(_) => Self::Boundary {
                code: ErrorCode::SessionLocked,
                kind: FailureKind::Retryable,
                message: err.to_string(),
            },
            SessionError::UnsupportedSchemaVersion { .. } | SessionError::Storage(_) => {
                Self::Boundary {
                    code: ErrorCode::StorageFailure,
                    kind: FailureKind::NonRetryable,
                    message: err.to_string(),
                }
            }
        }
    }
}

/// Persistence seam for append-only session event logs.
///
/// Implementations manage their own interior synchronization and must enforce
/// contiguous zero-based [`EventSeq`] ordering and reject schema versions newer
/// than [`SchemaVersion::CURRENT`].
pub trait SessionStore: Send + Sync {
    /// Initializes an empty session log for `session_id`.
    ///
    /// # Errors
    /// Returns [`SessionError::SessionAlreadyExists`] if `session_id` is already present.
    fn create_session<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<(), SessionError>>;

    /// Appends one validated event to `session_id`.
    ///
    /// # Errors
    /// Returns [`SessionError::NonContiguousSequence`] or [`SessionError::UnsupportedSchemaVersion`]
    /// if invariants are violated.
    fn append<'a>(
        &'a self,
        session_id: &'a SessionId,
        event: SessionEventEnvelope,
    ) -> BoxFuture<'a, Result<(), SessionError>>;

    /// Reads all committed events for `session_id` in ascending sequence order.
    ///
    /// # Errors
    /// Returns [`SessionError::SessionNotFound`] if the session does not exist.
    fn read_all<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<Vec<SessionEventEnvelope>, SessionError>>;

    /// Lists known session identifiers.
    ///
    /// # Errors
    /// Returns [`SessionError::Storage`] on backend failure.
    fn list_sessions(&self) -> BoxFuture<'_, Result<Vec<SessionId>, SessionError>>;

    /// Optionally acquires an exclusive cross-process write lock for `session_id`.
    ///
    /// Implementations without OS-level lock files treat this as a no-op.
    ///
    /// # Errors
    /// Returns [`SessionError::SessionLocked`] if another writer holds the lock, or
    /// [`SessionError::SessionNotFound`] / [`SessionError::Storage`] on backend errors.
    fn acquire_write_lock<'a>(
        &'a self,
        _session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<(), SessionError>> {
        Box::pin(std::future::ready(Ok(())))
    }

    /// Releases any previously acquired exclusive write lock held for `session_id`.
    ///
    /// # Errors
    /// Returns [`SessionError::Storage`] if releasing the lock fails.
    fn release_write_lock<'a>(
        &'a self,
        _session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<(), SessionError>> {
        Box::pin(std::future::ready(Ok(())))
    }
}

/// Deterministic in-memory [`SessionStore`] used for unit tests and ephemeral runs.
#[derive(Debug, Default)]
pub struct InMemorySessionStore {
    sessions: RwLock<BTreeMap<SessionId, Vec<SessionEventEnvelope>>>,
}

impl InMemorySessionStore {
    /// Creates an empty in-memory session store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl SessionStore for InMemorySessionStore {
    fn create_session<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<(), SessionError>> {
        let res = {
            match self.sessions.write() {
                Ok(mut guard) => {
                    if guard.contains_key(session_id) {
                        Err(SessionError::SessionAlreadyExists(session_id.clone()))
                    } else {
                        guard.insert(session_id.clone(), Vec::new());
                        Ok(())
                    }
                }
                Err(_) => Err(SessionError::Storage(
                    "in-memory session store write lock poisoned".to_owned(),
                )),
            }
        };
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
            let mut guard = self.sessions.write().map_err(|_| {
                SessionError::Storage("in-memory session store write lock poisoned".to_owned())
            })?;
            let log = guard
                .get_mut(session_id)
                .ok_or_else(|| SessionError::SessionNotFound(session_id.clone()))?;
            let expected = EventSeq::new(u64::try_from(log.len()).map_err(|_| {
                SessionError::Storage("session log length exceeded u64::MAX".to_owned())
            })?);
            if event.seq != expected {
                return Err(SessionError::NonContiguousSequence {
                    expected,
                    actual: event.seq,
                });
            }
            log.push(event);
            Ok(())
        })();
        Box::pin(std::future::ready(res))
    }

    fn read_all<'a>(
        &'a self,
        session_id: &'a SessionId,
    ) -> BoxFuture<'a, Result<Vec<SessionEventEnvelope>, SessionError>> {
        let res = (|| {
            let guard = self.sessions.read().map_err(|_| {
                SessionError::Storage("in-memory session store read lock poisoned".to_owned())
            })?;
            guard
                .get(session_id)
                .cloned()
                .ok_or_else(|| SessionError::SessionNotFound(session_id.clone()))
        })();
        Box::pin(std::future::ready(res))
    }

    fn list_sessions(&self) -> BoxFuture<'_, Result<Vec<SessionId>, SessionError>> {
        let res = match self.sessions.read() {
            Ok(guard) => Ok(guard.keys().cloned().collect()),
            Err(_) => Err(SessionError::Storage(
                "in-memory session store read lock poisoned".to_owned(),
            )),
        };
        Box::pin(std::future::ready(res))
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

    use hameo_llm::Message;
    use hameo_llm::Role;
    use hameo_protocol::EventSeq;
    use hameo_protocol::SessionId;

    use super::InMemorySessionStore;
    use super::SessionError;
    use super::SessionStore;
    use crate::event::SchemaVersion;
    use crate::event::SessionEventEnvelope;
    use crate::event::SessionEventPayload;
    use crate::event::VisibilityScope;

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

    #[test]
    fn enforces_contiguous_sequence_numbers() {
        let store = InMemorySessionStore::new();
        let sid = SessionId::generate();
        block_on(store.create_session(&sid)).expect("create session");

        let ev0 = SessionEventEnvelope {
            seq: EventSeq::ZERO,
            timestamp_ms: 1,
            schema_version: SchemaVersion::CURRENT,
            visibility: VisibilityScope::AuditOnly,
            ignorable: false,
            payload: SessionEventPayload::SessionCreated {
                session_id: sid.clone(),
                approval_mode: None,
            },
        };
        block_on(store.append(&sid, ev0)).expect("append seq 0");

        let bad_ev = SessionEventEnvelope {
            seq: EventSeq::new(2),
            timestamp_ms: 2,
            schema_version: SchemaVersion::CURRENT,
            visibility: VisibilityScope::ModelEligible,
            ignorable: false,
            payload: SessionEventPayload::UserInput {
                message: Message::text(Role::User, "hello"),
                turn_id: None,
                source: None,
            },
        };
        assert_eq!(
            block_on(store.append(&sid, bad_ev)),
            Err(SessionError::NonContiguousSequence {
                expected: EventSeq::new(1),
                actual: EventSeq::new(2),
            })
        );
    }
}
