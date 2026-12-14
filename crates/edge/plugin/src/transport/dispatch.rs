//! Background writer and non-blocking `stdout` reader loops for
//! [`PluginTransport`](super::PluginTransport).

use super::{DisconnectReason, PendingCall, TransportState, UnaryOutcome};
use crate::credit::DataAction;
use crate::failures::ProtocolViolation;
use crate::frame::{Frame, FrameReadError, FrameType, read_frame_typed, write_frame};
use crate::log_events::{
    CREDENTIALS_UPDATED, GOAWAY_RECEIVED, LATE_DATA_DROPPED, PROTOCOL_VIOLATION,
};
use crate::protocol::CredentialsUpdate;
use crate::rpc::ErrEnvelope;
use std::sync::{Arc, PoisonError};
use std::time::Instant;
use timbre_kernel::log;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};

/// Priority writer loop: control frames are always polled and written ahead of
/// any lower-priority data frames.
pub(super) async fn writer_loop<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut control_rx: mpsc::Receiver<Frame>,
    mut data_rx: mpsc::Receiver<Frame>,
    state: Arc<TransportState>,
) {
    let mut data_open = true;
    loop {
        let next = if data_open {
            tokio::select! {
                biased;
                ctrl = control_rx.recv() => match ctrl {
                    Some(frame) => Some(frame),
                    None => break,
                },
                data = data_rx.recv() => {
                    if let Some(frame) = data {
                        Some(frame)
                    } else {
                        data_open = false;
                        continue;
                    }
                }
            }
        } else {
            control_rx.recv().await
        };
        let Some(frame) = next else {
            break;
        };
        if let Err(err) = write_frame(&mut writer, &frame).await {
            state.fail_all(&DisconnectReason::IoError(format!("{err:?}")));
            break;
        }
    }
}

/// Non-blocking `stdout` reader loop: dispatches RPC replies and credit-checked
/// `DATA` frames without ever awaiting a slow stream consumer.
pub(super) async fn reader_loop<R: AsyncRead + Unpin>(
    mut reader: R,
    state: Arc<TransportState>,
    disconnected_tx: oneshot::Sender<DisconnectReason>,
) {
    let reason = loop {
        let read = tokio::select! {
            biased;
            () = state.backlog.notified() => {
                break report_violation(&state, ProtocolViolation::ControlBacklog);
            }
            read = read_frame_typed(&mut reader) => read,
        };
        match read {
            Ok(Some(frame)) => {
                if let Some(stop) = dispatch_frame(&state, &frame) {
                    break stop;
                }
            }
            Ok(None) => break DisconnectReason::Eof,
            Err(FrameReadError::Protocol(violation)) => {
                break report_violation(&state, violation);
            }
            Err(FrameReadError::Io(reason)) => {
                break DisconnectReason::IoError(reason);
            }
        }
    };

    state.fail_all(&reason);
    let _ = disconnected_tx.send(reason);
}

fn dispatch_frame(state: &Arc<TransportState>, frame: &Frame) -> Option<DisconnectReason> {
    match frame.frame_type {
        FrameType::Hello | FrameType::Req | FrameType::Window | FrameType::Cancel => {
            let violation = ProtocolViolation::UnexpectedFrame {
                frame_type: frame.frame_type.as_byte(),
                stream_id: frame.stream_id,
            };
            Some(report_violation(state, violation))
        }
        FrameType::Ping => {
            if let Ok(nonce) = frame.ping_nonce() {
                let _ = state.send_control(Frame::pong(nonce));
            }
            None
        }
        FrameType::Pong => {
            if let Ok(nonce) = frame.ping_nonce() {
                let matched = {
                    let mut slot = state
                        .pending_pong
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if slot
                        .as_ref()
                        .is_some_and(|(expected, _)| *expected == nonce)
                    {
                        slot.take().map(|(_, tx)| tx)
                    } else {
                        None
                    }
                };
                if let Some(tx) = matched {
                    let _ = tx.send(());
                }
            }
            None
        }
        FrameType::GoAway => {
            let reason = frame.goaway_reason().ok().flatten();
            log!(
                state.ctx,
                warn,
                GOAWAY_RECEIVED,
                provider = state.provider_id,
                reason = reason.as_deref().unwrap_or("")
            );
            Some(DisconnectReason::GoAway(reason))
        }
        FrameType::Resp => dispatch_resp(state, frame),
        FrameType::Err => dispatch_err(state, frame),
        FrameType::Data => dispatch_data(state, frame),
        FrameType::CredentialsUpdated => {
            dispatch_credentials_updated(state, frame);
            None
        }
    }
}

fn dispatch_resp(state: &TransportState, frame: &Frame) -> Option<DisconnectReason> {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&frame.payload) else {
        return Some(report_violation(state, ProtocolViolation::MalformedPayload));
    };
    let mut pending = state
        .pending_calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let Some(entry) = pending.get_mut(&frame.stream_id) else {
        drop(pending);
        let mut credit = state.credit.lock().unwrap_or_else(PoisonError::into_inner);
        if credit.is_recently_cancelled(frame.stream_id, Instant::now()) {
            return None;
        }
        return Some(report_violation(
            state,
            ProtocolViolation::UnexpectedFrame {
                frame_type: FrameType::Resp.as_byte(),
                stream_id: frame.stream_id,
            },
        ));
    };

    match entry {
        PendingCall::Unary(_) => {
            if let Some(PendingCall::Unary(tx)) = pending.remove(&frame.stream_id) {
                let _ = tx.send(UnaryOutcome::Ok(value));
            }
            None
        }
        PendingCall::Stream { meta_tx, buffer } => {
            let Some(tx) = meta_tx.take() else {
                drop(pending);
                return Some(report_violation(
                    state,
                    ProtocolViolation::UnexpectedFrame {
                        frame_type: FrameType::Resp.as_byte(),
                        stream_id: frame.stream_id,
                    },
                ));
            };
            let _ = tx.send(Ok(value));
            if frame.is_end() {
                buffer.finish_eof();
                pending.remove(&frame.stream_id);
                drop(pending);
                let mut credit = state.credit.lock().unwrap_or_else(PoisonError::into_inner);
                credit.mark_remote_ended(frame.stream_id);
            }
            None
        }
    }
}

fn dispatch_err(state: &TransportState, frame: &Frame) -> Option<DisconnectReason> {
    let Ok(envelope) = ErrEnvelope::decode(&frame.payload) else {
        return Some(report_violation(state, ProtocolViolation::MalformedPayload));
    };
    let removed = {
        let mut pending = state
            .pending_calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        pending.remove(&frame.stream_id)
    };
    let Some(entry) = removed else {
        let mut credit = state.credit.lock().unwrap_or_else(PoisonError::into_inner);
        if credit.is_recently_cancelled(frame.stream_id, Instant::now()) {
            return None;
        }
        return Some(report_violation(
            state,
            ProtocolViolation::UnexpectedFrame {
                frame_type: FrameType::Err.as_byte(),
                stream_id: frame.stream_id,
            },
        ));
    };
    match entry {
        PendingCall::Unary(tx) => {
            let _ = tx.send(UnaryOutcome::RpcErr(envelope));
        }
        PendingCall::Stream { meta_tx, buffer } => {
            let failure = envelope.into_failure().boxed();
            if let Some(tx) = meta_tx {
                let _ = tx.send(Err(failure));
            } else {
                buffer.push_error(failure);
            }
            let mut credit = state.credit.lock().unwrap_or_else(PoisonError::into_inner);
            credit.mark_remote_ended(frame.stream_id);
        }
    }
    None
}

fn dispatch_data(state: &TransportState, frame: &Frame) -> Option<DisconnectReason> {
    let action = {
        let mut credit = state.credit.lock().unwrap_or_else(PoisonError::into_inner);
        credit.on_data(
            frame.stream_id,
            frame.payload.len(),
            frame.is_end(),
            Instant::now(),
        )
    };
    match action {
        Ok(DataAction::DropLate { total_dropped }) => {
            log!(
                state.ctx,
                debug,
                LATE_DATA_DROPPED,
                provider = state.provider_id,
                stream_id = frame.stream_id,
                total_dropped = total_dropped
            );
            None
        }
        Err(violation) => Some(report_violation(state, violation)),
        Ok(DataAction::Deliver) => {
            let mut pending = state
                .pending_calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let Some(entry) = pending.get_mut(&frame.stream_id) else {
                drop(pending);
                return Some(report_violation(
                    state,
                    ProtocolViolation::UnexpectedFrame {
                        frame_type: FrameType::Data.as_byte(),
                        stream_id: frame.stream_id,
                    },
                ));
            };
            match entry {
                PendingCall::Stream { meta_tx, buffer } => {
                    if let Some(tx) = meta_tx.take() {
                        let _ = tx.send(Ok(serde_json::Value::Null));
                    }
                    buffer.push_data(&frame.payload, frame.is_end());
                    if frame.is_end() {
                        pending.remove(&frame.stream_id);
                    }
                    None
                }
                PendingCall::Unary(_) => {
                    drop(pending);
                    Some(report_violation(
                        state,
                        ProtocolViolation::UnexpectedFrame {
                            frame_type: FrameType::Data.as_byte(),
                            stream_id: frame.stream_id,
                        },
                    ))
                }
            }
        }
    }
}

fn dispatch_credentials_updated(state: &Arc<TransportState>, frame: &Frame) {
    let Ok(update) = CredentialsUpdate::decode(&frame.payload) else {
        return;
    };
    let stream_id = frame.stream_id;
    let Some(hook) = state.credentials_hook.clone() else {
        let err = ErrEnvelope {
            code: "credentials_callback_unconfigured".to_owned(),
            message: "host did not register a credentials callback".to_owned(),
            status: 501,
            retryable: false,
        };
        if let Ok(payload) = err.encode() {
            let _ = state.send_control(Frame::err(stream_id, payload));
        }
        return;
    };
    let Ok(permit) = Arc::clone(&state.cred_semaphore).try_acquire_owned() else {
        let err = ErrEnvelope {
            code: "busy".to_owned(),
            message: "too many concurrent credential updates".to_owned(),
            status: 503,
            retryable: true,
        };
        if let Ok(payload) = err.encode() {
            let _ = state.send_control(Frame::err(stream_id, payload));
        }
        return;
    };

    let state_clone = Arc::clone(state);
    tokio::spawn(async move {
        let _permit = permit;
        let account = update.account.clone();
        let generation = update.generation;
        match hook(update).await {
            Ok(accepted) => {
                log!(
                    state_clone.ctx,
                    info,
                    CREDENTIALS_UPDATED,
                    provider = state_clone.provider_id,
                    account = account,
                    generation = generation,
                    accepted = accepted
                );
                if let Ok(resp) = Frame::resp(
                    stream_id,
                    &serde_json::json!({ "accepted": accepted }),
                    true,
                ) {
                    let _ = state_clone.send_control(resp);
                }
            }
            Err(err) => {
                let env = ErrEnvelope {
                    code: err.code().as_str().to_owned(),
                    message: err.public_message().to_owned(),
                    status: err.status(),
                    retryable: false,
                };
                if let Ok(payload) = env.encode() {
                    let _ = state_clone.send_control(Frame::err(stream_id, payload));
                }
            }
        }
    });
}

fn report_violation(state: &TransportState, violation: ProtocolViolation) -> DisconnectReason {
    log!(
        state.ctx,
        error,
        PROTOCOL_VIOLATION,
        provider = state.provider_id,
        detail = violation.to_string()
    );
    DisconnectReason::ProtocolViolation(violation)
}
