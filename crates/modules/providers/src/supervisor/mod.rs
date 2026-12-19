//! Process supervisor pool managing configured out-of-process provider
//! plugins, one of which can be restarted at a time.

mod slot;
mod spawn;

use crate::config::PluginEntry;
use crate::failures::ProvidersFailure;
use crate::log_events;
use crate::service::ProvidersCore;
use crate::unified::fanout::join_all;
use crate::vault::{CachedPluginMeta, StoredSettings, Vault};
use slot::{ProviderSlot, audit_hello_hosts};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant};
use timbre_edge_plugin::{PluginClient, PluginHello};
use timbre_kernel::entity::ProviderId;
use timbre_kernel::providers::{ConfigChange, ProviderDescriptor, ProviderHealth};
use timbre_kernel::{BoxFuture, Ctx, Fallible, Secret, log};

/// Snapshot of one provider's status fields for `account_view` and `status`.
pub(crate) struct SlotSummary {
    pub(crate) descriptor: ProviderDescriptor,
    pub(crate) health: ProviderHealth,
    pub(crate) requires_account: bool,
    pub(crate) last_error: Option<String>,
}

/// What the setup view of one provider is computed from.
pub(crate) struct SetupView {
    pub(crate) enabled: bool,
    pub(crate) health: ProviderHealth,
    pub(crate) hello: Option<PluginHello>,
    pub(crate) toml_env: Vec<(String, String)>,
    pub(crate) overrides: Vec<(String, Secret<String>)>,
    pub(crate) last_error: Option<String>,
}

/// Registry of all configured external providers and their supervised clients.
#[derive(Default)]
pub(crate) struct SupervisorPool {
    slots: RwLock<BTreeMap<ProviderId, ProviderSlot>>,
    boot_done: AtomicBool,
}

impl SupervisorPool {
    fn read<T>(&self, provider: &ProviderId, f: impl FnOnce(&ProviderSlot) -> T) -> Option<T> {
        self.slots
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(provider)
            .map(f)
    }

    fn write<T>(&self, provider: &ProviderId, f: impl FnOnce(&mut ProviderSlot) -> T) -> Option<T> {
        self.slots
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(provider)
            .map(f)
    }

    /// Populate static slots from validated `[providers.plugins.*]` settings.
    pub(crate) fn configure(&self, entries: &[PluginEntry]) {
        let mut guard = self.slots.write().unwrap_or_else(PoisonError::into_inner);
        guard.clear();
        for entry in entries {
            guard.insert(entry.id.clone(), ProviderSlot::new(entry));
        }
        self.boot_done.store(entries.is_empty(), Ordering::Release);
    }

    /// Apply what operators stored before the first start.
    pub(crate) fn apply_stored(&self, stored: BTreeMap<ProviderId, StoredSettings>) {
        let mut guard = self.slots.write().unwrap_or_else(PoisonError::into_inner);
        for (provider, settings) in stored {
            if let Some(slot) = guard.get_mut(&provider) {
                if let Some(enabled) = settings.enabled {
                    slot.enabled = enabled;
                    if !enabled {
                        slot.fallback_health = ProviderHealth::Disabled;
                    }
                }
                slot.overrides = settings.values;
            }
        }
    }

    /// Populate cached `display_name` / `version` entries from SQLite before
    /// spawning plugins so disabled or starting slots keep their real version.
    pub(crate) fn apply_cached_meta(&self, cached: BTreeMap<ProviderId, CachedPluginMeta>) {
        let mut guard = self.slots.write().unwrap_or_else(PoisonError::into_inner);
        for (provider, meta) in cached {
            if let Some(slot) = guard.get_mut(&provider) {
                slot.cached_meta = Some(meta);
            }
        }
    }

    /// Wait up to `budget` for initial parallel plugin startup to finish.
    /// Returns immediately once initial startup has completed.
    pub(crate) async fn wait_initial_startup(&self, ctx: &Ctx, budget: Duration) {
        if self.boot_done.load(Ordering::Acquire) || budget.is_zero() {
            return;
        }
        let deadline = Instant::now() + budget;
        while !self.boot_done.load(Ordering::Acquire) {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            if remaining.is_zero() {
                break;
            }
            ctx.sleep(remaining.min(Duration::from_millis(25))).await;
        }
    }

    /// Spawn and handshake every enabled plugin concurrently so one slow
    /// binary never holds the rest in `Starting` state.
    pub(crate) async fn start_all(&self, core: &Arc<ProvidersCore>, ctx: &Ctx) {
        let ids: Vec<ProviderId> = self
            .slots
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|(_, slot)| slot.enabled)
            .map(|(id, _)| id.clone())
            .collect();
        let starts: Vec<_> = ids.iter().map(|id| self.restart(core, ctx, id)).collect();
        let _ = join_all(starts).await;
        self.boot_done.store(true, Ordering::Release);
    }

    /// Stop `provider`'s process if one runs, then start it again with the
    /// slot's current settings when it is enabled. Other plugins keep
    /// running.
    pub(crate) async fn restart(
        &self,
        core: &Arc<ProvidersCore>,
        ctx: &Ctx,
        provider: &ProviderId,
    ) {
        let Some((generation, old, plan)) = self.write(provider, |slot| {
            slot.generation = slot.generation.wrapping_add(1);
            slot.fallback_health = if slot.enabled {
                ProviderHealth::Starting
            } else {
                ProviderHealth::Disabled
            };
            let old = slot.client.take();
            if let Some(hello) = old.as_ref().and_then(PluginClient::hello) {
                slot.last_hello = Some(hello);
            }
            let plan = slot
                .enabled
                .then(|| (slot.entry.clone(), slot.overrides.clone()));
            (slot.generation, old, plan)
        }) else {
            return;
        };
        if let Some(old) = old {
            old.shutdown().await;
        }
        let Some((entry, overrides)) = plan else {
            return;
        };
        let result = spawn::spawn(core, ctx, &entry, &overrides).await;
        let persisted_meta = if let Ok(client) = &result
            && let Some(hello) = client.hello()
        {
            audit_hello_hosts(ctx, &entry, &hello);
            Some(CachedPluginMeta {
                sha256: entry.sha256.clone(),
                display_name: hello.display_name,
                version: hello.plugin_version,
            })
        } else {
            None
        };
        if let Some(meta) = &persisted_meta {
            spawn::persist_meta(ctx, &entry, meta).await;
        }
        if let Err(err) = &result {
            let detail = err
                .diagnostic_detail()
                .unwrap_or_else(|| err.public_message().to_owned());
            log!(
                ctx,
                error,
                log_events::PROVIDER_FAILED,
                provider = entry.id.as_str(),
                code = err.code().as_str(),
                reason = detail.as_str()
            );
        }
        let stale = self.write(provider, |slot| {
            if slot.generation != generation {
                return result.ok();
            }
            match result {
                Ok(client) => {
                    slot.last_hello = client.hello().or_else(|| slot.last_hello.take());
                    if let Some(meta) = persisted_meta {
                        slot.cached_meta = Some(meta);
                    }
                    slot.client = Some(client);
                    slot.fallback_health = ProviderHealth::Ready;
                    slot.last_error = None;
                    core.breaker.reset(Some(ctx), provider, "reloaded");
                }
                Err(err) => {
                    let detail = err
                        .diagnostic_detail()
                        .unwrap_or_else(|| err.public_message().to_owned());
                    slot.fallback_health = ProviderHealth::Failed;
                    slot.last_error = Some(format!("{}: {detail}", err.code().as_str()));
                }
            }
            None
        });
        if let Some(Some(client)) = stale {
            client.shutdown().await;
        }
    }

    /// Merge setting changes into the slot; `None` values remove a key.
    pub(crate) fn apply_changes(&self, provider: &ProviderId, changes: &[ConfigChange]) {
        self.write(provider, |slot| {
            for change in changes {
                slot.overrides.retain(|(key, _)| key != &change.key);
                if let Some(value) = &change.value {
                    slot.overrides.push((change.key.clone(), value.clone()));
                }
            }
            slot.overrides.sort_by(|a, b| a.0.cmp(&b.0));
        });
    }

    /// Set the slot's switch; returns `false` for an unknown provider.
    pub(crate) fn set_enabled(&self, provider: &ProviderId, enabled: bool) -> bool {
        self.write(provider, |slot| slot.enabled = enabled)
            .is_some()
    }

    /// What the setup view of `provider` is computed from.
    pub(crate) fn setup_view(&self, provider: &ProviderId) -> Option<SetupView> {
        self.read(provider, |slot| SetupView {
            enabled: slot.enabled,
            health: slot.health(),
            hello: slot.hello(),
            toml_env: slot.entry.env.clone(),
            overrides: slot.overrides.clone(),
            last_error: slot.current_last_error(),
        })
    }

    /// Every configured provider id, sorted.
    pub(crate) fn ids(&self) -> Vec<ProviderId> {
        self.slots
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned()
            .collect()
    }

    /// Gracefully shut down every supervised plugin child process.
    pub(crate) async fn shutdown_all(&self) {
        let clients: Vec<PluginClient> = {
            let mut guard = self.slots.write().unwrap_or_else(PoisonError::into_inner);
            guard
                .values_mut()
                .filter_map(|slot| {
                    slot.generation = slot.generation.wrapping_add(1);
                    slot.client.take()
                })
                .collect()
        };
        for client in clients {
            client.shutdown().await;
        }
    }

    /// Look up the active [`PluginClient`] for `provider`.
    pub(crate) fn client(&self, provider: &ProviderId) -> Fallible<PluginClient> {
        let guard = self.slots.read().unwrap_or_else(PoisonError::into_inner);
        let Some(slot) = guard.get(provider) else {
            return Err(ProvidersFailure::UnknownProvider(provider.as_str().to_owned()).boxed());
        };
        if let Some(client) = &slot.client {
            return Ok(client.clone());
        }
        Err(ProvidersFailure::Unavailable(format!(
            "provider `{}` is {}",
            provider.as_str(),
            slot.health().as_str()
        ))
        .boxed())
    }

    /// Return whether `provider` is configured and requires a linked user account.
    pub(crate) fn requires_account(&self, provider: &ProviderId) -> Option<bool> {
        self.read(provider, ProviderSlot::requires_account)
    }

    /// Return the effective outbound host allowlist for `provider`.
    pub(crate) fn allowed_hosts(&self, provider: &ProviderId) -> Vec<String> {
        self.read(provider, ProviderSlot::allowed_hosts)
            .unwrap_or_default()
    }

    /// Return the admin-configured outbound proxy URL for `provider`, if any.
    pub(crate) fn proxy_url(&self, provider: &ProviderId) -> Option<Secret<String>> {
        self.read(provider, |slot| slot.entry.proxy_url.clone())
            .flatten()
    }

    /// Return synchronous status summaries for all configured providers.
    pub(crate) fn summaries(&self) -> Vec<SlotSummary> {
        self.slots
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .map(summarize)
            .collect()
    }

    /// Return one provider's synchronous status summary if configured.
    pub(crate) fn summary(&self, provider: &ProviderId) -> Option<SlotSummary> {
        self.read(provider, summarize)
    }

    /// Number of configured providers.
    pub(crate) fn len(&self) -> usize {
        self.slots
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

fn summarize(slot: &ProviderSlot) -> SlotSummary {
    SlotSummary {
        descriptor: slot.descriptor(),
        health: slot.health(),
        requires_account: slot.requires_account(),
        last_error: slot.current_last_error(),
    }
}

/// Kernel-managed background job booting accounts + plugin supervisors and
/// cleanly shutting down child processes on server shutdown.
pub(crate) fn supervise_job(ctx: Ctx) -> BoxFuture<Fallible> {
    Box::pin(async move {
        let holder = crate::state(&ctx)?;
        let core = holder.core();
        let settings = core.settings()?;

        let key_path = settings.key_file.clone();
        let core_boot = Arc::clone(&core);
        let work_ctx = ctx.clone();
        match ctx
            .blocking(move || {
                let summaries = core_boot.vault.load_boot_summaries(&work_ctx, &key_path)?;
                let stored = core_boot.vault.load_settings(&work_ctx, &key_path)?;
                let meta = Vault::load_plugin_meta(&work_ctx).unwrap_or_default();
                Ok::<_, Box<dyn timbre_kernel::Failure>>((summaries, stored, meta))
            })
            .await
        {
            Ok(Ok((summaries, stored, meta))) => {
                core.accounts.replace_all(summaries);
                core.supervisor.apply_stored(stored);
                core.supervisor.apply_cached_meta(meta);
            }
            Ok(Err(err)) | Err(err) => {
                log!(
                    ctx,
                    warn,
                    log_events::CONFIG_UNREADABLE,
                    reason = err.code().as_str()
                );
            }
        }

        core.supervisor.start_all(&core, &ctx).await;
        let configured = u64::try_from(core.supervisor.len()).unwrap_or(u64::MAX);
        log!(ctx, info, log_events::STARTED, configured = configured);

        ctx.shutdown().await;
        core.supervisor.shutdown_all().await;
        Ok(())
    })
}
