//! Thin, removable native HTTP/JSON API module serving `/api/v1/...`.

#![warn(missing_docs)]

mod activity;
mod art;
mod browse;
mod config;
mod diagnostics;
mod diagnostics_store;
mod diagnostics_validate;
mod entities;
pub mod failures;
mod folders;
mod links;
pub mod log_events;
mod lyrics;
mod playlists;
mod profile;
mod providers;
mod providers_discovery;
mod providers_setup;
mod radio;
mod radio_auto;
mod search_unified;
mod stream;
mod stream_resolve;
mod support;
mod sync;
mod system;

use crate::config::Settings;
use crate::support::{ApiModule, ApiState, state};
use std::path::PathBuf;
use std::sync::Arc;
use timbre_edge_api::{LISTEN, auth};
use timbre_edge_config::{Config, ServerSection};
use timbre_kernel::http::Method;
use timbre_kernel::route::RouteHandler;
use timbre_kernel::signals::Started;
use timbre_kernel::{Ctx, Fallible, Guard, Permission, Registry, log};

/// View server diagnostics bundle (admin-only).
pub const DIAGNOSTICS: Permission = Permission::new("api.diagnostics");

fn guard() -> Guard {
    Guard::Requires {
        permission: LISTEN,
        extract: auth::extract_credential,
        deny: auth::deny,
        form_credentials: false,
    }
}

fn diagnostics_guard() -> Guard {
    Guard::Requires {
        permission: DIAGNOSTICS,
        extract: auth::extract_credential,
        deny: auth::deny,
        form_credentials: false,
    }
}

fn configure(ctx: &Ctx) -> Fallible {
    let holder = state(ctx)?;
    let loaded = Settings::load(ctx)?;
    let _ = holder.module().settings.set(loaded);
    if let Some(cfg) = ctx.resource::<Config>()
        && let Ok(server) = cfg.section::<ServerSection>("server")
    {
        let _ = holder.module().data_dir.set(PathBuf::from(server.data_dir));
    }
    Ok(())
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    clippy::unnecessary_wraps,
    reason = "signature is Handler<Started>"
)]
fn on_started(ctx: &Ctx, _: &Started) -> Fallible {
    let cfg = support::settings(ctx);
    log!(
        ctx,
        info,
        log_events::STARTED,
        max_cover_art_size = cfg.max_cover_art_size
    );
    Ok(())
}

/// Authenticated `/api/v1` routes.
const AUTHED_ROUTES: &[(Method, &str, RouteHandler)] = &[
    // Auth.
    (Method::Get, "/api/v1/auth/me", system::me),
    (Method::Post, "/api/v1/auth/logout", system::logout),
    // Delta sync & federated entities.
    (Method::Get, "/api/v1/sync", sync::sync),
    (Method::Get, "/api/v1/entities", entities::batch),
    (
        Method::Post,
        "/api/v1/entities/{id}/archive",
        links::archive,
    ),
    (
        Method::Put,
        "/api/v1/entities/{id}/links/{track}",
        links::pin,
    ),
    (
        Method::Delete,
        "/api/v1/entities/{id}/links/{track}",
        links::reject,
    ),
    (
        Method::Delete,
        "/api/v1/entities/{id}/links/{track}/override",
        links::reset,
    ),
    // Browsing, search & scan.
    (Method::Get, "/api/v1/albums", browse::albums),
    (Method::Get, "/api/v1/albums/{id}", browse::album),
    (Method::Get, "/api/v1/artists", browse::artists),
    (Method::Get, "/api/v1/artists/{id}", browse::artist),
    (
        Method::Get,
        "/api/v1/artists/{id}/tracks",
        browse::artist_tracks,
    ),
    (Method::Get, "/api/v1/tracks/{id}", browse::track),
    (
        Method::Get,
        "/api/v1/tracks/{id}/lyrics",
        lyrics::track_lyrics,
    ),
    (Method::Get, "/api/v1/genres", browse::genres),
    (Method::Get, "/api/v1/search", browse::search),
    (
        Method::Get,
        "/api/v1/search/unified",
        search_unified::search,
    ),
    (Method::Get, "/api/v1/folders", folders::roots),
    (Method::Get, "/api/v1/folders/{id}", folders::folder),
    (Method::Get, "/api/v1/library/scan", system::scan_status),
    (Method::Post, "/api/v1/library/scan", system::start_scan),
    // Artwork.
    (Method::Get, "/api/v1/artwork/{id}", art::artwork),
    (Method::Head, "/api/v1/artwork/{id}", art::artwork),
    // Streaming & transcoding.
    (Method::Get, "/api/v1/stream/{id}", stream::direct),
    (Method::Head, "/api/v1/stream/{id}", stream::direct),
    (
        Method::Post,
        "/api/v1/stream/{id}/decision",
        stream::decision,
    ),
    (
        Method::Get,
        "/api/v1/stream/{id}/transcode",
        stream::transcode,
    ),
    (
        Method::Head,
        "/api/v1/stream/{id}/transcode",
        stream::transcode,
    ),
    // Activity, play queue & bookmarks.
    (
        Method::Post,
        "/api/v1/activity/now-playing",
        activity::now_playing,
    ),
    (
        Method::Post,
        "/api/v1/activity/scrobble",
        activity::scrobble,
    ),
    (
        Method::Put,
        "/api/v1/favorites/{kind}/{id}",
        activity::add_favorite,
    ),
    (
        Method::Delete,
        "/api/v1/favorites/{kind}/{id}",
        activity::remove_favorite,
    ),
    (
        Method::Put,
        "/api/v1/ratings/{kind}/{id}",
        activity::set_rating,
    ),
    (
        Method::Delete,
        "/api/v1/ratings/{kind}/{id}",
        activity::delete_rating,
    ),
    (Method::Get, "/api/v1/play-queue", activity::get_play_queue),
    (Method::Put, "/api/v1/play-queue", activity::save_play_queue),
    (
        Method::Delete,
        "/api/v1/play-queue",
        activity::delete_play_queue,
    ),
    (Method::Get, "/api/v1/bookmarks", activity::list_bookmarks),
    (
        Method::Put,
        "/api/v1/bookmarks/{track_id}",
        activity::save_bookmark,
    ),
    (
        Method::Delete,
        "/api/v1/bookmarks/{track_id}",
        activity::delete_bookmark,
    ),
    // Playlists.
    (Method::Get, "/api/v1/playlists", playlists::list),
    (Method::Post, "/api/v1/playlists", playlists::create),
    (Method::Get, "/api/v1/playlists/{id}", playlists::get),
    (Method::Patch, "/api/v1/playlists/{id}", playlists::update),
    (Method::Delete, "/api/v1/playlists/{id}", playlists::delete),
    // Internet radio and Auto-Radio.
    (Method::Post, "/api/v1/radio/auto", radio_auto::step),
    (Method::Get, "/api/v1/radio/stations", radio::list),
    (Method::Post, "/api/v1/radio/stations", radio::create),
    (Method::Get, "/api/v1/radio/stations/{id}", radio::get),
    (Method::Put, "/api/v1/radio/stations/{id}", radio::update),
    (Method::Delete, "/api/v1/radio/stations/{id}", radio::delete),
    (
        Method::Get,
        "/api/v1/radio/stations/{id}/stream",
        radio::stream,
    ),
    (
        Method::Get,
        "/api/v1/radio/stations/{id}/now-playing",
        radio::now_playing,
    ),
    // External music providers.
    (Method::Get, "/api/v1/providers", providers::list),
    (
        Method::Post,
        "/api/v1/providers/{provider}/link",
        providers::begin_link,
    ),
    (
        Method::Post,
        "/api/v1/providers/{provider}/link/complete",
        providers::complete_link,
    ),
    (
        Method::Delete,
        "/api/v1/providers/{provider}",
        providers::unlink,
    ),
    (
        Method::Post,
        "/api/v1/providers/{provider}/auth/start",
        providers::begin_link,
    ),
    (
        Method::Post,
        "/api/v1/providers/{provider}/auth/complete",
        providers::complete_link,
    ),
    (
        Method::Get,
        "/api/v1/providers/{provider}/config",
        providers_setup::get_config,
    ),
    (
        Method::Put,
        "/api/v1/providers/{provider}/config",
        providers_setup::put_config,
    ),
    (
        Method::Delete,
        "/api/v1/providers/{provider}/config/{key}",
        providers_setup::delete_config_key,
    ),
    (
        Method::Post,
        "/api/v1/providers/{provider}/enabled",
        providers_setup::set_enabled,
    ),
    (
        Method::Get,
        "/api/v1/providers/{provider}/search",
        providers::search,
    ),
    (
        Method::Get,
        "/api/v1/providers/{provider}/collections",
        providers::collections,
    ),
    (
        Method::Get,
        "/api/v1/providers/{provider}/collections/{id}/items",
        providers::collection_items,
    ),
    (
        Method::Get,
        "/api/v1/providers/{provider}/albums/{id}",
        providers_discovery::album,
    ),
    (
        Method::Get,
        "/api/v1/providers/{provider}/artists/{id}",
        providers_discovery::artist,
    ),
    (
        Method::Get,
        "/api/v1/providers/{provider}/related/{id}",
        providers_discovery::related,
    ),
    (
        Method::Post,
        "/api/v1/providers/{provider}/station",
        providers_discovery::station,
    ),
    (
        Method::Get,
        "/api/v1/providers/{provider}/mixes",
        providers_discovery::mixes,
    ),
    (Method::Get, "/api/v1/mixes", providers_discovery::mix_feed),
    (
        Method::Put,
        "/api/v1/providers/{provider}/likes/{id}",
        providers_discovery::like_put,
    ),
    (
        Method::Delete,
        "/api/v1/providers/{provider}/likes/{id}",
        providers_discovery::like_delete,
    ),
    (
        Method::Post,
        "/api/v1/providers/{provider}/playlists/{id}/tracks",
        providers_discovery::playlist_add,
    ),
    (
        Method::Delete,
        "/api/v1/providers/{provider}/playlists/{id}/tracks",
        providers_discovery::playlist_remove,
    ),
];

/// Register `/api/v1` routes, the `api.listen` permission, `[api]` config
/// validation, and startup logging.
///
/// # Errors
/// Returns a registration failure if a route, port, or permission conflicts.
pub fn register(registry: &mut Registry) -> Fallible {
    let module = Arc::new(ApiModule::default());
    registry.config_check(configure);
    registry.provide::<dyn ApiState>(module)?;
    if !registry.has_permission(LISTEN) {
        registry.permission(LISTEN, "Access the native Timbre HTTP API")?;
    }
    registry.permission(
        DIAGNOSTICS,
        "View server diagnostics bundle and redacted log ring",
    )?;
    registry.on::<Started>(on_started);

    registry.route(
        Method::Get,
        "/api/v1/capabilities",
        Guard::Public,
        system::capabilities,
    )?;
    registry.route(
        Method::Post,
        "/api/v1/diagnostics/reports",
        Guard::Public,
        diagnostics::submit_report,
    )?;
    registry.route(
        Method::Get,
        "/api/v1/diagnostics/bundle",
        diagnostics_guard(),
        diagnostics::bundle,
    )?;

    let g = guard();
    for &(method, pattern, handler) in AUTHED_ROUTES {
        registry.route(method, pattern, g, handler)?;
    }

    Ok(())
}
