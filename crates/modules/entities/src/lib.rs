//! Durable per-user canonical remote entity store and delta sync module.

#![warn(missing_docs)]

mod archive;
mod autolink;
mod config;
pub mod failures;
pub mod log_events;
mod manual;
mod service;
mod store;
mod sweep;
mod sync_read;

#[cfg(test)]
mod tests;

use crate::config::{Settings, shared_db};
use crate::failures::EntitiesFailure;
use crate::service::EntitiesService;
use std::sync::Arc;
use timbre_kernel::entities::Entities;
use timbre_kernel::signals::{CatalogIndexed, ProviderUnlinked, UserRemoved};
use timbre_kernel::{Ctx, Fallible, Port, Registry, log};

trait EntitiesState: Port {
    fn settings(&self) -> Settings;
    fn set_settings(&self, settings: Settings);
}

impl EntitiesState for EntitiesService {
    fn settings(&self) -> Settings {
        self.settings.get().copied().unwrap_or_default()
    }

    fn set_settings(&self, settings: Settings) {
        let _ = self.settings.set(settings);
    }
}

pub(crate) fn state(ctx: &Ctx) -> Fallible<Arc<dyn EntitiesState>> {
    ctx.ports()
        .get::<dyn EntitiesState>()
        .ok_or_else(|| EntitiesFailure::NotConfigured.boxed())
}

fn configure(ctx: &Ctx) -> Fallible {
    let holder = state(ctx)?;
    holder.set_settings(Settings::load(ctx)?);
    Ok(())
}

fn on_provider_unlinked(ctx: &Ctx, signal: &ProviderUnlinked) -> Fallible {
    let removed = shared_db(ctx)?
        .get(ctx)?
        .write(|tx| store::purge_provider(tx, &signal.user, &signal.provider))?;
    if removed > 0 {
        log!(
            ctx,
            info,
            log_events::PROVIDER_PURGED,
            user = signal.user.as_str(),
            provider = signal.provider.as_str(),
            entities = u64::try_from(removed).unwrap_or(u64::MAX)
        );
    }
    Ok(())
}

fn on_user_removed(ctx: &Ctx, signal: &UserRemoved) -> Fallible {
    let removed = shared_db(ctx)?
        .get(ctx)?
        .write(|tx| store::purge_user(tx, &signal.user))?;
    if removed > 0 {
        log!(
            ctx,
            info,
            log_events::USER_PURGED,
            user = signal.user.as_str(),
            entities = u64::try_from(removed).unwrap_or(u64::MAX)
        );
    }
    Ok(())
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "signature is Handler<CatalogIndexed>"
)]
fn on_catalog_indexed(ctx: &Ctx, _: &CatalogIndexed) -> Fallible {
    autolink::reconcile(ctx, None).map(|_| ())
}

/// Register the `entities` module, its SQLite migration, `Entities` port,
/// unlink/user-removal handlers, and periodic sweep job.
///
/// # Errors
/// Returns a registration failure if a port, migration, or job conflicts.
pub fn register(registry: &mut Registry) -> Fallible {
    let service = Arc::new(EntitiesService::default());
    registry.config_check(configure);
    registry.migration("entities", 1, include_str!("schema.sql"))?;
    registry.migration("entities", 2, include_str!("meta.sql"))?;
    registry.migration("entities", 3, include_str!("links.sql"))?;
    registry.migration("entities", 4, include_str!("art_scope.sql"))?;
    registry.permission(
        archive::ARCHIVE,
        "Download remote tracks into the shared library",
    )?;
    registry.provide::<dyn Entities>(service.clone())?;
    registry.provide::<dyn EntitiesState>(service)?;
    registry.on::<ProviderUnlinked>(on_provider_unlinked);
    registry.on::<UserRemoved>(on_user_removed);
    registry.on::<CatalogIndexed>(on_catalog_indexed);
    registry.job(log_events::SWEEP, sweep::sweep_job)?;
    Ok(())
}
