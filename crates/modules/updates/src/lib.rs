//! Update checks and verified updates of the server and its plugins.
//!
//! A job asks GitHub at most once a day (with the cached `ETag`) for the
//! latest server and plugin releases and keeps the answer in
//! `<data_dir>/updates.json`; `GET /api/v1/updates` shows that answer to
//! admins. Updating is a CLI command only, `timbre update` and
//! `timbre providers update`, so no HTTP request can replace a binary.

mod check;
mod commands;
mod config;
pub mod failures;
pub mod log_events;
mod route;

use timbre_edge_api::{LISTEN, auth};
use timbre_kernel::http::Method;
use timbre_kernel::signals::Started;
use timbre_kernel::{Ctx, Fallible, Guard, Permission, Registry};

/// See the latest server and plugin releases the update check found.
pub const VIEW: Permission = Permission::new("updates.view");

/// Register the check job, the status route, its permission, the update
/// commands and the startup cleanup of files an earlier update left.
///
/// # Errors
/// Propagates the kernel's refusal of a duplicate registration.
pub fn register(registry: &mut Registry) -> Fallible {
    registry.config_check(|ctx| config::Settings::load(ctx).map(|_| ()));
    registry.permission(VIEW, "See whether a newer server or plugin release is out")?;
    if !registry.has_permission(LISTEN) {
        registry.permission(LISTEN, "Access the native Timbre HTTP API")?;
    }
    registry.route(
        Method::Get,
        "/api/v1/updates",
        Guard::Requires {
            permission: VIEW,
            extract: auth::extract_credential,
            deny: auth::deny,
            form_credentials: false,
        },
        route::status,
    )?;
    registry.command(
        "update",
        "update the server from its latest verified release: update [--check | --dismiss]",
        commands::update,
    )?;
    registry.command(
        "providers update",
        "update the configured plugins from their latest verified release: providers update [--check]",
        commands::providers_update,
    )?;
    registry.job(log_events::CHECK, check::job)?;
    registry.on::<Started>(on_started);
    Ok(())
}

/// Remove the `.old` binaries an earlier update left next to the server and
/// the configured plugins, now that nothing runs from them.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    clippy::unnecessary_wraps,
    reason = "the signature is Handler<Started>"
)]
fn on_started(ctx: &Ctx, _: &Started) -> Fallible {
    if let Ok(exe) = timbre_edge_release::running_exe() {
        timbre_edge_release::cleanup_stale(ctx, &exe);
    }
    if let Ok(configured) = commands::configured(ctx) {
        for plugin in configured.pins {
            timbre_edge_release::cleanup_stale(ctx, &plugin.binary);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
