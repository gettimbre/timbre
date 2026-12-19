//! Background supervisor task: `PING`/`PONG` liveness monitoring, exponential
//! backoff restarts, and sliding crash-window circuit breaking.

use super::SupervisorState;
use super::launcher::{ChildExit, ChildHandle, PluginConfig, PluginLauncher, backoff_for_attempt};
use crate::failures::CHECKSUM_MISMATCH;
use crate::log_events::{
    CHECKSUM_MISMATCH as EV_CHECKSUM_MISMATCH, EXITED, FAILED, PING_TIMEOUT, READY, RESTARTING,
    SHUTDOWN, SPAWNING,
};
use crate::protocol::PluginHello;
use crate::transport::{DisconnectReason, HandshakeParams, PluginTransport};
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};
use timbre_kernel::providers::{ProviderDescriptor, ProviderHealth};
use timbre_kernel::{Ctx, Fallible, log};
use tokio::sync::oneshot;

pub(super) struct ActiveSession {
    pub(super) transport: Arc<PluginTransport>,
    pub(super) child: Box<dyn ChildHandle>,
    pub(super) disconnected_rx: oneshot::Receiver<DisconnectReason>,
    pub(super) started_at: Instant,
}

enum SessionEnd {
    Shutdown,
    PingTimeout,
    Disconnected(DisconnectReason),
}

enum RespawnOutcome {
    Ready(ActiveSession),
    Retry,
    Halt,
}

pub(super) async fn supervise_loop(
    state: Arc<SupervisorState>,
    launcher: Arc<dyn PluginLauncher>,
    mut current: ActiveSession,
) {
    let mut crash_times: VecDeque<Instant> = VecDeque::new();
    let mut consecutive_failures: u32 = 0;

    loop {
        let ended = monitor_session(&state, &mut current).await;

        {
            let mut active = state.active.write().unwrap_or_else(PoisonError::into_inner);
            *active = None;
        }
        current.transport.abort_tasks();
        let exit = current.child.reap().await;

        match ended {
            SessionEnd::Shutdown => {
                log!(state.ctx, info, SHUTDOWN, provider = state.label());
                break;
            }
            SessionEnd::PingTimeout => {
                let exit_label = exit.map_or_else(|| "none".to_owned(), ChildExit::describe);
                state.set_last_error(Some(format!(
                    "plugin.timeout: ping timeout after {}ms ({exit_label})",
                    state.config.pong_timeout.as_millis()
                )));
                log!(
                    state.ctx,
                    error,
                    PING_TIMEOUT,
                    provider = state.label(),
                    timeout_ms = state.config.pong_timeout,
                    exit = exit_label.as_str()
                );
            }
            SessionEnd::Disconnected(ref reason) => {
                let (kind, detail) = describe_disconnect(reason);
                let exit_label = exit.map_or_else(|| "none".to_owned(), ChildExit::describe);
                if !matches!(reason, DisconnectReason::GoAway(_)) {
                    let summary = if detail.is_empty() {
                        format!("plugin exited ({kind}, {exit_label})")
                    } else {
                        format!("plugin exited ({kind}: {detail}, {exit_label})")
                    };
                    state.set_last_error(Some(summary));
                }
                log!(
                    state.ctx,
                    warn,
                    EXITED,
                    provider = state.label(),
                    reason = kind,
                    detail = detail.as_str(),
                    exit = exit_label.as_str()
                );
            }
        }

        let graceful_goaway =
            matches!(ended, SessionEnd::Disconnected(DisconnectReason::GoAway(_)));

        let stable_threshold = state.config.backoff_base.max(Duration::from_millis(1));
        if graceful_goaway || current.started_at.elapsed() >= stable_threshold {
            consecutive_failures = 0;
        }

        // Plugin-initiated GOAWAY is a graceful drain, never a crash against
        // the sliding circuit breaker; respawn cleanly unless replacement fails.
        if graceful_goaway {
            if state.shutting_down.load(Ordering::Acquire) {
                break;
            }
            match attempt_respawn(&state, launcher.as_ref()).await {
                RespawnOutcome::Ready(session) => {
                    current = session;
                    continue;
                }
                RespawnOutcome::Halt => break,
                RespawnOutcome::Retry => {}
            }
        }

        let Some(next_session) = restart_with_backoff(
            &state,
            launcher.as_ref(),
            &mut crash_times,
            &mut consecutive_failures,
        )
        .await
        else {
            break;
        };
        current = next_session;
    }

    let _ = state.stopped_tx.send_replace(true);
}

async fn monitor_session(state: &SupervisorState, session: &mut ActiveSession) -> SessionEnd {
    let ping_interval = state.config.ping_interval;
    let pong_timeout = state.config.pong_timeout;

    loop {
        if state.shutting_down.load(Ordering::Acquire) {
            return SessionEnd::Shutdown;
        }
        tokio::select! {
            () = state.shutdown.notified() => {
                return SessionEnd::Shutdown;
            }
            disc = &mut session.disconnected_rx => {
                let reason = disc.unwrap_or(DisconnectReason::Eof);
                return SessionEnd::Disconnected(reason);
            }
            () = tokio::time::sleep(ping_interval) => {
                let ping_fut = session.transport.ping(pong_timeout);
                tokio::pin!(ping_fut);
                tokio::select! {
                    () = state.shutdown.notified() => {
                        return SessionEnd::Shutdown;
                    }
                    disc = &mut session.disconnected_rx => {
                        let reason = disc.unwrap_or(DisconnectReason::Eof);
                        return SessionEnd::Disconnected(reason);
                    }
                    res = &mut ping_fut => {
                        if res.is_err() {
                            return SessionEnd::PingTimeout;
                        }
                    }
                }
            }
        }
    }
}

async fn restart_with_backoff(
    state: &SupervisorState,
    launcher: &dyn PluginLauncher,
    crash_times: &mut VecDeque<Instant>,
    consecutive_failures: &mut u32,
) -> Option<ActiveSession> {
    loop {
        if record_crash_exceeds_limit(state, crash_times) {
            return None;
        }
        state.set_health(ProviderHealth::Degraded);
        let backoff = backoff_for_attempt(
            state.config.backoff_base,
            state.config.backoff_max,
            *consecutive_failures,
        );
        *consecutive_failures = consecutive_failures.saturating_add(1);
        log!(
            state.ctx,
            warn,
            RESTARTING,
            provider = state.label(),
            attempt = *consecutive_failures,
            backoff_ms = backoff,
            crashes = crash_times.len()
        );

        tokio::select! {
            () = state.shutdown.notified() => {
                log!(state.ctx, info, SHUTDOWN, provider = state.label());
                return None;
            }
            () = tokio::time::sleep(backoff) => {}
        }
        if state.shutting_down.load(Ordering::Acquire) {
            return None;
        }

        match attempt_respawn(state, launcher).await {
            RespawnOutcome::Ready(session) => return Some(session),
            RespawnOutcome::Retry => {}
            RespawnOutcome::Halt => return None,
        }
    }
}

fn record_crash_exceeds_limit(
    state: &SupervisorState,
    crash_times: &mut VecDeque<Instant>,
) -> bool {
    let now = Instant::now();
    while let Some(&oldest) = crash_times.front() {
        if now.saturating_duration_since(oldest) >= state.config.crash_window {
            crash_times.pop_front();
        } else {
            break;
        }
    }
    crash_times.push_back(now);

    if crash_times.len() >= state.config.max_crashes_in_window {
        state.set_health(ProviderHealth::Failed);
        log!(
            state.ctx,
            error,
            FAILED,
            provider = state.label(),
            crashes = crash_times.len(),
            window_secs = state.config.crash_window.as_secs()
        );
        return true;
    }
    false
}

async fn attempt_respawn(state: &SupervisorState, launcher: &dyn PluginLauncher) -> RespawnOutcome {
    state.set_health(ProviderHealth::Starting);
    let label = state.label();
    log!(
        state.ctx,
        info,
        SPAWNING,
        provider = label,
        binary = state.config.binary.display().to_string()
    );

    match spawn_and_handshake(&state.ctx, &state.config, launcher, &label).await {
        Ok((session, hello, descriptor)) => {
            state.install_session(&session, hello, descriptor);
            RespawnOutcome::Ready(session)
        }
        Err(err) => {
            let detail = err
                .diagnostic_detail()
                .unwrap_or_else(|| err.public_message().to_owned());
            if err.code() == CHECKSUM_MISMATCH {
                state.set_last_error(Some(format!("{}: {detail}", err.code().as_str())));
                log!(
                    state.ctx,
                    error,
                    EV_CHECKSUM_MISMATCH,
                    provider = label,
                    binary = state.config.binary.display().to_string(),
                    detail = detail.as_str()
                );
                state.set_health(ProviderHealth::Failed);
                log!(
                    state.ctx,
                    error,
                    FAILED,
                    provider = label,
                    reason = "checksum_mismatch",
                    detail = detail.as_str()
                );
                return RespawnOutcome::Halt;
            }
            state.set_last_error(Some(format!("{}: {detail}", err.code().as_str())));
            log!(
                state.ctx,
                warn,
                EXITED,
                provider = label,
                code = err.code().as_str(),
                detail = detail.as_str()
            );
            RespawnOutcome::Retry
        }
    }
}

pub(super) async fn spawn_and_handshake(
    ctx: &Ctx,
    config: &PluginConfig,
    launcher: &dyn PluginLauncher,
    label: &str,
) -> Fallible<(ActiveSession, PluginHello, ProviderDescriptor)> {
    let spawned = launcher.spawn(config).await?;
    let params = HandshakeParams {
        provider_label: label.to_owned(),
        handshake_timeout: config.handshake_timeout,
        expected_provider_id: config.expected_provider_id.clone(),
        credentials_hook: config.credentials_hook.clone(),
        cancel_grace: config.cancel_grace,
    };
    let (transport, hello, disconnected_rx) = match PluginTransport::handshake_and_attach(
        ctx.clone(),
        spawned.stdout,
        spawned.stdin,
        spawned.stderr,
        params,
    )
    .await
    {
        Ok(res) => res,
        Err(err) => {
            spawned.child.kill_and_wait().await;
            return Err(err);
        }
    };
    let descriptor = hello.to_descriptor()?;
    let session = ActiveSession {
        transport: Arc::new(transport),
        child: spawned.child,
        disconnected_rx,
        started_at: Instant::now(),
    };
    Ok((session, hello, descriptor))
}

impl SupervisorState {
    fn install_session(
        &self,
        session: &ActiveSession,
        hello: PluginHello,
        descriptor: ProviderDescriptor,
    ) {
        {
            let mut active = self.active.write().unwrap_or_else(PoisonError::into_inner);
            *active = Some(Arc::clone(&session.transport));
        }
        let provider_id = hello.provider_id.clone();
        let version = hello.plugin_version.clone();
        {
            let mut h = self.hello.write().unwrap_or_else(PoisonError::into_inner);
            *h = Some(hello);
        }
        {
            let mut d = self
                .descriptor
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            *d = Some(descriptor);
        }
        self.set_last_error(None);
        self.set_health(ProviderHealth::Ready);
        log!(
            self.ctx,
            info,
            READY,
            provider = provider_id,
            version = version
        );
    }
}

fn describe_disconnect(reason: &DisconnectReason) -> (&'static str, String) {
    match reason {
        DisconnectReason::Eof => ("eof", String::new()),
        DisconnectReason::GoAway(msg) => ("goaway", msg.clone().unwrap_or_default()),
        DisconnectReason::ProtocolViolation(v) => ("protocol_violation", v.to_string()),
        DisconnectReason::IoError(msg) => ("io_error", msg.clone()),
        DisconnectReason::HostShutdown => ("host_shutdown", String::new()),
    }
}
