//! Process supervisor and typed [`PluginClient`] for `timbre-provider-v1` plugins.
//!
//! Responsibilities:
//! - SHA-256 executable pinning before every spawn (via [`CommandLauncher`]).
//! - `HELLO` handshake validation against [`ProviderId`](timbre_kernel::entity::ProviderId).
//! - Background `PING`/`PONG` liveness with `kill` + `wait` on timeout.
//! - Exponential restart backoff (`1s, 2s, 4s ... 60s`) and sliding crash-window
//!   circuit breaker (`5` crashes in `5` minutes -> `ProviderHealth::Failed`).

mod launcher;
mod loop_task;
#[cfg(windows)]
mod pipes;

pub use launcher::{
    BoxAsyncRead, BoxAsyncWrite, ChildExit, ChildHandle, CommandLauncher, PluginConfig,
    PluginLauncher, SpawnedPlugin, backoff_for_attempt, sanitized_base_env,
};

use crate::failures::{CHECKSUM_MISMATCH, PluginFailure};
use crate::log_events::{
    CHECKSUM_MISMATCH as EV_CHECKSUM_MISMATCH, FAILED, HEALTH_CHANGED, READY, SPAWNING,
};
use crate::protocol::PluginHello;
use crate::rpc::{DataStream, PluginAccount};
use crate::transport::PluginTransport;
use loop_task::{spawn_and_handshake, supervise_loop};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;
use timbre_kernel::providers::{ProviderDescriptor, ProviderHealth};
use timbre_kernel::{Ctx, Fallible, log};
use tokio::sync::{Notify, watch};

pub(super) struct SupervisorState {
    pub(super) ctx: Ctx,
    pub(super) config: PluginConfig,
    pub(super) active: RwLock<Option<Arc<PluginTransport>>>,
    pub(super) hello: RwLock<Option<PluginHello>>,
    pub(super) descriptor: RwLock<Option<ProviderDescriptor>>,
    pub(super) last_error: RwLock<Option<String>>,
    health_tx: watch::Sender<ProviderHealth>,
    pub(super) stopped_tx: watch::Sender<bool>,
    pub(super) shutdown: Notify,
    pub(super) shutting_down: AtomicBool,
}

impl SupervisorState {
    pub(super) fn set_last_error(&self, error: Option<String>) {
        let mut slot = self
            .last_error
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        *slot = error;
    }
    pub(super) fn label(&self) -> String {
        if let Some(ref hello) = *self.hello.read().unwrap_or_else(PoisonError::into_inner) {
            return hello.provider_id.clone();
        }
        self.config
            .expected_provider_id
            .clone()
            .unwrap_or_else(|| self.config.binary.display().to_string())
    }

    pub(super) fn set_health(&self, next: ProviderHealth) {
        let prev = *self.health_tx.borrow();
        if prev != next {
            let _ = self.health_tx.send_replace(next);
            log!(
                self.ctx,
                info,
                HEALTH_CHANGED,
                provider = self.label(),
                from = prev.as_str(),
                to = next.as_str()
            );
        }
    }

    fn active_transport(&self) -> Fallible<Arc<PluginTransport>> {
        let guard = self.active.read().unwrap_or_else(PoisonError::into_inner);
        if let Some(transport) = guard.as_ref() {
            return Ok(Arc::clone(transport));
        }
        drop(guard);
        let health = *self.health_tx.borrow();
        if health == ProviderHealth::Failed {
            Err(PluginFailure::Failed {
                reason: format!("provider `{}` is in Failed health state", self.label()),
            }
            .boxed())
        } else {
            Err(PluginFailure::Unavailable {
                reason: format!(
                    "provider `{}` is currently {}",
                    self.label(),
                    health.as_str()
                ),
            }
            .boxed())
        }
    }
}

/// Entry point for spawning and supervising an out-of-process provider plugin.
pub struct PluginSupervisor;

impl PluginSupervisor {
    /// Verify SHA-256 checksum, spawn the configured plugin binary, complete the
    /// initial `HELLO` handshake, and start the background supervision loop.
    ///
    /// # Errors
    /// Returns `plugin.checksum_mismatch`, `plugin.invalid_config`,
    /// `plugin.spawn_failed`, `plugin.handshake_failed`, or `plugin.protocol_error`.
    pub async fn start(ctx: Ctx, config: PluginConfig) -> Fallible<PluginClient> {
        Self::start_with_launcher(ctx, config, Arc::new(CommandLauncher)).await
    }

    /// Start a supervisor using a custom [`PluginLauncher`] (for in-memory
    /// duplex tests or custom process wrappers).
    ///
    /// # Errors
    /// Returns launcher or handshake failures when initial startup fails.
    pub async fn start_with_launcher(
        ctx: Ctx,
        config: PluginConfig,
        launcher: Arc<dyn PluginLauncher>,
    ) -> Fallible<PluginClient> {
        let label = config
            .expected_provider_id
            .clone()
            .unwrap_or_else(|| config.binary.display().to_string());
        log!(
            ctx,
            info,
            SPAWNING,
            provider = label,
            binary = config.binary.display().to_string()
        );

        let (session, hello, descriptor) =
            match spawn_and_handshake(&ctx, &config, launcher.as_ref(), &label).await {
                Ok(ok) => ok,
                Err(err) => {
                    if err.code() == CHECKSUM_MISMATCH {
                        let detail = err.diagnostic_detail().unwrap_or_default();
                        log!(
                            ctx,
                            error,
                            EV_CHECKSUM_MISMATCH,
                            provider = label,
                            binary = config.binary.display().to_string(),
                            detail = detail.as_str()
                        );
                        log!(
                            ctx,
                            error,
                            FAILED,
                            provider = label,
                            reason = "checksum_mismatch",
                            detail = detail.as_str()
                        );
                    }
                    return Err(err);
                }
            };

        let (health_tx, _) = watch::channel(ProviderHealth::Ready);
        let (stopped_tx, _) = watch::channel(false);
        log!(
            ctx,
            info,
            READY,
            provider = hello.provider_id,
            version = hello.plugin_version
        );

        let state = Arc::new(SupervisorState {
            ctx,
            config,
            active: RwLock::new(Some(Arc::clone(&session.transport))),
            hello: RwLock::new(Some(hello)),
            descriptor: RwLock::new(Some(descriptor)),
            last_error: RwLock::new(None),
            health_tx,
            stopped_tx,
            shutdown: Notify::new(),
            shutting_down: AtomicBool::new(false),
        });

        let loop_state = Arc::clone(&state);
        tokio::spawn(supervise_loop(loop_state, launcher, session));

        Ok(PluginClient { state })
    }
}

/// Cheaply cloneable RPC client handle backed by a supervised plugin process.
#[derive(Clone)]
pub struct PluginClient {
    state: Arc<SupervisorState>,
}

impl PluginClient {
    /// Current supervisor health (`Starting`, `Ready`, `Degraded`, or `Failed`).
    pub fn health(&self) -> ProviderHealth {
        *self.state.health_tx.borrow()
    }

    /// Subscribe to live [`ProviderHealth`] transitions.
    pub fn subscribe_health(&self) -> watch::Receiver<ProviderHealth> {
        self.state.health_tx.subscribe()
    }

    /// Latest validated [`PluginHello`] reported by the plugin process.
    pub fn hello(&self) -> Option<PluginHello> {
        self.state
            .hello
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Latest validated kernel [`ProviderDescriptor`] derived from `PluginHello`.
    pub fn descriptor(&self) -> Option<ProviderDescriptor> {
        self.state
            .descriptor
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Latest supervisor crash or respawn failure detail, cleared when ready.
    pub fn last_error(&self) -> Option<String> {
        self.state
            .last_error
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Execute a unary JSON RPC against the active plugin instance.
    ///
    /// # Errors
    /// Returns `plugin.timeout`, `plugin.rpc_error`, `plugin.unavailable`,
    /// `plugin.failed`, or `plugin.protocol_error`.
    pub async fn call(
        &self,
        op: &str,
        account: Option<PluginAccount>,
        params: serde_json::Value,
        deadline: Duration,
    ) -> Fallible<serde_json::Value> {
        let transport = self.state.active_transport()?;
        transport.call(op, account, params, deadline).await
    }

    /// Execute a unary JSON RPC returning structured plugin `ERR` envelopes
    /// separately so callers (such as `locate`) can classify closed error codes.
    pub(crate) async fn call_classified(
        &self,
        op: &str,
        account: Option<PluginAccount>,
        params: serde_json::Value,
        deadline: Duration,
    ) -> Fallible<Result<serde_json::Value, crate::rpc::ErrEnvelope>> {
        let transport = self.state.active_transport()?;
        transport
            .call_classified(op, account, params, deadline)
            .await
    }

    /// Open a streaming `DATA` RPC (`read` / `timed`) returning optional `RESP`
    /// metadata (or `Value::Null` for pure `DATA`) plus a [`DataStream`].
    ///
    /// # Errors
    /// Returns `plugin.busy` (`503`) past 32 concurrent streams,
    /// `plugin.timeout`, `plugin.rpc_error`, `plugin.unavailable`, or
    /// `plugin.failed`.
    pub async fn call_stream(
        &self,
        op: &str,
        account: Option<PluginAccount>,
        params: serde_json::Value,
        deadline: Duration,
    ) -> Fallible<(serde_json::Value, DataStream)> {
        let transport = self.state.active_transport()?;
        transport.call_stream(op, account, params, deadline).await
    }

    /// Gracefully stop the supervisor and terminate + wait the child process.
    pub async fn shutdown(&self) {
        self.state.shutting_down.store(true, Ordering::Release);
        {
            let guard = self
                .state
                .active
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(transport) = guard.as_ref() {
                transport.send_goaway(Some("host_shutdown"));
            }
        }
        self.state.shutdown.notify_waiters();
        let mut stopped = self.state.stopped_tx.subscribe();
        while !*stopped.borrow() {
            if stopped.changed().await.is_err() {
                break;
            }
        }
    }
}
