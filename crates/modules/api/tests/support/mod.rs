//! Shared test harness for `crates/modules/api/tests/`.

#![expect(dead_code, reason = "shared harness across test binaries")]
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test harness failures must abort the test"
)]

pub(crate) mod activity;
pub(crate) mod catalog;
pub(crate) mod fixtures;
pub(crate) mod media;
pub(crate) mod playlists;
pub(crate) mod stubs;

use activity::MockActivity;
use catalog::{MockCatalog, MockFolders};
use media::{MockArtwork, MockEnricher, MockMedia};
use playlists::MockPlaylists;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use stubs::{MockDeviceControl, MockDirectory, StubProvider};
use timbre_edge_api::serde_json::{self, Value};
use timbre_edge_config::Config;
use timbre_kernel::activity::Activity;
use timbre_kernel::artwork::{Artwork, ArtworkEnricher};
use timbre_kernel::catalog::Catalog;
use timbre_kernel::credential::CredentialKind;
use timbre_kernel::directory::{DeviceControl, Directory};
use timbre_kernel::folders::Folders;
use timbre_kernel::http::{Body, Method, Request, Response};
use timbre_kernel::media::Media;
use timbre_kernel::playlists::Playlists;
use timbre_kernel::route::RouteMatch;
use timbre_kernel::{
    Ctx, Kernel, LogFilter, Logger, Permission, Registry, Resources, ThreadRuntime, block_on,
};

pub(crate) const SCAN_PERM: Permission = Permission::new("library.scan");

#[derive(Clone, Copy)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "test harness matrix toggles optional kernel ports and auth providers"
)]
pub(crate) struct Features {
    pub(crate) api_key: bool,
    pub(crate) bearer: bool,
    pub(crate) forwarded: bool,
    pub(crate) catalog: bool,
    pub(crate) media: bool,
    pub(crate) artwork: bool,
    pub(crate) folders: bool,
    pub(crate) playlists: bool,
    pub(crate) activity: bool,
    pub(crate) directory: bool,
    pub(crate) device_control: bool,
}

impl Default for Features {
    fn default() -> Self {
        Self {
            api_key: true,
            bearer: true,
            forwarded: true,
            catalog: true,
            media: true,
            artwork: true,
            folders: true,
            playlists: true,
            activity: true,
            directory: true,
            device_control: true,
        }
    }
}

pub(crate) struct Harness {
    pub(crate) kernel: Arc<Kernel>,
    pub(crate) runtime: Arc<ThreadRuntime>,
    pub(crate) logs: timbre_kernel::testing::Shared,
    pub(crate) activity: Arc<MockActivity>,
    pub(crate) playlists: Arc<MockPlaylists>,
    pub(crate) media: Arc<MockMedia>,
    pub(crate) artwork: Arc<MockArtwork>,
    pub(crate) enricher: Arc<MockEnricher>,
    pub(crate) catalog: Arc<MockCatalog>,
    pub(crate) directory: Arc<MockDirectory>,
}

impl Harness {
    pub(crate) fn new(features: Features, toml_cfg: &str) -> Self {
        let mut reg = Registry::new()
            .module("api", timbre_api::register)
            .expect("register api");
        reg.permission(SCAN_PERM, "Start library scans")
            .expect("scan perm");

        let directory = Arc::new(MockDirectory::new());
        let catalog = Arc::new(MockCatalog::new());
        let media = Arc::new(MockMedia::new());
        let artwork = Arc::new(MockArtwork::new());
        let enricher = Arc::new(MockEnricher::new());
        let folders = Arc::new(MockFolders);
        let playlists = Arc::new(MockPlaylists::new());
        let activity = Arc::new(MockActivity::new());
        let device_control = Arc::new(MockDeviceControl {
            directory: Arc::clone(&directory),
        });

        if features.api_key {
            let p = Arc::new(StubProvider::new(Arc::clone(&directory)));
            reg.credential_provider(CredentialKind::ApiKey, p).unwrap();
        }
        if features.bearer {
            let p = Arc::new(StubProvider::new(Arc::clone(&directory)));
            reg.credential_provider(CredentialKind::Bearer, p).unwrap();
        }
        if features.forwarded {
            let p = Arc::new(StubProvider::new(Arc::clone(&directory)));
            reg.credential_provider(CredentialKind::Forwarded, p)
                .unwrap();
        }
        if features.catalog {
            let port: Arc<dyn Catalog> = catalog.clone();
            reg.provide(port).unwrap();
        }
        if features.media {
            let port: Arc<dyn Media> = media.clone();
            reg.provide(port).unwrap();
        }
        if features.artwork {
            let port: Arc<dyn Artwork> = artwork.clone();
            reg.provide(port).unwrap();
            let enrich_port: Arc<dyn ArtworkEnricher> = enricher.clone();
            reg.provide(enrich_port).unwrap();
        }
        if features.folders {
            let port: Arc<dyn Folders> = folders;
            reg.provide(port).unwrap();
        }
        if features.playlists {
            let port: Arc<dyn Playlists> = playlists.clone();
            reg.provide(port).unwrap();
        }
        if features.activity {
            let port: Arc<dyn Activity> = activity.clone();
            reg.provide(port).unwrap();
        }
        if features.directory {
            let port: Arc<dyn Directory> = directory.clone();
            reg.provide(port).unwrap();
        }
        if features.device_control {
            let port: Arc<dyn DeviceControl> = device_control;
            reg.provide(port).unwrap();
        }

        let resources = load_test_resources(toml_cfg);
        let logs = timbre_kernel::testing::Shared::default();
        let runtime = Arc::new(ThreadRuntime::new());
        let kernel = reg.finish_with_resources(
            Logger::new(
                LogFilter::default(),
                timbre_kernel::Format::Json,
                Box::new(logs.clone()),
                timbre_kernel::testing::epoch,
            ),
            Arc::clone(&runtime) as Arc<dyn timbre_kernel::Runtime>,
            resources,
        );
        kernel.check_config().unwrap();

        Self {
            kernel,
            runtime,
            logs,
            activity,
            playlists,
            media,
            artwork,
            enricher,
            catalog,
            directory,
        }
    }

    pub(crate) fn send(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        headers: &[(&str, &str)],
        body: &[u8],
        from_trusted_proxy: bool,
    ) -> Response {
        let matched = match self.kernel.find_route(method, path) {
            RouteMatch::Found(m) => Some(m),
            _ => None,
        }
        .expect("route must exist");
        let req = Request {
            method,
            path: path.to_owned(),
            param: matched.param().map(str::to_owned),
            params: matched.params().to_vec(),
            query: query
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_ascii_lowercase(), v.as_bytes().to_vec()))
                .collect(),
            peer: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4533),
            client: IpAddr::V4(Ipv4Addr::LOCALHOST),
            from_trusted_proxy,
            body: if body.is_empty() {
                Body::Empty
            } else {
                Body::Bytes(body.to_vec())
            },
        };
        match block_on(self.kernel.guarded(Ctx::root(&self.kernel), &matched, &req)) {
            Ok(auth) => block_on(auth.run(req)).unwrap(),
            Err(denied) => denied,
        }
    }

    pub(crate) fn json(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> (u16, Value) {
        let resp = self.send(method, path, query, headers, body, false);
        let bytes = resp.body.as_bytes().unwrap_or(&[]);
        let val = serde_json::from_slice(bytes).expect("valid json response");
        (resp.status, val)
    }
}

fn load_test_resources(toml_cfg: &str) -> Resources {
    let mut resources = Resources::new();
    if !toml_cfg.is_empty() {
        let dir = std::env::temp_dir().join(format!(
            "timbre-api-cfg-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let cfg_path = dir.join("timbre.toml");
        std::fs::write(&cfg_path, toml_cfg).unwrap();
        let config = Config::load(Some(&cfg_path)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        resources = resources.with(Arc::new(config)).unwrap();
    }
    resources
}

pub(crate) fn drain(body: Body) -> Vec<u8> {
    match body {
        Body::Empty => Vec::new(),
        Body::Bytes(v) => v,
        Body::Stream(mut stream) => {
            let mut out = Vec::new();
            while let Some(chunk) =
                block_on(std::future::poll_fn(|cx| stream.as_mut().poll_chunk(cx)))
            {
                out.extend_from_slice(&chunk.unwrap());
            }
            out
        }
    }
}
