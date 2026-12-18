//! Concurrent fan-out combinator with per-source error and timeout isolation.
//!
//! Pure `std::future::poll_fn` implementation requiring no extra workspace
//! dependencies: every source runs simultaneously and any slow or failing
//! provider degrades gracefully without blocking or failing the rest.

use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::task::Poll;
use std::time::{Duration, Instant};
use timbre_edge_fetch::failures as fetch_fail;
use timbre_edge_plugin::failures as plugin_fail;
use timbre_kernel::providers::{UnifiedSourceState, UnifiedSourceStatus};
use timbre_kernel::{Ctx, Failure, Fallible};

/// Outcome of polling one source task during unified search fan-out.
pub(crate) struct SourceOutcome<T> {
    pub(crate) source: String,
    pub(crate) items: Vec<T>,
    pub(crate) status: UnifiedSourceStatus,
}

/// Drive every future in `tasks` concurrently to completion, preserving input order.
pub(crate) async fn join_all<F, T>(tasks: Vec<F>) -> Vec<T>
where
    F: Future<Output = T>,
{
    let mut running: Vec<Option<Pin<Box<F>>>> =
        tasks.into_iter().map(|f| Some(Box::pin(f))).collect();
    let mut done: Vec<Option<T>> = (0..running.len()).map(|_| None).collect();

    poll_fn(|cx| {
        let mut all_ready = true;
        for (slot, out) in running.iter_mut().zip(done.iter_mut()) {
            if let Some(fut) = slot {
                match fut.as_mut().poll(cx) {
                    Poll::Ready(val) => {
                        *out = Some(val);
                        *slot = None;
                    }
                    Poll::Pending => {
                        all_ready = false;
                    }
                }
            }
        }
        if all_ready {
            Poll::Ready(done.iter_mut().filter_map(Option::take).collect())
        } else {
            Poll::Pending
        }
    })
    .await
}

/// Execute one source search future with a hard wall-clock deadline so a
/// stalled provider never delays or drops partial results from faster sources.
pub(crate) async fn run_source_within<T, F>(
    ctx: &Ctx,
    source: String,
    source_name: String,
    timeout: Duration,
    fut: F,
) -> SourceOutcome<T>
where
    F: Future<Output = Fallible<Vec<T>>>,
{
    let started = Instant::now();
    let mut work = Box::pin(fut);
    let mut sleep = ctx.sleep(timeout);
    let outcome = poll_fn(|cx| {
        if let Poll::Ready(result) = work.as_mut().poll(cx) {
            return Poll::Ready(Some(result));
        }
        if sleep.as_mut().poll(cx).is_ready() {
            return Poll::Ready(None);
        }
        Poll::Pending
    })
    .await;
    drop(work);
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match outcome {
        Some(Ok(items)) => {
            let item_count = items.len();
            SourceOutcome {
                status: UnifiedSourceStatus {
                    source: source.clone(),
                    source_name,
                    state: UnifiedSourceState::Ok,
                    item_count,
                    elapsed_ms,
                    error: None,
                },
                source,
                items,
            }
        }
        Some(Err(failure)) => {
            let state = classify_failure(&*failure);
            let code = failure.code().as_str().to_owned();
            SourceOutcome {
                status: UnifiedSourceStatus {
                    source: source.clone(),
                    source_name,
                    state,
                    item_count: 0,
                    elapsed_ms,
                    error: Some(code),
                },
                source,
                items: Vec::new(),
            }
        }
        None => SourceOutcome {
            status: UnifiedSourceStatus {
                source: source.clone(),
                source_name,
                state: UnifiedSourceState::TimedOut,
                item_count: 0,
                elapsed_ms,
                error: Some(plugin_fail::TIMEOUT.as_str().to_owned()),
            },
            source,
            items: Vec::new(),
        },
    }
}

/// Execute one source search future, capturing elapsed time, item counts, and
/// non-fatal timeout/failure classification.
#[cfg(test)]
pub(crate) async fn run_source<T, F>(
    source: String,
    source_name: String,
    fut: F,
) -> SourceOutcome<T>
where
    F: Future<Output = Fallible<Vec<T>>>,
{
    let started = Instant::now();
    let result = fut.await;
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match result {
        Ok(items) => {
            let item_count = items.len();
            SourceOutcome {
                status: UnifiedSourceStatus {
                    source: source.clone(),
                    source_name,
                    state: UnifiedSourceState::Ok,
                    item_count,
                    elapsed_ms,
                    error: None,
                },
                source,
                items,
            }
        }
        Err(failure) => {
            let state = classify_failure(&*failure);
            let code = failure.code().as_str().to_owned();
            SourceOutcome {
                status: UnifiedSourceStatus {
                    source: source.clone(),
                    source_name,
                    state,
                    item_count: 0,
                    elapsed_ms,
                    error: Some(code),
                },
                source,
                items: Vec::new(),
            }
        }
    }
}

/// Classify a provider search failure into `TimedOut` vs `Failed`.
pub(crate) fn classify_failure(failure: &dyn Failure) -> UnifiedSourceState {
    let code = failure.code();
    if code == plugin_fail::TIMEOUT || code == fetch_fail::TIMEOUT {
        UnifiedSourceState::TimedOut
    } else {
        UnifiedSourceState::Failed
    }
}

/// Drive two heterogeneous futures concurrently to completion.
pub(crate) async fn join_two<F1, F2, T1, T2>(f1: F1, f2: F2) -> (T1, T2)
where
    F1: Future<Output = T1>,
    F2: Future<Output = T2>,
{
    let mut p1 = Box::pin(f1);
    let mut p2 = Box::pin(f2);
    let mut o1: Option<T1> = None;
    let mut o2: Option<T2> = None;
    poll_fn(|cx| {
        if o1.is_none()
            && let Poll::Ready(v) = p1.as_mut().poll(cx)
        {
            o1 = Some(v);
        }
        if o2.is_none()
            && let Poll::Ready(v) = p2.as_mut().poll(cx)
        {
            o2 = Some(v);
        }
        if o1.is_some()
            && o2.is_some()
            && let (Some(v1), Some(v2)) = (o1.take(), o2.take())
        {
            return Poll::Ready((v1, v2));
        }
        Poll::Pending
    })
    .await
}

/// Build an optional non-fatal degradation notice from per-source statuses.
pub(crate) fn degraded_summary(statuses: &[UnifiedSourceStatus]) -> Option<String> {
    let mut notes = Vec::new();
    for st in statuses {
        match st.state {
            UnifiedSourceState::TimedOut => notes.push(format!("{} timed out", st.source_name)),
            UnifiedSourceState::Failed => notes.push(format!("{} unavailable", st.source_name)),
            UnifiedSourceState::Skipped => match st.error.as_deref() {
                Some("starting") => notes.push(format!("{} starting", st.source_name)),
                Some("degraded" | "failed") => {
                    notes.push(format!("{} unavailable", st.source_name));
                }
                _ => {}
            },
            UnifiedSourceState::Ok => {}
        }
    }
    (!notes.is_empty()).then(|| notes.join("; "))
}
