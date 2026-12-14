//! Multiplexed `timbre-provider-v1` stdio transport: priority writer task,
//! non-blocking `stdout` reader task, monotonic odd stream ids, and `stderr`
//! drainer integration.

mod dispatch;
mod state;
#[cfg(test)]
mod tests;

pub use state::{DisconnectReason, HandshakeParams};
pub(crate) use state::{PendingCall, TransportState, UnaryOutcome};

use crate::failures::PluginFailure;
use crate::frame::Frame;
use crate::protocol::PluginHello;
use crate::rpc::{DataStream, ErrEnvelope, PluginAccount, ReqEnvelope, StreamBuffer};
use crate::stderr::drain_stderr;
use state::{CancelOnDrop, perform_handshake};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use timbre_kernel::{Ctx, Fallible};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

/// Control frames queued for a plugin before it counts as not reading.
const CONTROL_QUEUE_FRAMES: usize = 256;

/// Active multiplexed connection to one plugin process.
pub struct PluginTransport {
    state: Arc<TransportState>,
    reader_task: Mutex<Option<JoinHandle<()>>>,
    writer_task: Mutex<Option<JoinHandle<()>>>,
    stderr_task: Mutex<Option<JoinHandle<u64>>>,
}

impl PluginTransport {
    /// Perform the `HELLO` handshake and spawn the background reader, priority
    /// writer, and `stderr` drainer tasks.
    ///
    /// # Errors
    /// Returns `plugin.handshake_failed`, `plugin.protocol_error`, or
    /// `plugin.io_error` if the handshake fails or times out.
    pub async fn handshake_and_attach<R, W, E>(
        ctx: Ctx,
        mut reader: R,
        mut writer: W,
        stderr: Option<E>,
        params: HandshakeParams,
    ) -> Fallible<(Self, PluginHello, oneshot::Receiver<DisconnectReason>)>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
        E: AsyncRead + Unpin + Send + 'static,
    {
        let stderr_handle = stderr.map(|err_pipe| {
            let err_ctx = ctx.clone();
            let label = params.provider_label.clone();
            tokio::spawn(drain_stderr(err_ctx, label, err_pipe))
        });

        let hello_res = tokio::time::timeout(
            params.handshake_timeout,
            perform_handshake(
                &mut reader,
                &mut writer,
                params.expected_provider_id.as_deref(),
            ),
        )
        .await;

        let plugin_hello = match hello_res {
            Ok(Ok(hello)) => hello,
            Ok(Err(err)) => {
                if let Some(handle) = stderr_handle {
                    handle.abort();
                }
                return Err(err);
            }
            Err(_) => {
                if let Some(handle) = stderr_handle {
                    handle.abort();
                }
                return Err(PluginFailure::HandshakeFailed {
                    reason: format!(
                        "HELLO handshake timed out after {} ms",
                        params.handshake_timeout.as_millis()
                    ),
                }
                .boxed());
            }
        };

        let (control_tx, control_rx) = mpsc::channel::<Frame>(CONTROL_QUEUE_FRAMES);
        let (data_tx, data_rx) = mpsc::channel::<Frame>(64);
        let (disc_tx, disc_rx) = oneshot::channel();

        let state = Arc::new(TransportState::new(
            ctx,
            plugin_hello.provider_id.clone(),
            control_tx,
            data_tx,
            params.credentials_hook,
            params.cancel_grace,
        ));

        let writer_handle = tokio::spawn(dispatch::writer_loop(
            writer,
            control_rx,
            data_rx,
            Arc::clone(&state),
        ));
        let reader_handle =
            tokio::spawn(dispatch::reader_loop(reader, Arc::clone(&state), disc_tx));

        let transport = Self {
            state,
            reader_task: Mutex::new(Some(reader_handle)),
            writer_task: Mutex::new(Some(writer_handle)),
            stderr_task: Mutex::new(stderr_handle),
        };
        Ok((transport, plugin_hello, disc_rx))
    }

    /// Execute one unary JSON RPC call with deadline enforcement and
    /// automatic `CANCEL` on timeout or future drop.
    ///
    /// # Errors
    /// Returns `plugin.timeout`, `plugin.rpc_error`, `plugin.unavailable`, or
    /// `plugin.protocol_error`.
    pub async fn call(
        &self,
        op: &str,
        account: Option<PluginAccount>,
        params: serde_json::Value,
        deadline: Duration,
    ) -> Fallible<serde_json::Value> {
        match self.call_classified(op, account, params, deadline).await? {
            Ok(val) => Ok(val),
            Err(env) => Err(env.into_failure().boxed()),
        }
    }

    /// Execute one unary JSON RPC returning structured plugin `ERR` envelopes
    /// separately from transport/timeout failures.
    pub(crate) async fn call_classified(
        &self,
        op: &str,
        account: Option<PluginAccount>,
        params: serde_json::Value,
        deadline: Duration,
    ) -> Fallible<Result<serde_json::Value, ErrEnvelope>> {
        let stream_id = self.state.allocate_stream_id()?;
        let deadline_ms = u64::try_from(deadline.as_millis()).unwrap_or(u64::MAX);
        let payload = ReqEnvelope {
            op: op.to_owned(),
            deadline_ms,
            account,
            params,
        }
        .encode()?;
        let (tx, rx) = oneshot::channel();
        self.state
            .pending_calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(stream_id, PendingCall::Unary(tx));
        let mut guard = CancelOnDrop::new(Arc::clone(&self.state), stream_id);
        if !self.state.send_control(Frame::req(stream_id, payload)) {
            guard.disarm();
            self.state.close_stream(stream_id);
            return Err(PluginFailure::Unavailable {
                reason: "plugin writer queue closed".to_owned(),
            }
            .boxed());
        }
        match tokio::time::timeout(deadline, rx).await {
            Ok(Ok(outcome)) => {
                guard.disarm();
                match outcome {
                    UnaryOutcome::Ok(val) => Ok(Ok(val)),
                    UnaryOutcome::RpcErr(env) => Ok(Err(env)),
                    UnaryOutcome::Err(err) => Err(err),
                }
            }
            Ok(Err(_)) => {
                guard.disarm();
                Err(PluginFailure::Unavailable {
                    reason: "plugin disconnected before answering RPC".to_owned(),
                }
                .boxed())
            }
            Err(_) => {
                guard.disarm();
                self.state.cancel_stream(stream_id);
                Err(PluginFailure::Timeout {
                    op: op.to_owned(),
                    deadline_ms,
                }
                .boxed())
            }
        }
    }

    /// Open a streaming `DATA` RPC (`read` or `timed`) returning optional `RESP`
    /// metadata (or `Value::Null` for pure `DATA` streams) alongside a
    /// credit-tracked [`DataStream`].
    ///
    /// # Errors
    /// Returns `plugin.busy` (`503`) if 32 `DATA` streams are already open,
    /// `plugin.timeout`, `plugin.rpc_error`, `plugin.unavailable`, or
    /// `plugin.protocol_error`.
    pub async fn call_stream(
        &self,
        op: &str,
        account: Option<PluginAccount>,
        params: serde_json::Value,
        deadline: Duration,
    ) -> Fallible<(serde_json::Value, DataStream)> {
        let stream_id = self.state.allocate_stream_id()?;
        {
            let mut credit = self
                .state
                .credit
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            credit.open_stream(stream_id)?;
        }
        let deadline_ms = u64::try_from(deadline.as_millis()).unwrap_or(u64::MAX);
        let payload = match (ReqEnvelope {
            op: op.to_owned(),
            deadline_ms,
            account,
            params,
        })
        .encode()
        {
            Ok(bytes) => bytes,
            Err(err) => {
                self.state.close_stream(stream_id);
                return Err(err);
            }
        };

        let buffer = Arc::new(StreamBuffer::new());
        let (meta_tx, meta_rx) = oneshot::channel();
        {
            let mut pending = self
                .state
                .pending_calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            pending.insert(
                stream_id,
                PendingCall::Stream {
                    meta_tx: Some(meta_tx),
                    buffer: Arc::clone(&buffer),
                },
            );
        }
        let mut guard = CancelOnDrop::new(Arc::clone(&self.state), stream_id);
        if !self.state.send_control(Frame::req(stream_id, payload)) {
            guard.disarm();
            self.state.close_stream(stream_id);
            return Err(PluginFailure::Unavailable {
                reason: "plugin writer queue closed".to_owned(),
            }
            .boxed());
        }

        match tokio::time::timeout(deadline, meta_rx).await {
            Ok(Ok(Ok(meta))) => {
                guard.disarm();
                let stream = DataStream::new(stream_id, buffer, Arc::clone(&self.state));
                Ok((meta, stream))
            }
            Ok(Ok(Err(err))) => {
                guard.disarm();
                self.state.close_stream(stream_id);
                Err(err)
            }
            Ok(Err(_)) => {
                guard.disarm();
                self.state.close_stream(stream_id);
                Err(PluginFailure::Unavailable {
                    reason: "plugin disconnected before opening stream".to_owned(),
                }
                .boxed())
            }
            Err(_) => {
                guard.disarm();
                self.state.cancel_stream(stream_id);
                Err(PluginFailure::Timeout {
                    op: op.to_owned(),
                    deadline_ms,
                }
                .boxed())
            }
        }
    }

    /// Send a `PING` probe and await the matching `PONG` within `timeout`.
    ///
    /// # Errors
    /// Returns `plugin.timeout` if no matching `PONG` arrives before `timeout`.
    pub async fn ping(&self, timeout: Duration) -> Fallible {
        let nonce = self.state.next_ping_nonce.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut slot = self
                .state
                .pending_pong
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *slot = Some((nonce, tx));
        }
        if !self.state.send_control(Frame::ping(nonce)) {
            return Err(PluginFailure::Unavailable {
                reason: "plugin writer queue closed during ping".to_owned(),
            }
            .boxed());
        }
        let deadline_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
        if let Ok(Ok(())) = tokio::time::timeout(timeout, rx).await {
            Ok(())
        } else {
            let mut slot = self
                .state
                .pending_pong
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if slot.as_ref().is_some_and(|(n, _)| *n == nonce) {
                *slot = None;
            }
            Err(PluginFailure::Timeout {
                op: "ping".to_owned(),
                deadline_ms,
            }
            .boxed())
        }
    }

    /// Enqueue a best-effort `GOAWAY` frame onto the priority control queue.
    pub fn send_goaway(&self, reason: Option<&str>) {
        if let Ok(frame) = Frame::goaway(reason) {
            let _ = self.state.send_control(frame);
        }
    }

    /// Return the current count of active `DATA` streams on this transport.
    pub fn active_data_streams(&self) -> usize {
        let credit = self
            .state
            .credit
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        credit.active_streams()
    }

    /// Return the count of late `DATA` frames dropped during post-`CANCEL` grace.
    pub fn late_data_dropped(&self) -> u64 {
        let credit = self
            .state
            .credit
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        credit.late_data_dropped()
    }

    /// Abort background tasks and fail all in-flight RPCs/streams.
    pub fn abort_tasks(&self) {
        self.state.fail_all(&DisconnectReason::HostShutdown);
        for slot in [&self.reader_task, &self.writer_task] {
            if let Some(handle) = slot.lock().unwrap_or_else(PoisonError::into_inner).take() {
                handle.abort();
            }
        }
        if let Some(handle) = self
            .stderr_task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            handle.abort();
        }
    }
}

impl Drop for PluginTransport {
    fn drop(&mut self) {
        self.abort_tasks();
    }
}
