use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use hameo_llm::Message;
use hameo_llm::Role;

#[derive(Debug, Default)]
struct SteerState {
    closed: bool,
    queue: VecDeque<Message>,
}

/// Thread-safe FIFO inbox queueing mid-turn user steering messages for step-boundary injection.
#[derive(Clone, Debug, Default)]
pub struct SteerInbox {
    state: Arc<Mutex<SteerState>>,
}

impl SteerInbox {
    /// Creates an open, empty steer inbox.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Enqueues a steering message (normalized to [`Role::User`]).
    ///
    /// Returns `false` if the inbox has already been closed when its turn ended.
    #[must_use]
    pub fn enqueue(&self, mut message: Message) -> bool {
        message.role = Role::User;
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.closed {
            return false;
        }
        guard.queue.push_back(message);
        true
    }

    /// Enqueues a plain-text user steering message.
    ///
    /// Returns `false` if the inbox has already been closed when its turn ended.
    #[must_use]
    pub fn enqueue_text(&self, text: impl Into<String>) -> bool {
        self.enqueue(Message::text(Role::User, text))
    }

    /// Drains all queued steering messages in FIFO arrival order.
    #[must_use]
    pub fn drain(&self) -> Vec<Message> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.queue.drain(..).collect()
    }

    /// Closes the inbox so subsequent [`SteerInbox::enqueue`] attempts return `false`.
    pub fn close(&self) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.closed = true;
    }

    /// Drains queued messages, or closes the inbox when none are queued, under one lock.
    ///
    /// Used at the last step boundary before verification: a message enqueued after this
    /// returns an empty batch is rejected by [`SteerInbox::enqueue`] instead of being
    /// accepted and never injected.
    pub(crate) fn drain_or_close(&self) -> Vec<Message> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.queue.is_empty() {
            guard.closed = true;
            return Vec::new();
        }
        guard.queue.drain(..).collect()
    }

    /// Closes the inbox and returns every message accepted before the close.
    pub(crate) fn close_and_drain(&self) -> Vec<Message> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.closed = true;
        guard.queue.drain(..).collect()
    }

    /// Reopens an inbox closed by [`SteerInbox::drain_or_close`] when the turn keeps running.
    pub(crate) fn reopen(&self) {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.closed = false;
    }

    /// Returns `true` once the inbox has been closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.closed
    }

    /// Returns the number of queued steering messages currently awaiting drain.
    #[must_use]
    pub fn pending_len(&self) -> usize {
        let guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        guard.queue.len()
    }
}

pub(crate) struct SteerCloseGuard<'a>(pub(crate) Option<&'a SteerInbox>);

impl Drop for SteerCloseGuard<'_> {
    fn drop(&mut self) {
        if let Some(inbox) = self.0 {
            inbox.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use hameo_llm::Message;
    use hameo_llm::Role;

    use super::SteerCloseGuard;
    use super::SteerInbox;

    #[test]
    fn enqueues_fifo_normalizes_role_and_rejects_after_close() {
        let inbox = SteerInbox::new();
        assert_eq!(inbox.pending_len(), 0);
        assert!(!inbox.is_closed());

        assert!(inbox.enqueue(Message::text(Role::Developer, "first")));
        assert!(inbox.enqueue_text("second"));
        assert_eq!(inbox.pending_len(), 2);

        let drained = inbox.drain();
        assert_eq!(
            drained,
            vec![
                Message::text(Role::User, "first"),
                Message::text(Role::User, "second"),
            ]
        );
        assert_eq!(inbox.pending_len(), 0);

        {
            let _guard = SteerCloseGuard(Some(&inbox));
        }
        assert!(inbox.is_closed());
        assert!(!inbox.enqueue_text("too late"));
    }

    #[test]
    fn drain_or_close_never_leaves_an_accepted_message_behind() {
        let inbox = SteerInbox::new();
        assert!(inbox.enqueue_text("queued"));
        assert_eq!(inbox.drain_or_close().len(), 1);
        assert!(!inbox.is_closed(), "a non-empty drain keeps the inbox open");

        assert!(inbox.drain_or_close().is_empty());
        assert!(inbox.is_closed());
        assert!(!inbox.enqueue_text("after final boundary"));

        inbox.reopen();
        assert!(inbox.enqueue_text("repair step"));
        assert_eq!(inbox.close_and_drain().len(), 1);
        assert!(inbox.is_closed());
        assert!(!inbox.enqueue_text("after close"));
    }
}
