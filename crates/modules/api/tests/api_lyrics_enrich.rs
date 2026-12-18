//! API integration test verifying `GET /api/v1/tracks/{id}/lyrics` routes
//! both local and remote track requests through [`LyricsEnricher`] when present.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration test failures must abort the test"
)]

mod support;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::stubs::{MockDirectory, StubProvider};
use timbre_edge_api::serde_json::{self, Value};
use timbre_kernel::catalog::{LyricLine, Lyrics};
use timbre_kernel::credential::CredentialKind;
use timbre_kernel::directory::Directory;
use timbre_kernel::entity::EntityRef;
use timbre_kernel::http::{Body, Method, Request};
use timbre_kernel::identity::UserName;
use timbre_kernel::lyrics::LyricsEnricher;
use timbre_kernel::route::RouteMatch;
use timbre_kernel::{
    BoxFuture, Ctx, Fallible, Kernel, LogFilter, Logger, Port, Registry, Resources, ThreadRuntime,
    block_on,
};

struct RecordingLyricsEnricher {
    calls: Mutex<Vec<String>>,
}

impl Port for RecordingLyricsEnricher {}

impl LyricsEnricher for RecordingLyricsEnricher {
    fn resolve_local(
        &self,
        _ctx: &Ctx,
        user: Option<&UserName>,
        track_id: &str,
    ) -> BoxFuture<Fallible<Vec<Lyrics>>> {
        let tag = format!("local:{}:{track_id}", user.map_or("anon", UserName::as_str));
        self.calls.lock().unwrap().push(tag);
        Box::pin(async {
            Ok(vec![Lyrics {
                language: Some("en".into()),
                description: None,
                synced: true,
                lines: vec![LyricLine {
                    start: Some(Duration::from_millis(1500)),
                    text: Arc::from("Synced local line"),
                    words: Vec::new(),
                }],
            }])
        })
    }

    fn resolve_remote(
        &self,
        _ctx: &Ctx,
        user: &UserName,
        track: EntityRef,
    ) -> BoxFuture<Fallible<Vec<Lyrics>>> {
        let tag = format!("remote:{}:{}", user.as_str(), track.encode_wire());
        self.calls.lock().unwrap().push(tag);
        Box::pin(async {
            Ok(vec![Lyrics {
                language: Some("ja".into()),
                description: None,
                synced: true,
                lines: vec![LyricLine {
                    start: Some(Duration::from_millis(2500)),
                    text: Arc::from("Synced remote line"),
                    words: Vec::new(),
                }],
            }])
        })
    }
}

fn send_json(kernel: &Arc<Kernel>, path: &str) -> (u16, Value) {
    let matched = match kernel.find_route(Method::Get, path) {
        RouteMatch::Found(m) => Some(m),
        _ => None,
    }
    .expect("route must exist");
    let req = Request {
        method: Method::Get,
        path: path.to_owned(),
        param: matched.param().map(str::to_owned),
        params: matched.params().to_vec(),
        query: Vec::new(),
        headers: vec![("x-timbre-key".into(), b"alice_key".to_vec())],
        peer: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4533),
        client: IpAddr::V4(Ipv4Addr::LOCALHOST),
        from_trusted_proxy: false,
        body: Body::Empty,
    };
    let resp = match block_on(kernel.guarded(Ctx::root(kernel), &matched, &req)) {
        Ok(auth) => block_on(auth.run(req)).unwrap(),
        Err(denied) => denied,
    };
    let val = serde_json::from_slice(resp.body.as_bytes().unwrap_or(&[])).unwrap();
    (resp.status, val)
}

#[test]
fn track_lyrics_routes_local_and_remote_through_enricher() {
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

    let enricher = Arc::new(RecordingLyricsEnricher {
        calls: Mutex::new(Vec::new()),
    });
    let lyrics_port: Arc<dyn LyricsEnricher> = enricher.clone();
    reg.provide(lyrics_port).unwrap();

    let runtime = Arc::new(ThreadRuntime::new());
    let kernel = reg.finish_with_resources(
        Logger::new(
            LogFilter::default(),
            timbre_kernel::Format::Json,
            Box::new(timbre_kernel::testing::Shared::default()),
            timbre_kernel::testing::epoch,
        ),
        runtime,
        Resources::new(),
    );

    let (st, local) = send_json(&kernel, "/api/v1/tracks/tr-99/lyrics");
    assert_eq!(st, 200);
    assert_eq!(local["lyrics"][0]["synced"], true);
    assert_eq!(local["lyrics"][0]["lines"][0]["text"], "Synced local line");
    assert_eq!(local["lyrics"][0]["lines"][0]["start_ms"], 1500);

    let (st, remote) = send_json(&kernel, "/api/v1/tracks/soundcloud~77/lyrics");
    assert_eq!(st, 200);
    assert_eq!(remote["lyrics"][0]["synced"], true);
    assert_eq!(
        remote["lyrics"][0]["lines"][0]["text"],
        "Synced remote line"
    );
    assert_eq!(remote["lyrics"][0]["lines"][0]["start_ms"], 2500);

    assert_eq!(
        *enricher.calls.lock().unwrap(),
        vec![
            "local:alice:tr-99".to_owned(),
            "remote:alice:soundcloud~77".to_owned()
        ]
    );
}
