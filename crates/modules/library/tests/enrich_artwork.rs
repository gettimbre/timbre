//! End-to-end tests for library cover art enrichment: Priority 1 > 2 > 3,
//! lookup-key deduplication, generic bucket singles (`tr-<id>-<hash>`),
//! negative cache TTL, `timbre backfill-artwork`, and rescan preservation.

#[expect(
    dead_code,
    reason = "each test binary uses a subset of the shared fixture"
)]
mod support;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use support::Fixture;
use support::enrich::{StubHttp, build_ctx_with, make_solid_jpeg};
use timbre_kernel::artwork::{Artwork, ArtworkEnricher};
use timbre_kernel::catalog::Catalog;
use timbre_kernel::credential::{Credential, CredentialKind, CredentialProvider, Verdict};
use timbre_kernel::guard::{Extraction, Guard};
use timbre_kernel::http::{Body, Method, Request, Response};
use timbre_kernel::identity::{Identity, Permission, UserName};
use timbre_kernel::route::RouteMatch;
use timbre_kernel::{BoxFuture, Ctx, Secret, block_on};

const TEST_PERM: Permission = Permission::new("test.enrich_auth");

struct CaptureCtx(Mutex<Option<Ctx>>);

struct StubAuth;
#[expect(clippy::unwrap_used, reason = "test stub auth always normalizes")]
impl CredentialProvider for StubAuth {
    fn check(&self, _: Ctx, credential: Credential) -> BoxFuture<Verdict> {
        let user = match credential {
            Credential::Bearer(secret) => secret.expose().to_owned(),
            _ => String::new(),
        };
        Box::pin(async move {
            Verdict::Recognized(Identity {
                user: UserName::normalize(&user).unwrap(),
                permissions: vec![TEST_PERM],
                device: None,
            })
        })
    }
}

#[expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helper must fail fast when minting a user context"
)]
fn ctx_as(ctx: &Ctx, capture: &CaptureCtx, user: &str) -> Ctx {
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let req = Request {
        method: Method::Get,
        path: "/_ctx".to_owned(),
        param: None,
        params: Vec::new(),
        query: Vec::new(),
        headers: vec![("authorization".to_owned(), user.as_bytes().to_vec())],
        peer: SocketAddr::new(ip, 1234),
        client: ip,
        from_trusted_proxy: false,
        body: Body::Empty,
    };
    let RouteMatch::Found(matched) = ctx.kernel().find_route(Method::Get, "/_ctx") else {
        panic!("missing /_ctx route");
    };
    let Ok(auth) = block_on(
        ctx.kernel()
            .guarded(Ctx::root(ctx.kernel()), &matched, &req),
    ) else {
        panic!("guard denied");
    };
    let _ = block_on(auth.run(req)).unwrap();
    capture.0.lock().unwrap().take().unwrap()
}

#[expect(
    clippy::unwrap_used,
    reason = "test helper must fail fast when registering auth"
)]
fn register_test_auth(
    reg: timbre_kernel::Registry,
    res: timbre_kernel::Resources,
    capture: Arc<CaptureCtx>,
) -> (timbre_kernel::Registry, timbre_kernel::Resources) {
    let res = res.with(capture).unwrap();
    let reg = reg
        .module("test", |m| {
            m.permission(TEST_PERM, "test enrich auth")?;
            m.credential_provider(CredentialKind::Bearer, Arc::new(StubAuth))?;
            m.route(
                Method::Get,
                "/_ctx",
                Guard::Requires {
                    permission: TEST_PERM,
                    extract: |req| {
                        req.header("authorization")
                            .and_then(|v| std::str::from_utf8(v).ok())
                            .map_or(Extraction::None, |v| {
                                Extraction::One(Credential::Bearer(Secret::new(v.to_owned())))
                            })
                    },
                    deny: |_, _, _| Response::new(401),
                    form_credentials: false,
                },
                |req_ctx, _| {
                    Box::pin(async move {
                        if let Some(slot) = req_ctx.resource::<CaptureCtx>() {
                            *slot.0.lock().unwrap() = Some(req_ctx);
                        }
                        Ok(Response::new(200))
                    })
                },
            )?;
            Ok(())
        })
        .unwrap();
    (reg, res)
}

const SIDECAR: &[u8] = include_bytes!("fixtures/cover.jpg");

fn populate_fixture(fixture: &Fixture) {
    fixture.flac(
        "bunny/01.flac",
        &[
            ("ARTIST", "Beach Bunny"),
            ("ALBUM", "Honeymoon"),
            ("TITLE", "Promises"),
            ("TRACKNUMBER", "1"),
        ],
    );
    fixture.flac(
        "bunny/02.flac",
        &[
            ("ARTIST", "Beach Bunny"),
            ("ALBUM", "Honeymoon"),
            ("TITLE", "Cuffing Season"),
            ("TRACKNUMBER", "2"),
        ],
    );
    fixture.flac(
        "singles/01.flac",
        &[
            ("ARTIST", "Serani Poji"),
            ("ALBUM", "Одиночные и синглы"),
            ("TITLE", "Sugar Boo"),
        ],
    );
    fixture.flac(
        "ghost/01.flac",
        &[
            ("ARTIST", "Nonexistent Ghost Band"),
            ("ALBUM", "Never Released"),
            ("TITLE", "Nothing"),
        ],
    );
    fixture.flac(
        "linked/01.flac",
        &[
            ("ARTIST", "Provider Artist"),
            ("ALBUM", "Provider Album"),
            ("TITLE", "Provider Song"),
        ],
    );
    fixture.scan(false);
}

#[test]
fn on_demand_backfill_priority_negative_cache_and_rescan_preservation() {
    let cover_a = make_solid_jpeg(300, 300, [40, 120, 210]);
    let cover_b = make_solid_jpeg(300, 300, [200, 50, 90]);
    let stub = StubHttp::start(cover_a.clone(), cover_b);

    let fixture = Fixture::new(&["music"]);
    populate_fixture(&fixture);

    let bunny_track = fixture.track("Promises");
    let ghost_track = fixture.track("Nothing");
    let linked_track = fixture.track("Provider Song");
    assert_eq!(bunny_track.cover_art, None);

    let remote_hits = Arc::new(AtomicUsize::new(0));
    let capture = Arc::new(CaptureCtx(Mutex::new(None)));
    let capture_reg = Arc::clone(&capture);
    let (ctx, output) = build_ctx_with(
        &fixture,
        stub.port,
        Some((linked_track.id.clone(), cover_a, Arc::clone(&remote_hits))),
        |reg, res| register_test_auth(reg, res, capture_reg),
    );
    let enricher = ctx.ports().get::<dyn ArtworkEnricher>().unwrap();
    let artwork = ctx.ports().get::<dyn Artwork>().unwrap();

    // 1. On-demand resolution enriches the album and updates both sibling tracks.
    let img = block_on(enricher.resolve_on_demand(
        &ctx,
        &format!("al-{}", bunny_track.album_id),
        Some(128),
    ))
    .unwrap()
    .expect("album cover enriched on demand");
    assert_eq!(img.mime, "image/jpeg");
    let updated_t1 = fixture.track("Promises");
    let updated_t2 = fixture.track("Cuffing Season");
    assert!(updated_t1.cover_art.is_some());
    assert_eq!(updated_t1.cover_art, updated_t2.cover_art);
    let enriched_id = updated_t1.cover_art.clone().unwrap();

    // 2. Negative cache prevents repeated upstream traffic on missing items.
    let first_miss =
        block_on(enricher.resolve_on_demand(&ctx, &format!("al-{}", ghost_track.album_id), None))
            .unwrap();
    assert!(first_miss.is_none());
    let hits_after_miss = stub.hits.load(Ordering::SeqCst);
    let second_miss =
        block_on(enricher.resolve_on_demand(&ctx, &format!("al-{}", ghost_track.album_id), None))
            .unwrap();
    assert!(second_miss.is_none());
    assert_eq!(
        stub.hits.load(Ordering::SeqCst),
        hits_after_miss,
        "negative cache must block repeated upstream lookups"
    );

    // 3. `timbre backfill-artwork` (`backfill artwork`) runs without a principal
    // so it skips Priority 2 (never promoting user-scoped provider art) while
    // enriching the generic-album single (Priority 3, `tr-<id>-<hash>`).
    let (handler, _) = ctx
        .kernel()
        .find_command(&["backfill".to_owned(), "artwork".to_owned()])
        .unwrap();
    block_on(handler(ctx.clone(), Vec::new())).unwrap();
    let said = output.text();
    assert!(
        said.contains("provider=0"),
        "CLI backfill without principal must skip Priority 2: {said}"
    );
    assert!(
        said.contains("itunes=1"),
        "expected Priority 3 single hit: {said}"
    );
    assert_eq!(remote_hits.load(Ordering::SeqCst), 0);

    // Authenticated on-demand resolution DOES use Priority 2 for the user.
    let alice = ctx_as(&ctx, &capture, "alice");
    let linked_img = block_on(enricher.resolve_on_demand(
        &alice,
        &format!("al-{}", linked_track.album_id),
        Some(128),
    ))
    .unwrap()
    .expect("authenticated linked track enriched via Priority 2");
    assert_eq!(linked_img.mime, "image/jpeg");
    assert_eq!(remote_hits.load(Ordering::SeqCst), 1);

    let single = fixture.track("Sugar Boo");
    let single_art = single
        .cover_art
        .expect("generic-album single got per-track art");
    assert!(
        single_art.starts_with(&format!("tr-{}-", single.id)),
        "{single_art}"
    );
    let served_single = artwork.image(&ctx, &single_art, Some(96)).unwrap();
    assert_eq!(served_single.mime, "image/jpeg");

    let catalog = ctx.ports().get::<dyn Catalog>().unwrap();
    let artists = catalog.artists(&ctx, support::FIRST).unwrap();
    let bunny_artist = artists
        .items
        .iter()
        .find(|a| a.name == "Beach Bunny")
        .expect("artist present");
    assert_eq!(
        bunny_artist.cover_art.as_deref(),
        Some(enriched_id.as_str())
    );

    verify_rescan_and_sidecar_precedence(&fixture, &enriched_id, &single_art);
}

fn verify_rescan_and_sidecar_precedence(fixture: &Fixture, enriched_id: &str, single_art: &str) {
    // 4. Full rescan preserves enriched art when no local cover exists.
    fixture.scan(true);
    assert_eq!(
        fixture.track("Promises").cover_art.as_deref(),
        Some(enriched_id)
    );
    assert_eq!(
        fixture.track("Sugar Boo").cover_art.as_deref(),
        Some(single_art)
    );
    assert!(
        fixture
            .explain("bunny/01.flac")
            .contains("art_source=\"enriched\"")
    );

    // 5. Adding Priority 1 folder cover supersedes enriched art on rescan.
    fixture.write("bunny/cover.jpg", SIDECAR);
    fixture.scan(false);
    let after_sidecar = fixture.track("Promises").cover_art;
    assert!(after_sidecar.is_some());
    assert_ne!(
        after_sidecar.as_deref(),
        Some(enriched_id),
        "Priority 1 sidecar must win over enriched art"
    );
    assert!(
        fixture
            .explain("bunny/01.flac")
            .contains("art_source=\"sidecar\"")
    );
}
