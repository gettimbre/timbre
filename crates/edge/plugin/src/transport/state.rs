//! Shared mutable state, disconnect classification, and RAII cancel guard for
//! [`PluginTransport`](super::PluginTransport).

use crate::credit::CreditTracker;
use crate::failures::{PluginFailure, ProtocolViolation};
use crate::frame::{Frame, FrameType, read_frame, write_frame};
use crate::protocol::{HostHello, PluginHello};
use crate::rpc::{CredentialsCallback, ErrEnvelope, StreamBuffer};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use timbre_kernel::{Ctx, Failure, Fallible};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Notify, Semaphore, mpsc, oneshot};

/// Maximum concurrent `CREDENTIALS_UPDATED` callback invocations per plugin.
const MAX_CONCURRENT_CREDENTIAL_UPDATES: usize = 16;

/// Configuration parameters for attaching a [`PluginTransport`](super::PluginTransport).
pub struct HandshakeParams {
    /// Label used for `stderr` logs before `HELLO` reveals `provider_id`.
    pub provider_label: String,
    /// Deadline for completing the `HELLO` exchange.
    pub handshake_timeout: Duration,
    /// Optional expected `provider_id` verified against `PluginHello`.
    pub expected_provider_id: Option<String>,
    /// Optional host callback for plugin-initiated `CREDENTIALS_UPDATED` frames.
    pub credentials_hook: Option<CredentialsCallback>,
    /// Post-`CANCEL` grace duration for dropping late `DATA` frames.
    pub cancel_grace: Duration,
}

/// Why a plugin transport disconnected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisconnectReason {
    /// Clean EOF at a frame boundary on plugin `stdout`.
    Eof,
    /// Plugin sent `GOAWAY` requesting graceful drain.
    GoAway(Option<String>),
    /// Host detected a fatal wire protocol or credit window violation.
    ProtocolViolation(ProtocolViolation),
    /// Underlying pipe read or write error.
    IoError(String),
    /// Host initiated shutdown or exhausted stream identifiers.
    HostShutdown,
}

pub(crate) enum UnaryOutcome {
    Ok(serde_json::Value),
    RpcErr(ErrEnvelope),
    Err(Box<dyn Failure>),
}

pub(crate) enum PendingCall {
    Unary(oneshot::Sender<UnaryOutcome>),
    Stream {
        meta_tx: Option<oneshot::Sender<Fallible<serde_json::Value>>>,
        buffer: Arc<StreamBuffer>,
    },
}

pub(crate) struct TransportState {
    pub(crate) ctx: Ctx,
    pub(crate) provider_id: String,
    pub(super) next_stream_id: AtomicU64,
    pub(super) next_ping_nonce: AtomicU64,
    closed: AtomicBool,
    pub(crate) control_tx: mpsc::Sender<Frame>,
    /// Woken once when `control_tx` is full and the reader must hang up.
    pub(super) backlog: Notify,
    pub(super) _data_tx: mpsc::Sender<Frame>,
    pub(crate) credit: Mutex<CreditTracker>,
    pub(crate) pending_calls: Mutex<HashMap<u32, PendingCall>>,
    pub(crate) pending_pong: Mutex<Option<(u64, oneshot::Sender<()>)>>,
    pub(crate) credentials_hook: Option<CredentialsCallback>,
    pub(crate) cred_semaphore: Arc<Semaphore>,
}

impl TransportState {
    pub(super) fn new(
        ctx: Ctx,
        provider_id: String,
        control_tx: mpsc::Sender<Frame>,
        data_tx: mpsc::Sender<Frame>,
        credentials_hook: Option<CredentialsCallback>,
        cancel_grace: Duration,
    ) -> Self {
        Self {
            ctx,
            provider_id,
            next_stream_id: AtomicU64::new(1),
            next_ping_nonce: AtomicU64::new(1),
            closed: AtomicBool::new(false),
            control_tx,
            backlog: Notify::new(),
            _data_tx: data_tx,
            credit: Mutex::new(CreditTracker::new().with_cancel_grace(cancel_grace)),
            pending_calls: Mutex::new(HashMap::new()),
            pending_pong: Mutex::new(None),
            credentials_hook,
            cred_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_CREDENTIAL_UPDATES)),
        }
    }

    /// Queue a control frame. A full queue means the plugin has stopped
    /// reading while it keeps the host answering (`PING`, `ERR`); the
    /// transport is failed so the supervisor restarts the process.
    pub(crate) fn send_control(&self, frame: Frame) -> bool {
        match self.control_tx.try_send(frame) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                if !self.closed.load(Ordering::Acquire) {
                    self.fail_all(&DisconnectReason::ProtocolViolation(
                        ProtocolViolation::ControlBacklog,
                    ));
                    self.backlog.notify_one();
                }
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub(crate) fn allocate_stream_id(&self) -> Fallible<u32> {
        if self.is_closed() {
            return Err(PluginFailure::Unavailable {
                reason: "plugin transport is closed".to_owned(),
            }
            .boxed());
        }
        let raw = self.next_stream_id.fetch_add(2, Ordering::Relaxed);
        if let Ok(id) = u32::try_from(raw) {
            return Ok(id);
        }
        if !self.closed.swap(true, Ordering::AcqRel)
            && let Ok(goaway) = Frame::goaway(Some("stream_id_exhausted"))
        {
            let _ = self.send_control(goaway);
        }
        Err(PluginFailure::protocol(
            ProtocolViolation::StreamIdExhausted,
        ))
    }

    pub(crate) fn on_drain(&self, stream_id: u32, bytes: usize) {
        let grant = {
            let mut credit = self.credit.lock().unwrap_or_else(PoisonError::into_inner);
            credit.on_drain(stream_id, bytes)
        };
        if let Some(increment) = grant {
            let _ = self.send_control(Frame::window(stream_id, increment));
        }
    }

    pub(crate) fn cancel_stream(&self, stream_id: u32) {
        {
            let mut pending = self
                .pending_calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            pending.remove(&stream_id);
        }
        {
            let mut credit = self.credit.lock().unwrap_or_else(PoisonError::into_inner);
            credit.cancel_stream(stream_id, Instant::now());
        }
        if !self.is_closed() {
            let _ = self.send_control(Frame::cancel(stream_id));
        }
    }

    pub(crate) fn close_stream(&self, stream_id: u32) {
        {
            let mut pending = self
                .pending_calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            pending.remove(&stream_id);
        }
        let mut credit = self.credit.lock().unwrap_or_else(PoisonError::into_inner);
        credit.close_stream(stream_id);
    }

    pub(crate) fn fail_all(&self, reason: &DisconnectReason) {
        self.closed.store(true, Ordering::Release);
        let calls: Vec<PendingCall> = {
            let mut pending = self
                .pending_calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            pending.drain().map(|(_, call)| call).collect()
        };
        for call in calls {
            match call {
                PendingCall::Unary(tx) => {
                    let _ = tx.send(UnaryOutcome::Err(disconnect_failure(reason)));
                }
                PendingCall::Stream { meta_tx, buffer } => {
                    if let Some(tx) = meta_tx {
                        let _ = tx.send(Err(disconnect_failure(reason)));
                    }
                    buffer.push_error(disconnect_failure(reason));
                }
            }
        }
        let mut pong = self
            .pending_pong
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let _ = pong.take();
    }
}

pub(super) struct CancelOnDrop {
    state: Arc<TransportState>,
    stream_id: u32,
    armed: bool,
}

impl CancelOnDrop {
    pub(super) fn new(state: Arc<TransportState>, stream_id: u32) -> Self {
        Self {
            state,
            stream_id,
            armed: true,
        }
    }

    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.state.cancel_stream(self.stream_id);
        }
    }
}

pub(super) fn disconnect_failure(reason: &DisconnectReason) -> Box<dyn Failure> {
    match reason {
        DisconnectReason::ProtocolViolation(v) => PluginFailure::protocol(*v),
        DisconnectReason::Eof => PluginFailure::Unavailable {
            reason: "plugin process closed stdout".to_owned(),
        }
        .boxed(),
        DisconnectReason::GoAway(msg) => PluginFailure::Unavailable {
            reason: format!("plugin sent GOAWAY: {}", msg.as_deref().unwrap_or("none")),
        }
        .boxed(),
        DisconnectReason::IoError(err) => PluginFailure::IoError {
            reason: err.clone(),
        }
        .boxed(),
        DisconnectReason::HostShutdown => PluginFailure::Unavailable {
            reason: "plugin transport shut down".to_owned(),
        }
        .boxed(),
    }
}

pub(super) async fn perform_handshake<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    reader: &mut R,
    writer: &mut W,
    expected_provider_id: Option<&str>,
) -> Fallible<PluginHello> {
    let host_hello = Frame::hello_host(&HostHello::default())?;
    write_frame(writer, &host_hello).await?;

    let frame = read_frame(reader).await?.ok_or_else(|| {
        PluginFailure::HandshakeFailed {
            reason: "plugin closed stdout before sending HELLO".to_owned(),
        }
        .boxed()
    })?;
    if frame.frame_type != FrameType::Hello {
        return Err(PluginFailure::HandshakeFailed {
            reason: format!(
                "expected HELLO frame (0x01), received 0x{:02x}",
                frame.frame_type.as_byte()
            ),
        }
        .boxed());
    }
    let plugin_hello = PluginHello::decode(&frame.payload)?;
    let _descriptor = plugin_hello.to_descriptor()?;
    if let Some(expected) = expected_provider_id
        && plugin_hello.provider_id != expected
    {
        return Err(PluginFailure::HandshakeFailed {
            reason: format!(
                "plugin reported provider_id `{}`, expected `{expected}`",
                plugin_hello.provider_id
            ),
        }
        .boxed());
    }
    Ok(plugin_hello)
}
