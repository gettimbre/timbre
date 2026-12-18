//! External music provider coordinator, encrypted credential vault,
//! supervised plugin lifecycle, and remote artwork (`pa~<32-hex>`) caching.

#![warn(missing_docs)]

mod accounts;
mod art;
mod browse;
mod circuit;
mod config;
mod discovery;
pub mod failures;
mod fallback;
mod flight;
mod link_state;
pub mod log_events;
mod mixes;
mod open;
mod permits;
mod service;
mod setup;
mod snapshot_cache;
mod supervisor;
mod unified;
mod vault;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_art;
#[cfg(test)]
mod tests_discovery;
#[cfg(test)]
mod tests_link_state;
#[cfg(test)]
mod tests_locators;
#[cfg(test)]
mod tests_mixes;
#[cfg(test)]
mod tests_setup;

pub use config::{ArtFetchPolicyOverride, StreamFetchPolicyOverride};
pub use setup::MANAGE;

use crate::config::Settings;
use crate::failures::ProvidersFailure;
use crate::service::{ProvidersCore, ProvidersService};
use std::sync::Arc;
use timbre_kernel::providers::{
    PlaybackFallback, ProviderDiscovery, ProviderSetup, Providers, RemoteArtwork, UnifiedSearch,
};
use timbre_kernel::signals::UserRemoved;
use timbre_kernel::{Ctx, Fallible, Port, Registry, log};

trait ProvidersState: Port {
    fn core(&self) -> Arc<ProvidersCore>;
}

impl ProvidersState for ProvidersService {
    fn core(&self) -> Arc<ProvidersCore> {
        Arc::clone(&self.core)
    }
}

pub(crate) fn state(ctx: &Ctx) -> Fallible<Arc<dyn ProvidersState>> {
    ctx.ports()
        .get::<dyn ProvidersState>()
        .ok_or_else(|| ProvidersFailure::NotConfigured.boxed())
}

fn configure(ctx: &Ctx) -> Fallible {
    let holder = state(ctx)?;
    let loaded = Settings::load(ctx)?;
    holder.core().configure(loaded);
    Ok(())
}

fn on_user_removed(ctx: &Ctx, signal: &UserRemoved) -> Fallible {
    let holder = state(ctx)?;
    let core = holder.core();
    let purged = vault::Vault::purge_user(ctx, &signal.user)?;
    core.accounts.remove_user(&signal.user);
    core.pending_links.remove_user(&signal.user);
    if let Some(cache) = core.snapshots() {
        cache.invalidate_user(&signal.user);
    }
    core.locators.invalidate_user(&signal.user);
    core.fallbacks.purge_user(ctx, &signal.user);
    if purged > 0 {
        log!(
            ctx,
            info,
            log_events::USER_PURGED,
            user = signal.user.as_str(),
            accounts = u64::try_from(purged).unwrap_or(u64::MAX)
        );
    }
    Ok(())
}

/// Register the `providers` module, its SQLite schema, the `Providers`,
/// `RemoteArtwork`, `ProviderDiscovery`, `ProviderSetup` and
/// `PlaybackFallback` ports, the
/// `providers.manage` permission, the user-removal signal handler and the
/// plugin supervisor job.
///
/// # Errors
/// Returns a registration failure if a port, migration, or job conflicts.
pub fn register(registry: &mut Registry) -> Fallible {
    let service = Arc::new(ProvidersService::new());
    registry.config_check(configure);
    registry.migration("providers", 1, include_str!("schema.sql"))?;
    registry.migration("providers", 2, include_str!("schema_2.sql"))?;
    registry.migration("providers", 3, include_str!("schema_3.sql"))?;
    registry.migration("providers", 4, include_str!("schema_4.sql"))?;
    registry.permission(
        MANAGE,
        "Change provider plugin settings and turn plugins on or off",
    )?;
    registry.provide::<dyn Providers>(service.clone())?;
    registry.provide::<dyn RemoteArtwork>(service.clone())?;
    registry.provide::<dyn ProviderDiscovery>(service.clone())?;
    registry.provide::<dyn ProviderSetup>(service.clone())?;
    registry.provide::<dyn PlaybackFallback>(service.clone())?;
    registry.provide::<dyn UnifiedSearch>(service.clone())?;
    registry.provide::<dyn ProvidersState>(service)?;
    registry.on::<UserRemoved>(on_user_removed);
    registry.job(log_events::SUPERVISE, supervisor::supervise_job)?;
    Ok(())
}
