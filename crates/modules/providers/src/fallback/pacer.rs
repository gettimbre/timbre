//! Pure-std async rate-limit pacer that strictly serializes outbound calls to
//! one host and enforces a minimum gap between the completion of one call and
//! the start of the next.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Mutex, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};
use timbre_kernel::Ctx;

struct PacerState {
    held: bool,
    last_done: Option<Instant>,
    waiters: VecDeque<Waker>,
}

/// Async FIFO mutex paired with a completion timestamp.
pub(super) struct AsyncPacer {
    state: Mutex<PacerState>,
}

impl AsyncPacer {
    pub(super) const fn new() -> Self {
        Self {
            state: Mutex::new(PacerState {
                held: false,
                last_done: None,
                waiters: VecDeque::new(),
            }),
        }
    }

    /// Acquire exclusive access and sleep until at least `min_interval` has
    /// elapsed since the previous guard was released.
    pub(super) async fn acquire_spaced(&self, ctx: &Ctx, min_interval: Duration) -> PacerGuard<'_> {
        let last_done = AcquireFut { pacer: self }.await;
        if let Some(done) = last_done {
            let elapsed = done.elapsed();
            if let Some(remaining) = min_interval.checked_sub(elapsed)
                && !remaining.is_zero()
            {
                ctx.sleep(remaining).await;
            }
        }
        PacerGuard { pacer: self }
    }
}

struct AcquireFut<'a> {
    pacer: &'a AsyncPacer,
}

impl Future for AcquireFut<'_> {
    type Output = Option<Instant>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut guard = self
            .pacer
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !guard.held {
            guard.held = true;
            return Poll::Ready(guard.last_done);
        }
        guard.waiters.push_back(cx.waker().clone());
        Poll::Pending
    }
}

/// RAII turn guard; dropping records `Instant::now()` and wakes the next
/// queued caller so cancelled futures never deadlock the pacer.
pub(super) struct PacerGuard<'a> {
    pacer: &'a AsyncPacer,
}

impl Drop for PacerGuard<'_> {
    fn drop(&mut self) {
        let next = {
            let mut guard = self
                .pacer
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.last_done = Some(Instant::now());
            guard.held = false;
            guard.waiters.pop_front()
        };
        if let Some(waker) = next {
            waker.wake();
        }
    }
}
