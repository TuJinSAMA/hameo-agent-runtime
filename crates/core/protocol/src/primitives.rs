use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

/// Object-safe boxed future alias used across environment-agnostic async capability traits.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Default)]
struct WakerRegistry {
    next_id: u64,
    waiters: BTreeMap<u64, Waker>,
}

#[derive(Debug, Default)]
struct CancelState {
    cancelled: AtomicBool,
    wakers: Mutex<WakerRegistry>,
    children: Mutex<Vec<Weak<CancelState>>>,
}

impl CancelState {
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn cancel_tree(root: &Arc<Self>) {
        let mut stack = vec![Arc::clone(root)];
        while let Some(state) = stack.pop() {
            if state.cancelled.swap(true, Ordering::AcqRel) {
                continue;
            }
            let wakers: Vec<Waker> = {
                let mut registry = state.wakers.lock().unwrap_or_else(PoisonError::into_inner);
                std::mem::take(&mut registry.waiters)
                    .into_values()
                    .collect()
            };
            for waker in wakers {
                waker.wake();
            }

            let children = {
                let mut guard = state
                    .children
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                std::mem::take(&mut *guard)
            };
            for weak in children {
                if let Some(child) = weak.upgrade() {
                    stack.push(child);
                }
            }
        }
    }
}

/// Future resolving when the associated [`CancellationToken`] is cancelled.
#[derive(Debug)]
pub struct CancellationFuture {
    state: Arc<CancelState>,
    waker_id: Option<u64>,
}

impl Future for CancellationFuture {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.state.is_cancelled() {
            return Poll::Ready(());
        }

        let mut registry = this
            .state
            .wakers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if this.state.is_cancelled() {
            if let Some(id) = this.waker_id.take() {
                registry.waiters.remove(&id);
            }
            return Poll::Ready(());
        }

        let id = match this.waker_id {
            Some(existing) => existing,
            None => {
                let id = registry.next_id;
                registry.next_id = registry.next_id.wrapping_add(1);
                this.waker_id = Some(id);
                id
            }
        };
        registry.waiters.insert(id, cx.waker().clone());
        Poll::Pending
    }
}

impl Drop for CancellationFuture {
    fn drop(&mut self) {
        if let Some(id) = self.waker_id.take() {
            let mut registry = self
                .state
                .wakers
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            registry.waiters.remove(&id);
        }
    }
}

/// Cooperative hierarchical cancellation signal propagated from parents to child tasks.
#[derive(Clone, Debug, Default)]
pub struct CancellationToken {
    state: Arc<CancelState>,
}

impl CancellationToken {
    /// Creates an active, uncancelled root token.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a child token that observes cancellation of `self`, while cancelling
    /// the child does not cancel `self`.
    #[must_use]
    pub fn child_token(&self) -> Self {
        let child = Arc::new(CancelState::default());
        if self.is_cancelled() {
            child.cancelled.store(true, Ordering::Release);
            return Self { state: child };
        }

        {
            let mut children = self
                .state
                .children
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            children.retain(|weak| weak.strong_count() > 0);
            children.push(Arc::downgrade(&child));
        }

        if self.is_cancelled() {
            CancelState::cancel_tree(&child);
        }

        Self { state: child }
    }

    /// Marks this token and any derived child tokens as cancelled, waking any active waiters.
    pub fn cancel(&self) {
        CancelState::cancel_tree(&self.state);
    }

    /// Returns `true` when this token or any ancestor token has been cancelled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.state.is_cancelled()
    }

    /// Returns a future that resolves as soon as this token (or an ancestor) is cancelled.
    #[must_use]
    pub fn cancelled(&self) -> CancellationFuture {
        CancellationFuture {
            state: Arc::clone(&self.state),
            waker_id: None,
        }
    }
}

/// Deterministic or wall-clock millisecond time source injected into core orchestration.
pub trait Clock: Send + Sync {
    /// Returns the current timestamp in milliseconds since the Unix epoch.
    fn now_ms(&self) -> u64;
}

/// Wall-clock [`Clock`] backed by [`SystemTime`].
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        u64::try_from(millis).unwrap_or(u64::MAX)
    }
}

/// Deterministic monotonically advancing [`Clock`] for offline replay and unit tests.
#[derive(Debug)]
pub struct MonotonicClock {
    next_ms: AtomicU64,
    step_ms: u64,
}

impl MonotonicClock {
    /// Creates a clock starting at `start_ms` and advancing by `step_ms` on each tick.
    #[must_use]
    pub const fn new(start_ms: u64, step_ms: u64) -> Self {
        Self {
            next_ms: AtomicU64::new(start_ms),
            step_ms,
        }
    }
}

impl Clock for MonotonicClock {
    fn now_ms(&self) -> u64 {
        self.next_ms.fetch_add(self.step_ms, Ordering::Relaxed)
    }
}

/// Outcome returned by a [`Sleeper`] delay operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SleepOutcome {
    /// Requested delay elapsed without cancellation.
    Elapsed,
    /// Delay was aborted early because the associated [`CancellationToken`] was cancelled.
    Cancelled,
}

/// Environment-agnostic async delay seam for deterministic retry and backoff tests.
pub trait Sleeper: Send + Sync {
    /// Suspends execution for up to `duration_ms` milliseconds unless `cancel` triggers first.
    fn sleep_ms<'a>(
        &'a self,
        duration_ms: u64,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, SleepOutcome>;
}

/// Zero-wait [`Sleeper`] for offline unit tests and deterministic simulations.
#[derive(Clone, Copy, Debug, Default)]
pub struct InstantSleeper;

impl Sleeper for InstantSleeper {
    fn sleep_ms<'a>(
        &'a self,
        _duration_ms: u64,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, SleepOutcome> {
        let outcome = if cancel.is_cancelled() {
            SleepOutcome::Cancelled
        } else {
            SleepOutcome::Elapsed
        };
        Box::pin(std::future::ready(outcome))
    }
}

#[cfg(test)]
mod tests {
    use super::CancellationToken;
    use super::Clock;
    use super::MonotonicClock;

    #[test]
    fn parent_cancel_propagates_to_child_but_not_reverse() {
        let root = CancellationToken::new();
        let child_a = root.child_token();
        let child_b = root.child_token();
        let grandchild = child_a.child_token();

        assert!(!root.is_cancelled());
        assert!(!child_a.is_cancelled());
        assert!(!grandchild.is_cancelled());

        child_a.cancel();
        assert!(!root.is_cancelled());
        assert!(!child_b.is_cancelled());
        assert!(child_a.is_cancelled());
        assert!(grandchild.is_cancelled());

        root.cancel();
        assert!(root.is_cancelled());
        assert!(child_b.is_cancelled());
    }

    #[test]
    fn monotonic_clock_advances_deterministically() {
        let clock = MonotonicClock::new(100, 10);
        assert_eq!(clock.now_ms(), 100);
        assert_eq!(clock.now_ms(), 110);
        assert_eq!(clock.now_ms(), 120);
    }

    #[test]
    fn cancelled_future_wakes_child_and_cleans_up_on_drop() {
        use std::sync::Arc;
        use std::sync::PoisonError;
        use std::task::Context;
        use std::task::Poll;
        use std::task::Wake;
        use std::task::Waker;
        use std::thread;

        struct ThreadWaker(thread::Thread);
        impl Wake for ThreadWaker {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }

        let root = CancellationToken::new();
        let child = root.child_token();
        let sibling = root.child_token();

        // Dropping a pending future removes its registered waker cleanly.
        {
            let mut dropped_fut = Box::pin(sibling.cancelled());
            let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
            let mut cx = Context::from_waker(&waker);
            assert_eq!(dropped_fut.as_mut().poll(&mut cx), Poll::Pending);
            let waiters_before = sibling
                .state
                .wakers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .waiters
                .len();
            assert_eq!(waiters_before, 1);
        }
        let waiters_after = sibling
            .state
            .wakers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .waiters
            .len();
        assert_eq!(waiters_after, 0);

        // Cancelling root from another thread wakes the parked child future immediately.
        let root_clone = root.clone();
        let handle = thread::spawn(move || {
            thread::sleep(std::time::Duration::from_millis(10));
            root_clone.cancel();
        });

        let mut fut = Box::pin(child.cancelled());
        let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
        let mut cx = Context::from_waker(&waker);
        loop {
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(()) => break,
                Poll::Pending => thread::park(),
            }
        }
        handle.join().expect("join cancel thread");
        assert!(root.is_cancelled());
        assert!(child.is_cancelled());

        // Creating a child after cancellation sees immediate readiness.
        let post_child = root.child_token();
        assert!(post_child.is_cancelled());
        let mut post_fut = Box::pin(post_child.cancelled());
        assert_eq!(post_fut.as_mut().poll(&mut cx), Poll::Ready(()));
    }

    #[test]
    fn instant_sleeper_respects_cancellation_token() {
        use std::sync::Arc;
        use std::task::Context;
        use std::task::Poll;
        use std::task::Wake;
        use std::task::Waker;
        use std::thread;

        use super::InstantSleeper;
        use super::SleepOutcome;
        use super::Sleeper;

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

        let sleeper = InstantSleeper;
        let active = CancellationToken::new();
        assert_eq!(
            block_on(sleeper.sleep_ms(1_000, &active)),
            SleepOutcome::Elapsed
        );

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert_eq!(
            block_on(sleeper.sleep_ms(1_000, &cancelled)),
            SleepOutcome::Cancelled
        );
    }
}
