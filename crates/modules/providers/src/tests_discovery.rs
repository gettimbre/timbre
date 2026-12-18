//! Real `provider-fixture` tests for extended item metadata, the optional
//! discovery operations and capability gating.

use crate::tests::{TempDir, build_fixture};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use timbre_edge_config::Config;
use timbre_edge_runtime::TokioRuntime;
use timbre_edge_sqlite::SharedDatabase;
use timbre_kernel::entity::{EntityKind, EntityRef, ProviderId};
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::{
    CollectionKind, LibraryWrite, ProviderDiscovery, Providers, SearchQuery, StationAction,
    StationRequest,
};
use timbre_kernel::testing::Shared;
use timbre_kernel::{Ctx, Format, LogFilter, Logger, PageRequest, Registry, Resources, Runtime};

pub(crate) fn with_fixture<F, Fut>(label: &str, plugin_toml: &str, body: F)
where
    F: FnOnce(Ctx) -> Fut,
    Fut: Future<Output = ()>,
{
    let (bin, sha256) = build_fixture();
    let dir = TempDir::new(label);
    let db_path = dir.path().join("timbre.db");
    let toml = format!(
        "[server]\ndata_dir = {:?}\n\n[providers.plugins.fixture]\nbinary = {:?}\nsha256 = {:?}\n{plugin_toml}",
        dir.path().display().to_string(),
        bin.display().to_string(),
        sha256
    );
    let config = Config::parse_str_without_env("test.toml", &toml).expect("parse config");
    TokioRuntime::block_on(async move {
        let runtime = TokioRuntime::current();
        let reg = Registry::new()
            .module("providers", crate::register)
            .expect("register");
        let res = Resources::new()
            .with(Arc::new(config))
            .expect("config resource")
            .with(Arc::new(SharedDatabase::new(db_path, |_, _| Ok(()))))
            .expect("db resource");
        let logger = Logger::new(
            LogFilter::parse("warn").unwrap_or_default(),
            Format::Json,
            Box::new(Shared::default()),
            timbre_kernel::testing::fixed,
        );
        let kernel = reg.finish_with_resources(logger, runtime as Arc<dyn Runtime>, res);
        kernel.check_config().expect("config check");
        let ctx = Ctx::root(&kernel);
        let holder = crate::state(&ctx).expect("state");
        let core = holder.core();
        core.supervisor.start_all(&core, &ctx).await;
        body(ctx).await;
        core.supervisor.shutdown_all().await;
    })
    .expect("tokio");
}

pub(crate) fn names() -> (UserName, ProviderId) {
    (
        UserName::parse_canonical("alice").expect("alice"),
        ProviderId::parse("fixture").expect("fixture"),
    )
}

pub(crate) fn track(native: &str) -> EntityRef {
    EntityRef::remote(
        ProviderId::parse("fixture").expect("id"),
        EntityKind::Track,
        native,
    )
    .expect("ref")
}

#[test]
fn account_optional_plugin_serves_metadata_and_discovery_without_a_link() {
    let env = "[providers.plugins.fixture.env]\nTIMBRE_FIXTURE_ACCOUNT_OPTIONAL = \"1\"\n";
    with_fixture("discovery", env, |ctx| async move {
        let (alice, fixture) = names();
        let providers = ctx.ports().get::<dyn Providers>().expect("Providers");
        let discovery = ctx
            .ports()
            .get::<dyn ProviderDiscovery>()
            .expect("discovery");

        let page = providers
            .search(&ctx, &alice, &fixture, SearchQuery::any_kind("x"), 10, 0)
            .await
            .expect("unlinked search on an account-optional plugin");
        let t1 = page
            .items
            .items
            .iter()
            .find(|i| i.entity_ref.native.as_str() == "t1")
            .expect("t1");
        let snap = &t1.snapshot;
        assert_eq!(snap.meta.release_date.as_deref(), Some("2026-03-14"));
        assert_eq!(snap.meta.genres, ["Electronic", "House"]);
        assert_eq!(snap.meta.bpm, Some(124));
        assert_eq!(snap.meta.loudness.lufs, Some(-10.5));
        assert_eq!(snap.meta.formats.len(), 2);
        assert_eq!(snap.meta.formats[1].codec, "flac");
        assert_eq!(snap.meta.formats[1].bit_depth, Some(16));
        assert_eq!(snap.artists[1].role.as_deref(), Some("featured"));
        assert_eq!(t1.unknown_fields, ["fixture_mood"]);
        assert_eq!(
            snap.meta.ext.as_deref(),
            Some(r#"{"fixture_mood":"calm","fixture_rank":1}"#)
        );

        let albums_only = SearchQuery {
            text: "x".to_owned(),
            kinds: vec![EntityKind::Album],
        };
        let page = providers
            .search(&ctx, &alice, &fixture, albums_only, 10, 0)
            .await
            .expect("album search");
        let kinds: Vec<_> = page.items.items.iter().map(|i| i.entity_ref.kind).collect();
        assert_eq!(kinds, [EntityKind::Album]);

        let lyrics = discovery
            .lyrics(&ctx, &alice, track("t1"))
            .await
            .expect("lyrics");
        assert_eq!(lyrics.len(), 1);
        assert!(lyrics[0].synced);
        assert_eq!(
            lyrics[0].lines[1].start,
            Some(Duration::from_millis(12_500))
        );
        let plain = discovery
            .lyrics(&ctx, &alice, track("t2"))
            .await
            .expect("plain lyrics");
        assert!(!plain[0].synced);
        assert_eq!(&*plain[0].lines[1].text, "Second plain line");

        let album_ref = EntityRef::remote(fixture.clone(), EntityKind::Album, "al1").expect("al");
        let album = discovery
            .album(&ctx, &alice, album_ref)
            .await
            .expect("album");
        assert_eq!(album.album.snapshot.meta.album_type.as_deref(), Some("ep"));
        assert_eq!(album.tracks.len(), 2);

        let start = discovery
            .station(
                &ctx,
                &alice,
                StationRequest {
                    provider: fixture.clone(),
                    action: StationAction::Start,
                    seed: Some(track("t1")),
                    station: None,
                    session: None,
                    event: None,
                    track: None,
                    position_ms: None,
                },
            )
            .await
            .expect("station start");
        assert_eq!(start.session, "st-t1");
        assert_eq!(start.items.len(), 2);

        let like = LibraryWrite::Like {
            target: track("t1"),
            liked: true,
        };
        let err = discovery
            .write(&ctx, &alice, &fixture, like)
            .await
            .expect_err("writes need a linked account");
        assert_eq!(err.status(), 409);
    });
}

#[test]
fn legacy_plugin_rejects_new_operations_and_still_requires_a_link() {
    let env = "[providers.plugins.fixture.env]\nTIMBRE_FIXTURE_LEGACY = \"1\"\n";
    with_fixture("legacy", env, |ctx| async move {
        let (alice, fixture) = names();
        let providers = ctx.ports().get::<dyn Providers>().expect("Providers");
        let discovery = ctx
            .ports()
            .get::<dyn ProviderDiscovery>()
            .expect("discovery");

        let err = providers
            .search(&ctx, &alice, &fixture, SearchQuery::any_kind("x"), 10, 0)
            .await
            .expect_err("oauth plugin without account_optional");
        assert_eq!(err.status(), 409);

        let err = discovery
            .lyrics(&ctx, &alice, track("t1"))
            .await
            .expect_err("lyrics not advertised");
        assert_eq!(err.status(), 501);

        let err = providers
            .collections(
                &ctx,
                &alice,
                &fixture,
                CollectionKind::LikedTracks,
                PageRequest {
                    limit: 10,
                    cursor: None,
                },
            )
            .await
            .expect_err("typed collections not advertised");
        assert_eq!(err.status(), 501);
    });
}

#[test]
fn unknown_remote_track_is_not_found_with_a_stable_code() {
    let env = "[providers.plugins.fixture.env]\nTIMBRE_FIXTURE_ACCOUNT_OPTIONAL = \"1\"\n";
    with_fixture("not-found", env, |ctx| async move {
        let (alice, _) = names();
        let providers = ctx.ports().get::<dyn Providers>().expect("Providers");
        let err = providers
            .probe_head(&ctx, &alice, track("missing"), Vec::new())
            .await
            .expect_err("unknown track");
        assert_eq!(err.status(), 404);
        assert_eq!(err.code().as_str(), "plugin.not_found");
    });
}
