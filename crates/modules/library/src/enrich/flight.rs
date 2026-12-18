//! Std-only async single-flight deduplicator for cover art lookups.

use crate::failures::LibraryFailure;
use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::hash::Hash;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};
use timbre_kernel::{BoxFuture, Ctx, Failure, FailureCode, Fallible};

#[derive(Clone)]
struct SharedFailure(Arc<dyn Failure>);

impl fmt::Debug for SharedFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.0, f)
    }
}

impl Failure for SharedFailure {
    fn code(&self) -> FailureCode {
        self.0.code()
    }

    fn status(&self) -> u16 {
        self.0.status()
    }

    fn public_message(&self) -> &str {
        self.0.public_message()
    }
}

struct SlotState<V> {
    outcome: Option<Result<V, SharedFailure>>,
    wakers: Vec<Waker>,
}

struct Slot<V> {
    state: Mutex<SlotState<V>>,
}

impl<V> Slot<V> {
    fn new() -> Self {
        Self {
            state: Mutex::new(SlotState {
                outcome: None,
                wakers: Vec::new(),
            }),
        }
    }

    fn finish(&self, outcome: Result<V, SharedFailure>) {
        let wakers = {
            let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.outcome.is_none() {
                guard.outcome = Some(outcome);
            }
            std::mem::take(&mut guard.wakers)
        };
        for waker in wakers {
            waker.wake();
        }
    }
}

struct Wait<V> {
    slot: Arc<Slot<V>>,
}

impl<V: Clone + Send> Future for Wait<V> {
    type Output = Fallible<V>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut guard = self
            .slot
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(result) = &guard.outcome {
            return Poll::Ready(match result {
                Ok(val) => Ok(val.clone()),
                Err(err) => Err(Box::new(err.clone())),
            });
        }
        guard.wakers.push(cx.waker().clone());
        Poll::Pending
    }
}

struct CleanupGuard<K: Eq + Hash + Clone + Send + Sync + 'static, V: Send + Sync + 'static> {
    map: Arc<Mutex<HashMap<K, Arc<Slot<V>>>>>,
    key: K,
    slot: Arc<Slot<V>>,
    completed: bool,
}

impl<K: Eq + Hash + Clone + Send + Sync + 'static, V: Send + Sync + 'static> Drop
    for CleanupGuard<K, V>
{
    fn drop(&mut self) {
        if !self.completed {
            self.map
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&self.key);
            let err: Arc<dyn Failure> = Arc::from(LibraryFailure::NotConfigured.boxed());
            self.slot.finish(Err(SharedFailure(err)));
        }
    }
}

/// Coalesces concurrent async cover art lookups sharing the same key.
pub(crate) struct SingleFlight<K, V> {
    inflight: Arc<Mutex<HashMap<K, Arc<Slot<V>>>>>,
}

impl<K, V> Default for SingleFlight<K, V> {
    fn default() -> Self {
        Self {
            inflight: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

impl<K, V> SingleFlight<K, V>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    pub(crate) fn run<F>(&self, ctx: &Ctx, key: K, make_future: F) -> BoxFuture<Fallible<V>>
    where
        F: FnOnce() -> BoxFuture<Fallible<V>>,
    {
        let mut map = self.inflight.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = map.get(&key) {
            let slot = Arc::clone(existing);
            drop(map);
            return Box::pin(Wait { slot });
        }
        let slot = Arc::new(Slot::new());
        map.insert(key.clone(), Arc::clone(&slot));
        drop(map);

        let fut = make_future();
        let map_ref = Arc::clone(&self.inflight);
        let slot_for_leader = Arc::clone(&slot);
        ctx.spawn(Box::pin(async move {
            let mut guard = CleanupGuard {
                map: Arc::clone(&map_ref),
                key: key.clone(),
                slot: Arc::clone(&slot_for_leader),
                completed: false,
            };
            let result = fut.await;
            map_ref
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&key);
            guard.completed = true;
            slot_for_leader.finish(result.map_err(|err| SharedFailure(Arc::from(err))));
        }));

        Box::pin(Wait { slot })
    }
}
