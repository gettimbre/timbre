//! Integration test for `GET /api/v1/mixes` and
//! `POST /api/v1/providers/{provider}/station` through the real router with a
//! stub `ProviderDiscovery`.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration test failures must abort the test"
)]

mod support;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use support::stubs::{MockDirectory, StubProvider};
use timbre_edge_api::serde_json::{self, Value, json};
use timbre_kernel::catalog::Lyrics;
use timbre_kernel::credential::CredentialKind;
use timbre_kernel::directory::Directory;
use timbre_kernel::entity::{
    Delivery, EntityKind, EntityMeta, EntityRef, EntitySnapshot, ProviderId, SnapshotScope,
};
use timbre_kernel::http::{Body, Method, Request};
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::{
    AlbumPage, ArtistPage, LibraryWrite, Mix, MixKind, MixSection, ProviderDiscovery, ProviderItem,
    StationBatch, StationRequest, UnifiedSourceState,
};
use timbre_kernel::route::RouteMatch;
use timbre_kernel::{
    BoxFuture, Ctx, Fallible, Kernel, LogFilter, Logger, Page, PageRequest, Port, Registry,
    Resources, ThreadRuntime, block_on,
};

fn item(provider: &str, kind: EntityKind, native: &str, title: &str) -> ProviderItem {
    let pid = ProviderId::parse(provider).expect("provider");
    ProviderItem {
        entity_ref: EntityRef::remote(pid, kind, native).expect("ref"),
        snapshot: EntitySnapshot {
            title: title.to_owned(),
            artists: Vec::new(),
            album_ref: None,
            album_name: None,
            duration_ms: None,
            isrc: None,
            art_id: None,
            explicit: None,
            track_number: None,
            disc_number: None,
            year: None,
            region: None,
            playable_formats: Vec::new(),
            provider_liked: None,
            meta: EntityMeta::default(),
            archivable: false,
            rev: 0,
        },
        delivery: Delivery::Bytes,
        scope: SnapshotScope::Account,
        art_key: None,
        art_url: None,
        art_url_expires_at_ms: None,
        unknown_fields: Vec::new(),
    }
}

struct StubErr;

impl std::fmt::Debug for StubErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StubErr")
    }
}

impl std::fmt::Display for StubErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("unused stub method")
    }
}

impl timbre_kernel::Failure for StubErr {
    fn code(&self) -> timbre_kernel::FailureCode {
        timbre_kernel::FailureCode::new("api.stub_unused")
    }
    fn status(&self) -> u16 {
        501
    }
    fn public_message(&self) -> &'static str {
        "unused stub method"
    }
}

struct StubDiscovery {
    recorded: Mutex<Vec<StationRequest>>,
}

impl Port for StubDiscovery {}

impl ProviderDiscovery for StubDiscovery {
    fn lyrics(
        &self,
        _ctx: &Ctx,
        _user: &UserName,
        _track: EntityRef,
    ) -> BoxFuture<Fallible<Vec<Lyrics>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn album(
        &self,
        _ctx: &Ctx,
        _user: &UserName,
        _album: EntityRef,
    ) -> BoxFuture<Fallible<AlbumPage>> {
        Box::pin(async { Err(Box::new(StubErr) as Box<dyn timbre_kernel::Failure>) })
    }

    fn artist(
        &self,
        _ctx: &Ctx,
        _user: &UserName,
        _artist: EntityRef,
    ) -> BoxFuture<Fallible<ArtistPage>> {
        Box::pin(async { Err(Box::new(StubErr) as Box<dyn timbre_kernel::Failure>) })
    }

    fn related(
        &self,
        _ctx: &Ctx,
        _user: &UserName,
        _seed: EntityRef,
        _page: PageRequest<'_>,
    ) -> BoxFuture<Fallible<Page<ProviderItem>>> {
        Box::pin(async { Err(Box::new(StubErr) as Box<dyn timbre_kernel::Failure>) })
    }

    fn station(
        &self,
        _ctx: &Ctx,
        _user: &UserName,
        request: StationRequest,
    ) -> BoxFuture<Fallible<StationBatch>> {
        self.recorded.lock().unwrap().push(request);
        Box::pin(async {
            Ok(StationBatch {
                session: "ym-session-1".to_owned(),
                items: vec![item("yandex", EntityKind::Track, "t.101", "Wave Track")],
            })
        })
    }

    fn mixes(
        &self,
        _ctx: &Ctx,
        _user: &UserName,
        _provider: &ProviderId,
    ) -> BoxFuture<Fallible<Vec<Mix>>> {
        Box::pin(async {
            Ok(vec![Mix {
                kind: MixKind::Station,
                item: item(
                    "yandex",
                    EntityKind::Playlist,
                    "st.user.onyourwave",
                    "My Wave",
                ),
            }])
        })
    }

    fn mix_feed(&self, _ctx: &Ctx, _user: &UserName) -> BoxFuture<Fallible<Vec<MixSection>>> {
        Box::pin(async {
            Ok(vec![
                MixSection {
                    provider: ProviderId::parse("yandex").expect("provider"),
                    provider_name: "Yandex Music".to_owned(),
                    state: UnifiedSourceState::Ok,
                    error: None,
                    mixes: vec![
                        Mix {
                            kind: MixKind::Station,
                            item: item(
                                "yandex",
                                EntityKind::Playlist,
                                "st.user.onyourwave",
                                "My Wave",
                            ),
                        },
                        Mix {
                            kind: MixKind::Playlist,
                            item: item(
                                "yandex",
                                EntityKind::Playlist,
                                "pl.503.9001",
                                "Playlist of the Day",
                            ),
                        },
                    ],
                },
                MixSection {
                    provider: ProviderId::parse("spotify").expect("provider"),
                    provider_name: "Spotify".to_owned(),
                    state: UnifiedSourceState::Failed,
                    error: Some("auth_expired".to_owned()),
                    mixes: Vec::new(),
                },
            ])
        })
    }

    fn write(
        &self,
        _ctx: &Ctx,
        _user: &UserName,
        _provider: &ProviderId,
        _change: LibraryWrite,
    ) -> BoxFuture<Fallible> {
        Box::pin(async { Ok(()) })
    }
}

fn call(kernel: &Arc<Kernel>, method: Method, path: &str, body: Body) -> (u16, Value) {
    let matched = match kernel.find_route(method, path) {
        RouteMatch::Found(m) => Some(m),
        _ => None,
    }
    .expect("route must exist");
    let mut headers = vec![("x-timbre-key".into(), b"alice_key".to_vec())];
    if !matches!(body, Body::Empty) {
        headers.push(("content-type".into(), b"application/json".to_vec()));
    }
    let req = Request {
        method,
        path: path.to_owned(),
        param: matched.param().map(str::to_owned),
        params: matched.params().to_vec(),
        query: Vec::new(),
        headers,
        peer: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4533),
        client: IpAddr::V4(Ipv4Addr::LOCALHOST),
        from_trusted_proxy: false,
        body,
    };
    let resp = match block_on(kernel.guarded(Ctx::root(kernel), &matched, &req)) {
        Ok(auth) => block_on(auth.run(req)).unwrap(),
        Err(denied) => denied,
    };
    let val = serde_json::from_slice(resp.body.as_bytes().unwrap_or(&[])).unwrap();
    (resp.status, val)
}

fn build_kernel() -> (Arc<Kernel>, Arc<StubDiscovery>) {
    let mut reg = Registry::new()
        .module("api", timbre_api::register)
        .expect("register api");
    let directory = Arc::new(MockDirectory::new());
    reg.credential_provider(
        CredentialKind::ApiKey,
        Arc::new(StubProvider::new(Arc::clone(&directory))),
    )
    .unwrap();
    let dir_port: Arc<dyn Directory> = directory;
    reg.provide(dir_port).unwrap();

    let stub = Arc::new(StubDiscovery {
        recorded: Mutex::new(Vec::new()),
    });
    let port: Arc<dyn ProviderDiscovery> = stub.clone();
    reg.provide(port).unwrap();

    let kernel = reg.finish_with_resources(
        Logger::new(
            LogFilter::default(),
            timbre_kernel::Format::Json,
            Box::new(timbre_kernel::testing::Shared::default()),
            timbre_kernel::testing::epoch,
        ),
        Arc::new(ThreadRuntime::new()),
        Resources::new(),
    );
    (kernel, stub)
}

#[test]
fn mix_feed_and_station_start_by_id_match_exact_json() {
    let (kernel, stub) = build_kernel();

    let (status, feed) = call(&kernel, Method::Get, "/api/v1/mixes", Body::Empty);
    assert_eq!(status, 200);
    assert_eq!(
        feed,
        json!({
            "sections": [
                {
                    "provider": "yandex",
                    "provider_name": "Yandex Music",
                    "state": "ok",
                    "mixes": [
                        {
                            "mix": "station",
                            "item": {
                                "id": "yandex~st.user.onyourwave",
                                "kind": "playlist",
                                "title": "My Wave",
                                "artists": [],
                                "delivery": "bytes"
                            }
                        },
                        {
                            "mix": "playlist",
                            "item": {
                                "id": "yandex~pl.503.9001",
                                "kind": "playlist",
                                "title": "Playlist of the Day",
                                "artists": [],
                                "delivery": "bytes"
                            }
                        }
                    ]
                },
                {
                    "provider": "spotify",
                    "provider_name": "Spotify",
                    "state": "failed",
                    "error": "auth_expired",
                    "mixes": []
                }
            ]
        })
    );

    let payload = json!({ "action": "start", "station": "yandex~st.user.onyourwave" })
        .to_string()
        .into_bytes();
    let (status, batch) = call(
        &kernel,
        Method::Post,
        "/api/v1/providers/yandex/station",
        Body::Bytes(payload),
    );
    assert_eq!(status, 200);
    assert_eq!(
        batch,
        json!({
            "session": "ym-session-1",
            "items": [
                {
                    "id": "yandex~t.101",
                    "kind": "track",
                    "title": "Wave Track",
                    "artists": [],
                    "delivery": "bytes"
                }
            ]
        })
    );

    let recorded = stub.recorded.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0]
            .station
            .as_ref()
            .map(EntityRef::encode_wire)
            .as_deref(),
        Some("yandex~st.user.onyourwave")
    );
    assert!(recorded[0].seed.is_none());

    let foreign = json!({ "action": "start", "station": "spotify~st.user.x" })
        .to_string()
        .into_bytes();
    let (status, _) = call(
        &kernel,
        Method::Post,
        "/api/v1/providers/yandex/station",
        Body::Bytes(foreign),
    );
    assert_eq!(status, 400);
}
