//! Multi-user local library access isolation under `[library] require_permission = true`.

#[expect(
    dead_code,
    reason = "each test binary uses a subset of the shared fixture"
)]
mod support;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use support::{FIRST, Fixture};
use timbre_edge_config::Config;
use timbre_edge_sqlite::SharedDatabase;
use timbre_kernel::artwork::Artwork;
use timbre_kernel::catalog::{
    AlbumOrder, Catalog, RandomTracksFilter, SearchWindow, SearchWindows, TrackKey,
};
use timbre_kernel::credential::{
    Credential, CredentialKind, CredentialProvider, RejectReason, Verdict,
};
use timbre_kernel::http::{Body, Method, Request, Response};
use timbre_kernel::identity::{Identity, UserName};
use timbre_kernel::library_tree::LibraryTree;
use timbre_kernel::{
    BoxFuture, Ctx, Extraction, Format, Guard, Kernel, LogFilter, Logger, Permission, Registry,
    Resources, RouteMatch, Secret, SyncCursor, ThreadRuntime, block_on,
};

const LISTEN: Permission = Permission::new("test.listen");
const READ_LIB: Permission = Permission::new("library.read");

struct CaptureCtx(std::sync::Mutex<Option<Ctx>>);

struct StubAuth;

impl CredentialProvider for StubAuth {
    #[expect(
        clippy::expect_used,
        reason = "test stub: static canonical user names are always valid"
    )]
    fn check(&self, _: Ctx, credential: Credential) -> BoxFuture<Verdict> {
        Box::pin(async move {
            let Credential::ApiKey(key) = credential else {
                return Verdict::Rejected(RejectReason::Invalid, None);
            };
            match key.expose().as_str() {
                "owner_key" => Verdict::Recognized(Identity {
                    user: UserName::parse_canonical("owner").expect("owner"),
                    permissions: vec![LISTEN, READ_LIB],
                    device: Some("dev-owner".to_owned()),
                }),
                "guest_key" => Verdict::Recognized(Identity {
                    user: UserName::parse_canonical("guest").expect("guest"),
                    permissions: vec![LISTEN],
                    device: Some("dev-guest".to_owned()),
                }),
                _ => Verdict::Rejected(RejectReason::Invalid, None),
            }
        })
    }
}

#[expect(clippy::expect_used, reason = "test helper: kernel setup must succeed")]
fn build_kernel(fixture: &Fixture, require_permission: bool) -> Arc<Kernel> {
    let cfg_path = fixture.data("isolation.toml");
    let root = fixture.path("").canonicalize().expect("music root");
    let config_text = format!(
        "[library]\nroots = ['{}']\nscan_workers = 2\nwatch = false\nscan_on_start = false\nrequire_permission = {require_permission}\n",
        root.display()
    );
    std::fs::write(&cfg_path, config_text).expect("write config");
    let resources = Resources::new()
        .with(Arc::new(
            Config::load(Some(&cfg_path)).expect("load config"),
        ))
        .expect("config resource")
        .with(Arc::new(SharedDatabase::new(
            fixture.data("timbre.db"),
            |_, path| {
                std::fs::create_dir_all(path.parent().expect("parent")).expect("create data dir");
                Ok(())
            },
        )))
        .expect("db resource")
        .with(Arc::new(CaptureCtx(std::sync::Mutex::new(None))))
        .expect("capture resource");
    let mut registry = Registry::new()
        .module("library", timbre_library::register)
        .expect("register library");
    registry = registry
        .module("test", |reg| {
            reg.permission(LISTEN, "test listen")?;
            reg.credential_provider(CredentialKind::ApiKey, Arc::new(StubAuth))?;
            reg.route(
                Method::Get,
                "/probe",
                Guard::Requires {
                    permission: LISTEN,
                    extract: |req| {
                        req.header("x-key")
                            .and_then(|v| std::str::from_utf8(v).ok())
                            .map_or(Extraction::None, |v| {
                                Extraction::One(Credential::ApiKey(Secret::new(v.to_owned())))
                            })
                    },
                    deny: |_, _, _| Response::new(403),
                    form_credentials: false,
                },
                |ctx, _| {
                    Box::pin(async move {
                        if let Some(slot) = ctx.resource::<CaptureCtx>() {
                            *slot.0.lock().expect("lock") = Some(ctx);
                        }
                        Ok(Response::new(200))
                    })
                },
            )?;
            Ok(())
        })
        .expect("register test auth");
    let kernel = registry.finish_with_resources(
        Logger::new(
            LogFilter::default(),
            Format::Json,
            Box::new(timbre_kernel::testing::Shared::default()),
            std::time::SystemTime::now,
        ),
        Arc::new(ThreadRuntime::new()),
        resources,
    );
    kernel.check_config().expect("check_config");
    kernel
}

#[expect(
    clippy::expect_used,
    reason = "test helper: guard dispatch must produce an authenticated context"
)]
fn authed_ctx(kernel: &Arc<Kernel>, key: &str) -> Ctx {
    let peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 12345);
    let req = Request {
        method: Method::Get,
        path: "/probe".to_owned(),
        param: None,
        params: Vec::new(),
        query: Vec::new(),
        headers: vec![("x-key".to_owned(), key.as_bytes().to_vec())],
        peer,
        client: peer.ip(),
        from_trusted_proxy: false,
        body: Body::Empty,
    };
    let matched = match kernel.find_route(Method::Get, "/probe") {
        RouteMatch::Found(matched) => Some(matched),
        RouteMatch::NotFound | RouteMatch::MethodNotAllowed => None,
    }
    .expect("route must match");
    let authorized = block_on(kernel.guarded(Ctx::root(kernel), &matched, &req))
        .ok()
        .expect("guarded auth must succeed");
    let _ = block_on(authorized.run(req)).expect("handler succeeds");
    Ctx::root(kernel)
        .resource::<CaptureCtx>()
        .expect("capture resource")
        .0
        .lock()
        .expect("lock")
        .take()
        .expect("captured ctx")
}

#[expect(
    clippy::expect_used,
    reason = "test helper: isolation assertions fail loudly"
)]
fn assert_guest_listings_empty(guest_ctx: &Ctx, track_id: &str) {
    let catalog = guest_ctx.ports().get::<dyn Catalog>().expect("catalog");
    let tree = guest_ctx.ports().get::<dyn LibraryTree>().expect("tree");

    assert_eq!(
        catalog
            .artists(guest_ctx, FIRST)
            .expect("artists")
            .items
            .len(),
        0
    );
    assert_eq!(
        catalog
            .albums(guest_ctx, AlbumOrder::Name, FIRST)
            .expect("albums")
            .items
            .len(),
        0
    );
    assert_eq!(
        catalog
            .tracks(guest_ctx, &[track_id], FIRST)
            .expect("tracks")
            .items
            .len(),
        0
    );
    assert_eq!(
        catalog
            .track_durations(guest_ctx, &[track_id])
            .expect("durations")
            .len(),
        0
    );
    assert_eq!(
        catalog
            .genres(guest_ctx, FIRST)
            .expect("genres")
            .items
            .len(),
        0
    );
    assert_eq!(
        catalog
            .random_tracks(guest_ctx, RandomTracksFilter::default(), 10)
            .expect("random")
            .len(),
        0
    );
    let search = catalog
        .search(
            guest_ctx,
            "Private",
            SearchWindows {
                artists: SearchWindow {
                    count: 10,
                    offset: 0,
                },
                albums: SearchWindow {
                    count: 10,
                    offset: 0,
                },
                tracks: SearchWindow {
                    count: 10,
                    offset: 0,
                },
            },
        )
        .expect("search");
    assert_eq!(search.artists.items.len(), 0);
    assert_eq!(search.albums.items.len(), 0);
    assert_eq!(search.tracks.items.len(), 0);
    assert_eq!(
        catalog
            .tracks_by_key(guest_ctx, TrackKey::Isrc, &["USRC17607839"])
            .expect("keys")
            .len(),
        0
    );
    let sync_start = catalog
        .sync_since(guest_ctx, SyncCursor::START, 50)
        .expect("sync start");
    assert_eq!(sync_start.tracks.len(), 0);
    assert!(!sync_start.reset_required);
    let sync_stale = catalog
        .sync_since(guest_ctx, SyncCursor::Delta(1), 50)
        .expect("sync delta");
    assert!(sync_stale.reset_required);
    assert_eq!(tree.roots(guest_ctx, FIRST).expect("roots").items.len(), 0);
    assert_eq!(tree.tree_version(guest_ctx).expect("tree_version"), 0);
}

#[expect(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test helper: isolation assertions fail loudly"
)]
fn assert_guest_direct_reads_forbidden(
    guest_ctx: &Ctx,
    artist_id: &str,
    album_id: &str,
    track_id: &str,
    folder_id: &str,
) {
    let catalog = guest_ctx.ports().get::<dyn Catalog>().expect("catalog");
    let tree = guest_ctx.ports().get::<dyn LibraryTree>().expect("tree");
    let artwork = guest_ctx.ports().get::<dyn Artwork>().expect("artwork");

    for err in [
        catalog.artist(guest_ctx, artist_id, FIRST).unwrap_err(),
        catalog.album(guest_ctx, album_id, FIRST).unwrap_err(),
        catalog.track(guest_ctx, track_id).unwrap_err(),
        catalog
            .artist_tracks(guest_ctx, artist_id, FIRST)
            .unwrap_err(),
        catalog.lyrics(guest_ctx, track_id, FIRST).unwrap_err(),
        catalog.media_source(guest_ctx, track_id).unwrap_err(),
        catalog.open_media(guest_ctx, track_id).unwrap_err(),
        tree.folder(guest_ctx, folder_id, FIRST).unwrap_err(),
        artwork.image(guest_ctx, "al-1-deadbeef", None).unwrap_err(),
    ] {
        assert_eq!(err.status(), 403);
        assert_eq!(err.code().as_str(), "library.forbidden");
    }
}

#[test]
fn require_permission_hides_local_library_from_guests_and_allows_authorized_users() {
    let fixture = Fixture::new(&["music"]);
    fixture.flac(
        "artist/album/01.flac",
        &[
            ("TITLE", "Private Song"),
            ("ARTIST", "Private Artist"),
            ("ALBUM", "Private Album"),
            ("ISRC", "USRC17607839"),
        ],
    );
    fixture.extra("require_permission = true\n");
    fixture.scan(false);

    let kernel = build_kernel(&fixture, true);
    let owner_ctx = authed_ctx(&kernel, "owner_key");
    let catalog = owner_ctx.ports().get::<dyn Catalog>().expect("catalog");
    let tree = owner_ctx.ports().get::<dyn LibraryTree>().expect("tree");

    let albums = catalog
        .albums(&owner_ctx, AlbumOrder::Name, FIRST)
        .expect("albums");
    assert_eq!(albums.items.len(), 1);
    let album_id = albums.items[0].id.clone();
    let detail = catalog
        .album(&owner_ctx, &album_id, FIRST)
        .expect("album detail");
    assert_eq!(detail.tracks.items.len(), 1);
    let track_id = detail.tracks.items[0].id.clone();
    let artist_id = catalog.artists(&owner_ctx, FIRST).expect("artists").items[0]
        .id
        .clone();
    let roots = tree.roots(&owner_ctx, FIRST).expect("roots");
    assert_eq!(roots.items.len(), 1);
    let folder_id = roots.items[0].folder_id.clone();
    assert!(catalog.open_media(&owner_ctx, &track_id).is_ok());
    assert_eq!(
        catalog
            .tracks_by_key(&owner_ctx, TrackKey::Isrc, &["USRC17607839"])
            .expect("keys")
            .len(),
        1
    );
    let sync = catalog
        .sync_since(&owner_ctx, SyncCursor::START, 50)
        .expect("sync");
    assert_eq!(sync.tracks.len(), 1);
    assert!(tree.tree_version(&owner_ctx).expect("tree_version") > 0);

    let guest_ctx = authed_ctx(&kernel, "guest_key");
    assert_guest_listings_empty(&guest_ctx, &track_id);
    assert_guest_direct_reads_forbidden(&guest_ctx, &artist_id, &album_id, &track_id, &folder_id);
}
