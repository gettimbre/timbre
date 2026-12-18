//! One playing station: its phase, current title and listener queues, and the
//! listener body that drains one queue.

use crate::failures::RadioFailure;
use crate::hub::Hub;
use crate::log_events;
use std::collections::{HashMap, VecDeque};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use timbre_kernel::http::Chunks;
use timbre_kernel::{Ctx, Fallible, log};

#[derive(Clone, Debug)]
enum Phase {
    Connecting,
    Live(String),
    Failed(RadioFailure),
    Ended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Closed {
    Ended,
    Lagged,
}

#[derive(Default)]
struct Slot {
    queue: VecDeque<Arc<[u8]>>,
    queued: usize,
    waker: Option<Waker>,
    closed: Option<Closed>,
}

struct LiveState {
    phase: Phase,
    listeners: HashMap<u64, Slot>,
    next_listener: u64,
    title: Option<String>,
    waiters: Vec<Waker>,
    upstream: Option<Waker>,
    stop_waiters: HashMap<u64, Waker>,
    next_stop_waiter: u64,
    leaves: u64,
}

/// Registered stop-waiter slot removed automatically when the wait future ends.
pub(crate) struct StopWaiter<'a> {
    live: &'a Live,
    id: u64,
}

impl StopWaiter<'_> {
    pub(crate) fn poll_stop(&self, waker: &Waker) -> bool {
        let mut state = lock(&self.live.state);
        if self.live.stopped() {
            return true;
        }
        let slot = state.stop_waiters.get_mut(&self.id);
        match slot {
            Some(existing) if existing.will_wake(waker) => {}
            _ => {
                state.stop_waiters.insert(self.id, waker.clone());
            }
        }
        false
    }
}

impl Drop for StopWaiter<'_> {
    fn drop(&mut self) {
        lock(&self.live.state).stop_waiters.remove(&self.id);
    }
}

/// One station with a running upstream task.
pub(crate) struct Live {
    pub(crate) station: String,
    pub(crate) url: String,
    stop: AtomicBool,
    state: Mutex<LiveState>,
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn wake_all(wakers: Vec<Waker>) {
    for waker in wakers {
        waker.wake();
    }
}

impl Live {
    pub(crate) fn new(station: &str, url: &str) -> Self {
        Self {
            station: station.to_owned(),
            url: url.to_owned(),
            stop: AtomicBool::new(false),
            state: Mutex::new(LiveState {
                phase: Phase::Connecting,
                listeners: HashMap::new(),
                next_listener: 0,
                title: None,
                waiters: Vec::new(),
                upstream: None,
                stop_waiters: HashMap::new(),
                next_stop_waiter: 0,
                leaves: 0,
            }),
        }
    }

    /// Add a listener slot unless `cap` listeners are attached already.
    pub(crate) fn add_listener(&self, cap: usize) -> Option<u64> {
        let mut state = lock(&self.state);
        if state.listeners.len() >= cap {
            return None;
        }
        let id = state.next_listener;
        state.next_listener += 1;
        state.listeners.insert(id, Slot::default());
        Some(id)
    }

    /// No listener is attached and none left after the leave numbered `leaves`.
    pub(crate) fn idle_since(&self, leaves: u64) -> bool {
        let state = lock(&self.state);
        state.listeners.is_empty() && state.leaves == leaves
    }

    pub(crate) fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Ask the upstream task and any lingering stop waiters to stop and wake them.
    pub(crate) fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
        let wakers = {
            let mut state = lock(&self.state);
            let mut wakers = Vec::with_capacity(state.stop_waiters.len() + 1);
            wakers.extend(state.upstream.take());
            wakers.extend(state.stop_waiters.drain().map(|(_, w)| w));
            wakers
        };
        wake_all(wakers);
    }

    /// Reserve an independent stop-waiter slot so concurrent pauses do not
    /// overwrite the upstream task's waker.
    pub(crate) fn register_stop(&self) -> StopWaiter<'_> {
        let mut state = lock(&self.state);
        let id = state.next_stop_waiter;
        state.next_stop_waiter += 1;
        StopWaiter { live: self, id }
    }

    /// Whether a stop was requested; otherwise remember `waker` so a later
    /// [`Live::request_stop`] wakes the upstream task.
    pub(crate) fn poll_stop(&self, waker: &Waker) -> bool {
        let mut state = lock(&self.state);
        if self.stopped() {
            return true;
        }
        state.upstream = Some(waker.clone());
        false
    }

    /// The upstream answered: listeners may start.
    pub(crate) fn set_live(&self, content_type: &str) {
        let waiters = {
            let mut state = lock(&self.state);
            state.phase = Phase::Live(content_type.to_owned());
            std::mem::take(&mut state.waiters)
        };
        wake_all(waiters);
    }

    /// End the station: waiting joiners get `failure` (or a plain end), and
    /// listeners end after draining what is already queued.
    pub(crate) fn finish(&self, failure: Option<RadioFailure>) {
        let wakers = {
            let mut state = lock(&self.state);
            if matches!(state.phase, Phase::Connecting) {
                state.phase = failure.map_or(Phase::Ended, Phase::Failed);
            } else {
                state.phase = Phase::Ended;
            }
            let mut wakers = std::mem::take(&mut state.waiters);
            for slot in state.listeners.values_mut() {
                slot.closed.get_or_insert(Closed::Ended);
                wakers.extend(slot.waker.take());
            }
            wakers
        };
        wake_all(wakers);
    }

    /// Queue `audio` for every listener; a listener whose queue would exceed
    /// `cap` bytes is closed and its queue freed. Returns how many were closed.
    pub(crate) fn broadcast(&self, audio: &[u8], cap: usize) -> usize {
        if audio.is_empty() {
            return 0;
        }
        let shared: Arc<[u8]> = Arc::from(audio);
        let mut lagged = 0;
        let wakers: Vec<Waker> = {
            let mut state = lock(&self.state);
            let mut wakers = Vec::new();
            for slot in state.listeners.values_mut() {
                if slot.closed.is_some() {
                    continue;
                }
                if slot.queued.saturating_add(shared.len()) > cap {
                    slot.closed = Some(Closed::Lagged);
                    slot.queue.clear();
                    slot.queued = 0;
                    lagged += 1;
                } else {
                    slot.queued += shared.len();
                    slot.queue.push_back(Arc::clone(&shared));
                }
                wakers.extend(slot.waker.take());
            }
            wakers
        };
        wake_all(wakers);
        lagged
    }

    /// Record `title`; `true` when it differs from the previous one.
    pub(crate) fn set_title(&self, title: String) -> bool {
        let mut state = lock(&self.state);
        if state.title.as_deref() == Some(title.as_str()) {
            return false;
        }
        state.title = Some(title);
        true
    }

    pub(crate) fn title(&self) -> Option<String> {
        lock(&self.state).title.clone()
    }

    pub(crate) fn listener_count(&self) -> usize {
        lock(&self.state).listeners.len()
    }

    pub(crate) fn is_streaming(&self) -> bool {
        matches!(lock(&self.state).phase, Phase::Live(_))
    }

    /// Resolve with the content type once the upstream is live, or with the
    /// failure that ended the first connection.
    pub(crate) fn poll_ready(&self, cx: &Context<'_>) -> Poll<Fallible<String>> {
        let mut state = lock(&self.state);
        match &state.phase {
            Phase::Live(content_type) => Poll::Ready(Ok(content_type.clone())),
            Phase::Failed(failure) => Poll::Ready(Err(failure.clone().boxed())),
            Phase::Ended => Poll::Ready(Err(RadioFailure::NotFound.boxed())),
            Phase::Connecting => {
                if !state.waiters.iter().any(|w| w.will_wake(cx.waker())) {
                    state.waiters.push(cx.waker().clone());
                }
                Poll::Pending
            }
        }
    }
}

/// One listener's view of a live station; dropping it detaches the listener.
pub(crate) struct Listener {
    hub: Arc<Hub>,
    live: Arc<Live>,
    id: u64,
    ctx: Ctx,
    bytes: u64,
    failed: bool,
}

impl Listener {
    pub(crate) fn new(hub: Arc<Hub>, live: Arc<Live>, id: u64, ctx: Ctx) -> Self {
        Self {
            hub,
            live,
            id,
            ctx,
            bytes: 0,
            failed: false,
        }
    }

    pub(crate) fn live(&self) -> &Arc<Live> {
        &self.live
    }

    pub(crate) fn mark_failed(&mut self) {
        self.failed = true;
    }
}

impl Chunks for Listener {
    fn poll_chunk(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Fallible<Vec<u8>>>> {
        let this = self.get_mut();
        let mut state = lock(&this.live.state);
        let Some(slot) = state.listeners.get_mut(&this.id) else {
            return Poll::Ready(None);
        };
        if let Some(chunk) = slot.queue.pop_front() {
            slot.queued -= chunk.len();
            drop(state);
            this.bytes += u64::try_from(chunk.len()).unwrap_or(u64::MAX);
            return Poll::Ready(Some(Ok(chunk.to_vec())));
        }
        match slot.closed {
            Some(Closed::Lagged) => {
                slot.closed = Some(Closed::Ended);
                drop(state);
                this.failed = true;
                Poll::Ready(Some(Err(RadioFailure::ListenerLagged.boxed())))
            }
            Some(Closed::Ended) => Poll::Ready(None),
            None => {
                slot.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let (remaining, leaves) = {
            let mut state = lock(&self.live.state);
            state.listeners.remove(&self.id);
            state.leaves += 1;
            (state.listeners.len(), state.leaves)
        };
        self.hub.listener_left();
        let user = self
            .ctx
            .principal()
            .map_or_else(String::new, |p| p.user().as_str().to_owned());
        let reason = if self.failed { "dropped" } else { "left" };
        log!(
            self.ctx,
            info,
            log_events::LISTENER_LEFT,
            station = self.live.station.as_str(),
            user = user.as_str(),
            reason = reason,
            bytes = self.bytes,
            listeners = remaining
        );
        if remaining == 0 && !self.live.stopped() {
            crate::upstream::schedule_linger(&self.ctx, &self.hub, &self.live, leaves);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::task::Wake;

    struct CountingWake(AtomicUsize);

    impl Wake for CountingWake {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn poll_ready_deduplicates_wakers_and_stop_waiter_cleans_up() {
        let live = Live::new("s", "https://example.invalid/s");
        let hits = Arc::new(CountingWake(AtomicUsize::new(0)));
        let w = Waker::from(Arc::clone(&hits));
        let cx = Context::from_waker(&w);
        assert!(matches!(live.poll_ready(&cx), Poll::Pending));
        assert!(matches!(live.poll_ready(&cx), Poll::Pending));
        assert_eq!(lock(&live.state).waiters.len(), 1);
        let reg = live.register_stop();
        assert!(!reg.poll_stop(&w));
        assert_eq!(lock(&live.state).stop_waiters.len(), 1);
        drop(reg);
        assert_eq!(lock(&live.state).stop_waiters.len(), 0);
        live.set_live("audio/mpeg");
        assert_eq!(hits.0.load(Ordering::Relaxed), 1);
    }
}
