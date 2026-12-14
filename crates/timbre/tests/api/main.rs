//! Full-stack `/api/v1` integration tests over real SQLite modules, verifying
//! Cyrillic search folding, Enhanced LRC leading cues, live streaming/transcode,
//! artwork cache headers, scrobble idempotency, playlist concurrency, device
//! logout, and removability tolerance when any single module is absent.

mod checks;
mod harness;

use harness::ApiStack;
use timbre_kernel::Ctx;
use timbre_kernel::activity::Activity;
use timbre_kernel::artwork::Artwork;
use timbre_kernel::catalog::Catalog;
use timbre_kernel::directory::{DeviceControl, Directory};
use timbre_kernel::entities::Entities;
use timbre_kernel::folders::Folders;
use timbre_kernel::http::Method;
use timbre_kernel::media::Media;
use timbre_kernel::playlists::Playlists;
use timbre_kernel::providers::{Providers, RemoteArtwork};

#[test]
fn full_stack_native_api_and_removability_tolerance() {
    let stack = ApiStack::new("full");
    if !stack.has_route(Method::Get, "/api/v1/capabilities") {
        return;
    }

    let ctx = Ctx::root(&stack.kernel);
    let has_catalog = ctx.ports().get::<dyn Catalog>().is_some();
    let has_media = ctx.ports().get::<dyn Media>().is_some();
    let has_artwork = ctx.ports().get::<dyn Artwork>().is_some();
    let has_folders = ctx.ports().get::<dyn Folders>().is_some();
    let has_playlists = ctx.ports().get::<dyn Playlists>().is_some();
    let has_activity = ctx.ports().get::<dyn Activity>().is_some();
    let has_dir = ctx.ports().get::<dyn Directory>().is_some();
    let has_dev_ctl = ctx.ports().get::<dyn DeviceControl>().is_some();
    let has_providers = ctx.ports().get::<dyn Providers>().is_some();
    let has_remote_art = ctx.ports().get::<dyn RemoteArtwork>().is_some();
    let has_entities = ctx.ports().get::<dyn Entities>().is_some();

    let (st, cap) = stack.json(Method::Get, "/api/v1/capabilities", &[], &[], &[]);
    assert_eq!(st, 200);
    assert_eq!(cap["protocol"], "v1");
    let mods: Vec<&str> = cap["modules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(mods.contains(&"catalog"), has_catalog);
    assert_eq!(mods.contains(&"stream"), has_media);
    assert_eq!(mods.contains(&"artwork"), has_artwork);
    assert_eq!(mods.contains(&"folders"), has_folders);
    assert_eq!(mods.contains(&"playlists"), has_playlists);
    assert_eq!(mods.contains(&"activity"), has_activity);
    assert_eq!(mods.contains(&"directory"), has_dir);
    assert_eq!(mods.contains(&"device_control"), has_dev_ctl);
    assert_eq!(mods.contains(&"providers"), has_providers);
    assert_eq!(mods.contains(&"remote_artwork"), has_remote_art);
    assert_eq!(mods.contains(&"entities"), has_entities);

    let (Some(alice_key), Some(bob_key)) = (stack.alice_key.as_deref(), stack.bob_key.as_deref())
    else {
        let (st, err) = stack.json(
            Method::Get,
            "/api/v1/auth/me",
            &[],
            &[("x-timbre-key", "any")],
            &[],
        );
        assert_eq!(st, 401);
        assert_eq!(err["error"]["code"], "api.auth_unsupported");
        return;
    };

    checks::auth_and_scan(&stack, alice_key, bob_key, has_catalog);
    if has_catalog {
        let track_id =
            checks::catalog_lyrics_and_folders(&stack, alice_key, has_folders, has_artwork);
        if has_media {
            checks::media_and_transcode(&stack, alice_key, &track_id);
        }
        checks::activity_and_playlists(&stack, alice_key, &track_id, has_activity, has_playlists);
        if has_artwork && has_playlists {
            checks::playlist_artwork_cache(&stack, alice_key, &track_id);
        }
    } else {
        let (st, err) = stack.json(
            Method::Get,
            "/api/v1/albums",
            &[],
            &[("x-timbre-key", alice_key)],
            &[],
        );
        assert_eq!(st, 501);
        assert_eq!(err["error"]["code"], "api.unavailable");
    }

    if has_dev_ctl {
        checks::logout_revocation(&stack, alice_key, bob_key);
    }
}

#[test]
fn update_status_is_admin_only_and_has_the_contract_shape() {
    let stack = ApiStack::new("updates");
    if !stack.has_route(Method::Get, "/api/v1/updates") {
        return;
    }
    let (Some(alice_key), Some(bob_key)) = (stack.alice_key.as_deref(), stack.bob_key.as_deref())
    else {
        return;
    };
    let (status, _) = stack.json(Method::Get, "/api/v1/updates", &[], &[], &[]);
    assert_eq!(status, 401);
    let (status, body) = stack.json(
        Method::Get,
        "/api/v1/updates",
        &[],
        &[("x-timbre-key", bob_key)],
        &[],
    );
    assert_eq!(status, 403, "a user without updates.view: {body}");

    let (status, body) = stack.json(
        Method::Get,
        "/api/v1/updates",
        &[],
        &[("x-timbre-key", alice_key)],
        &[],
    );
    assert_eq!(status, 200);
    let install = body["server"]["install"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let command = match install.as_str() {
        "standalone" => "timbre update",
        "docker" => "docker compose pull && docker compose up -d",
        other => panic!("a test binary is no {other} install"),
    };
    // No check has run in this data dir, so nothing is known yet.
    assert_eq!(
        body,
        timbre_edge_api::serde_json::json!({
            "check_enabled": true,
            "server": {
                "current": env!("CARGO_PKG_VERSION"),
                "latest": null,
                "release_url": null,
                "checked_at": null,
                "install": install,
                "command": command
            },
            "providers": {
                "current": null,
                "latest": null,
                "release_url": null,
                "command": "timbre providers update"
            }
        })
    );
}
