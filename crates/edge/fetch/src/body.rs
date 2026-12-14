//! Bounded streaming response body (`Chunks`) with byte limits, deadline
//! enforcement and safe completion logging.

use crate::failures::FetchFailure;
use crate::log_events::{FETCH_COMPLETED, FETCH_FAILED};
use http_body::Body as HttpBody;
use hyper::body::Incoming;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;
use timbre_kernel::http::Chunks;
use timbre_kernel::{Ctx, Fallible, log};
use tokio::time::{Instant, Sleep, sleep_until};

/// Empty chunk stream returned for bodyless (`HEAD`, `204`, `304`) responses.
pub(crate) struct EmptyChunks;

impl Chunks for EmptyChunks {
    fn poll_chunk(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Fallible<Vec<u8>>>> {
        Poll::Ready(None)
    }
}

/// Log-safe audit metadata attached to an in-flight outbound fetch.
pub(crate) struct FetchAudit {
    pub(crate) ctx: Ctx,
    pub(crate) host: String,
    pub(crate) path: String,
    pub(crate) status: u16,
    pub(crate) started: Instant,
}

/// Timeout semantics enforced while draining a [`BoundedChunks`] body.
#[derive(Clone, Copy)]
pub(crate) enum BodyTimeout {
    /// Fixed total deadline for buffered metadata/artwork requests.
    Total(Instant),
    /// Per-chunk idle ceiling reset on every non-empty frame (streaming audio).
    Idle(Duration),
}

struct BoundedInner {
    body: Pin<Box<Incoming>>,
    deadline: Pin<Box<Sleep>>,
    idle_reset: Option<Duration>,
    max_bytes: Option<u64>,
    received: u64,
    finished: bool,
    audit: FetchAudit,
}

impl BoundedInner {
    fn log_completed(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        let elapsed_ms =
            u64::try_from(self.audit.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        log!(
            self.audit.ctx,
            info,
            FETCH_COMPLETED,
            host = self.audit.host.as_str(),
            path = self.audit.path.as_str(),
            status = self.audit.status,
            bytes = self.received,
            elapsed_ms = elapsed_ms,
        );
    }

    fn log_failed(&mut self, code: &'static str) {
        if self.finished {
            return;
        }
        self.finished = true;
        let elapsed_ms =
            u64::try_from(self.audit.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        log!(
            self.audit.ctx,
            warn,
            FETCH_FAILED,
            host = self.audit.host.as_str(),
            path = self.audit.path.as_str(),
            code = code,
            elapsed_ms = elapsed_ms,
        );
    }
}

impl Drop for BoundedInner {
    fn drop(&mut self) {
        // Record partial completion when a consumer stops reading early.
        self.log_completed();
    }
}

/// Streaming response body implementing `Chunks + Send + Sync`.
///
/// Wrapping the `Send` hyper body and timer inside `Mutex` grants `Sync`
/// without `unsafe`; `poll_chunk` holds `&mut self`, so `Mutex::get_mut`
/// accesses the inner state with zero contention.
pub(crate) struct BoundedChunks {
    inner: Mutex<BoundedInner>,
}

impl BoundedChunks {
    pub(crate) fn new(
        body: Incoming,
        timeout: BodyTimeout,
        max_bytes: Option<u64>,
        audit: FetchAudit,
    ) -> Self {
        let (initial_deadline, idle_reset) = match timeout {
            BodyTimeout::Total(deadline) => (deadline, None),
            BodyTimeout::Idle(idle) => (Instant::now() + idle, Some(idle)),
        };
        Self {
            inner: Mutex::new(BoundedInner {
                body: Box::pin(body),
                deadline: Box::pin(sleep_until(initial_deadline)),
                idle_reset,
                max_bytes,
                received: 0,
                finished: false,
                audit,
            }),
        }
    }
}

impl Chunks for BoundedChunks {
    fn poll_chunk(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Fallible<Vec<u8>>>> {
        let inner = self
            .get_mut()
            .inner
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);

        loop {
            if inner.finished {
                return Poll::Ready(None);
            }

            if inner.deadline.as_mut().poll(cx).is_ready() {
                inner.log_failed(crate::failures::TIMEOUT.as_str());
                return Poll::Ready(Some(Err(FetchFailure::Timeout {
                    host: inner.audit.host.clone(),
                }
                .boxed())));
            }

            match inner.body.as_mut().poll_frame(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    inner.log_completed();
                    return Poll::Ready(None);
                }
                Poll::Ready(Some(Ok(frame))) => {
                    let Ok(data) = frame.into_data() else {
                        // Ignore trailers frames and poll for the next frame.
                        continue;
                    };
                    if data.is_empty() {
                        continue;
                    }
                    if let Some(idle) = inner.idle_reset {
                        inner.deadline.as_mut().reset(Instant::now() + idle);
                    }
                    let chunk_len = u64::try_from(data.len()).unwrap_or(u64::MAX);
                    let next_total = inner.received.saturating_add(chunk_len);
                    if let Some(limit) = inner.max_bytes
                        && next_total > limit
                    {
                        inner.log_failed(crate::failures::RESPONSE_TOO_LARGE.as_str());
                        return Poll::Ready(Some(Err(FetchFailure::ResponseTooLarge {
                            max_bytes: limit,
                        }
                        .boxed())));
                    }
                    inner.received = next_total;
                    return Poll::Ready(Some(Ok(data.to_vec())));
                }
                Poll::Ready(Some(Err(err))) => {
                    inner.log_failed(crate::failures::UPSTREAM_ERROR.as_str());
                    return Poll::Ready(Some(Err(FetchFailure::UpstreamError {
                        reason: format!("error reading upstream body: {err}"),
                    }
                    .boxed())));
                }
            }
        }
    }
}

/// Drain a [`Chunks`] stream completely into a contiguous `Vec<u8>`.
///
/// # Errors
/// Returns any failure yielded by the underlying chunk stream (such as
/// `fetch.response_too_large`, `fetch.timeout`, or `fetch.upstream_error`).
pub async fn collect_chunks(mut body: Pin<Box<dyn Chunks + Send + Sync>>) -> Fallible<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let next = std::future::poll_fn(|cx| body.as_mut().poll_chunk(cx)).await;
        match next {
            Some(Ok(chunk)) => out.extend_from_slice(&chunk),
            Some(Err(err)) => return Err(err),
            None => return Ok(out),
        }
    }
}

/// [`collect_chunks`] that stops reading once more than `max_bytes` arrived,
/// for bodies whose size the response did not declare.
///
/// # Errors
/// Returns `fetch.response_too_large` past `max_bytes`, or any failure of
/// the underlying chunk stream.
pub(crate) async fn collect_chunks_capped(
    mut body: Pin<Box<dyn Chunks + Send + Sync>>,
    max_bytes: u64,
) -> Fallible<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let next = std::future::poll_fn(|cx| body.as_mut().poll_chunk(cx)).await;
        match next {
            Some(Ok(chunk)) => {
                out.extend_from_slice(&chunk);
                if u64::try_from(out.len()).unwrap_or(u64::MAX) > max_bytes {
                    return Err(FetchFailure::ResponseTooLarge { max_bytes }.boxed());
                }
            }
            Some(Err(err)) => return Err(err),
            None => return Ok(out),
        }
    }
}
