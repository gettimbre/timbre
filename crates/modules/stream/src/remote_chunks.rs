//! Streaming chunk adapters for remote byte-range and timed audio streams.

use crate::cache::tee::TempStreamWriter;
use crate::ledger::Ledger;
use crate::permits::PermitGuard;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use timbre_kernel::Fallible;
use timbre_kernel::http::Chunks;
use timbre_kernel::providers::ByteSource;

pub(crate) enum ReadState {
    Opening {
        _source: Box<dyn ByteSource>,
        fut: timbre_kernel::BoxFuture<Fallible<Pin<Box<dyn Chunks + Send + Sync>>>>,
    },
    Streaming(Pin<Box<dyn Chunks + Send + Sync>>),
    Done,
}

pub(crate) struct RemoteByteChunks {
    /// Wrapped in `Mutex` only to satisfy `Chunks + Sync` for `BoxFuture` (`Send`);
    /// accessed lock-free via `get_mut` inside `poll_chunk`.
    pub(crate) state: Mutex<ReadState>,
    pub(crate) writer: Mutex<Option<TempStreamWriter>>,
    pub(crate) ledger: Ledger,
    pub(crate) _permit: Arc<PermitGuard>,
}

impl Chunks for RemoteByteChunks {
    fn poll_chunk(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Fallible<Vec<u8>>>> {
        loop {
            let this = self.as_mut().get_mut();
            let state = this.state.get_mut().unwrap_or_else(PoisonError::into_inner);
            let writer = this
                .writer
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner);
            match state {
                ReadState::Opening { fut, .. } => match fut.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok(stream)) => {
                        *state = ReadState::Streaming(stream);
                    }
                    Poll::Ready(Err(err)) => {
                        if let Some(w) = writer.as_mut() {
                            w.abort();
                        }
                        this.ledger.mark_error();
                        *state = ReadState::Done;
                        return Poll::Ready(Some(Err(err)));
                    }
                },
                ReadState::Streaming(stream) => match stream.as_mut().poll_chunk(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Some(Ok(bytes))) => {
                        if let Some(w) = writer.as_mut() {
                            w.write_chunk(&bytes);
                        }
                        this.ledger.record_bytes(bytes.len());
                        return Poll::Ready(Some(Ok(bytes)));
                    }
                    Poll::Ready(Some(Err(err))) => {
                        if let Some(w) = writer.as_mut() {
                            w.abort();
                        }
                        this.ledger.mark_error();
                        *state = ReadState::Done;
                        return Poll::Ready(Some(Err(err)));
                    }
                    Poll::Ready(None) => {
                        if let Some(w) = writer.as_mut() {
                            w.finish_eof();
                        }
                        this.ledger.mark_done();
                        *state = ReadState::Done;
                        return Poll::Ready(None);
                    }
                },
                ReadState::Done => return Poll::Ready(None),
            }
        }
    }
}

pub(crate) struct LoggedChunks {
    pub(crate) inner: Pin<Box<dyn Chunks + Send + Sync>>,
    pub(crate) ledger: Ledger,
    pub(crate) _permit: Arc<PermitGuard>,
    pub(crate) writer: Mutex<Option<TempStreamWriter>>,
    pub(crate) finished: bool,
}

impl Chunks for LoggedChunks {
    fn poll_chunk(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Fallible<Vec<u8>>>> {
        let this = self.as_mut().get_mut();
        if this.finished {
            return Poll::Ready(None);
        }
        let writer = this
            .writer
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        match this.inner.as_mut().poll_chunk(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(bytes))) => {
                if let Some(w) = writer.as_mut() {
                    w.write_chunk(&bytes);
                }
                this.ledger.record_bytes(bytes.len());
                Poll::Ready(Some(Ok(bytes)))
            }
            Poll::Ready(Some(Err(err))) => {
                if let Some(w) = writer.as_mut() {
                    w.abort();
                }
                this.ledger.mark_error();
                this.finished = true;
                Poll::Ready(Some(Err(err)))
            }
            Poll::Ready(None) => {
                if let Some(w) = writer.as_mut() {
                    w.finish_eof();
                }
                this.ledger.mark_done();
                this.finished = true;
                Poll::Ready(None)
            }
        }
    }
}
