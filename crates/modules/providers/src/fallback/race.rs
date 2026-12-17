//! Ordered concurrent search combinator for fallback resolution.

use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::task::Poll;

/// Runs every search at once and answers with the first hit in list order:
/// a later provider that finishes sooner waits for the ones before it, and
/// the searches after the answer are dropped. Without a hit, every miss in
/// list order.
pub(super) async fn first_in_order<F, T, E>(searches: Vec<F>) -> Result<T, Vec<E>>
where
    F: Future<Output = Result<T, E>>,
{
    let mut running: Vec<Option<Pin<Box<F>>>> =
        searches.into_iter().map(|f| Some(Box::pin(f))).collect();
    let mut outcomes: Vec<Option<Result<T, E>>> = running.iter().map(|_| None).collect();
    poll_fn(|cx| {
        for (slot, outcome) in running.iter_mut().zip(outcomes.iter_mut()) {
            if let Some(search) = slot
                && let Poll::Ready(found) = search.as_mut().poll(cx)
            {
                *outcome = Some(found);
                *slot = None;
            }
        }
        for outcome in &mut outcomes {
            match outcome {
                None => return Poll::Pending,
                Some(Ok(_)) => {
                    if let Some(Ok(found)) = outcome.take() {
                        return Poll::Ready(Ok(found));
                    }
                }
                Some(Err(_)) => {}
            }
        }
        Poll::Ready(Err(outcomes
            .iter_mut()
            .filter_map(|outcome| match outcome.take() {
                Some(Err(miss)) => Some(miss),
                _ => None,
            })
            .collect()))
    })
    .await
}
