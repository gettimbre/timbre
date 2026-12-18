//! Test harness, principal helper, and stream polling utilities.

#![expect(
    clippy::unwrap_used,
    reason = "test fixture setup failures must fail the test"
)]

mod catalog;
pub(crate) mod providers;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use catalog::{FakeCatalog, FakeEntry, make_wav_sine};
use timbre_edge_config::Config;
use timbre_kernel::catalog::{Catalog, MediaSource};
use timbre_kernel::credential::{Credential, CredentialKind, CredentialProvider, Verdict};
use timbre_kernel::guard::{Denial, Extraction, Guard};
use timbre_kernel::http::{Body, Chunks, Method, Request, Response};
use timbre_kernel::identity::{Identity, Permission, UserName};
use timbre_kernel::media::Media;
use timbre_kernel::providers::Providers;
use timbre_kernel::route::RouteMatch;
use timbre_kernel::testing::Shared;
use timbre_kernel::{
    BoxFuture, Ctx, Fallible, Format, Kernel, LogFilter, Logger, Registry, Resources, Secret,
    ThreadRuntime, block_on,
};

const TEST_PERM: Permission = Permission::new("test.stream");

struct CapturedCtx(Mutex<Option<Ctx>>);

struct TestProvider;

impl CredentialProvider for TestProvider {
    fn check(&self, _ctx: Ctx, credential: Credential) -> BoxFuture<Verdict> {
        let user = match credential {
            Credential::Bearer(secret) => secret.expose().to_owned(),
            _ => String::new(),
        };
        Box::pin(async move {
            let u = UserName::normalize(&user).unwrap();
            Verdict::Recognized(Identity {
                user: u,
                permissions: vec![TEST_PERM],
                device: None,
            })
        })
    }
}

fn extract_bearer(req: &Request) -> Extraction {
    req.header("authorization")
        .and_then(|b| std::str::from_utf8(b).ok())
        .map_or(Extraction::None, |s| {
            Extraction::One(Credential::Bearer(Secret::new(s.to_owned())))
        })
}

fn deny_test(_: &Ctx, _: &Request, _: Denial) -> Response {
    Response::new(401)
}

fn capture_handler(ctx: Ctx, _: Request) -> BoxFuture<Fallible<Response>> {
    if let Some(slot) = ctx.resource::<CapturedCtx>() {
        *slot.0.lock().unwrap() = Some(ctx);
    }
    Box::pin(async { Ok(Response::new(200)) })
}

pub(crate) struct Harness {
    pub(crate) dir: PathBuf,
    pub(crate) kernel: Arc<Kernel>,
    pub(crate) catalog: Option<Arc<FakeCatalog>>,
    pub(crate) logs: Shared,
    captured: Arc<CapturedCtx>,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Harness {
    pub(crate) fn try_new(tag: &str, toml: &str, with_catalog: bool) -> Fallible<Self> {
        Self::try_new_with_providers(tag, toml, with_catalog, None)
    }

    pub(crate) fn try_new_with_providers(
        tag: &str,
        toml: &str,
        with_catalog: bool,
        providers: Option<Arc<dyn Providers>>,
    ) -> Fallible<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "timbre-stream-test-{tag}-{}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("timbre.toml");
        std::fs::write(&cfg_path, toml).unwrap();

        let captured = Arc::new(CapturedCtx(Mutex::new(None)));
        let resources = Resources::new()
            .with(Arc::new(Config::load(Some(&cfg_path))?))
            .unwrap()
            .with(Arc::clone(&captured))
            .unwrap();

        let mut registry = Registry::new()
            .module("stream", timbre_stream::register)
            .unwrap()
            .module("test", |reg| {
                reg.permission(TEST_PERM, "test stream access")?;
                reg.credential_provider(CredentialKind::Bearer, Arc::new(TestProvider))?;
                reg.route(
                    Method::Get,
                    "/_ctx",
                    Guard::Requires {
                        permission: TEST_PERM,
                        extract: extract_bearer,
                        deny: deny_test,
                        form_credentials: false,
                    },
                    capture_handler,
                )?;
                Ok(())
            })
            .unwrap();

        let catalog = with_catalog.then(|| {
            let cat = Arc::new(FakeCatalog::default());
            registry
                .provide::<dyn Catalog>(Arc::clone(&cat) as Arc<dyn Catalog>)
                .unwrap();
            cat
        });
        if let Some(prov) = providers {
            registry.provide::<dyn Providers>(prov).unwrap();
        }

        let logs = Shared::default();
        let logger = Logger::new(
            LogFilter::default(),
            Format::Json,
            Box::new(logs.clone()),
            SystemTime::now,
        );
        let kernel =
            registry.finish_with_resources(logger, Arc::new(ThreadRuntime::new()), resources);
        if let Err(err) = kernel.check_config() {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(err);
        }
        Ok(Self {
            dir,
            kernel,
            catalog,
            logs,
            captured,
        })
    }

    pub(crate) fn new(tag: &str, toml: &str, with_catalog: bool) -> Self {
        Self::try_new(tag, toml, with_catalog).unwrap()
    }

    pub(crate) fn ctx_as(&self, user: &str) -> Ctx {
        let req = dummy_request(Method::Get, &[("authorization", user)]);
        let RouteMatch::Found(matched) = self.kernel.find_route(Method::Get, "/_ctx") else {
            unreachable!("test /_ctx route missing");
        };
        let Ok(auth) = block_on(self.kernel.guarded(Ctx::root(&self.kernel), &matched, &req))
        else {
            unreachable!("test guard denied");
        };
        let _ = block_on(auth.run(req)).unwrap();
        self.captured.0.lock().unwrap().take().unwrap()
    }

    pub(crate) fn ctx_anonymous(&self) -> Ctx {
        Ctx::root(&self.kernel)
    }

    pub(crate) fn media(&self) -> Arc<dyn Media> {
        Ctx::root(&self.kernel).ports().get::<dyn Media>().unwrap()
    }

    pub(crate) fn flush_logs(&self) {
        let _ = self.kernel.flush_log();
    }

    pub(crate) fn add_wav(&self, id: &str, rate: u32, channels: u8, frames: usize) -> PathBuf {
        let path = self.dir.join(format!("{id}.wav"));
        let wav = make_wav_sine(rate, channels, frames);
        let size = u64::try_from(wav.len()).unwrap();
        std::fs::write(&path, &wav).unwrap();
        self.catalog.as_ref().unwrap().insert(
            id,
            FakeEntry {
                path: path.clone(),
                source: MediaSource {
                    path: path.clone(),
                    size,
                    container: "wav".to_owned(),
                    codec: "pcm".to_owned(),
                    duration: Duration::from_secs(u64::try_from(frames).unwrap() / u64::from(rate)),
                    bitrate_kbps: Some((rate * u32::from(channels) * 16) / 1000),
                    sample_rate: Some(rate),
                    channels: Some(channels),
                    bit_depth: Some(16),
                },
            },
        );
        path
    }

    pub(crate) fn add_raw_file(
        &self,
        id: &str,
        bytes: &[u8],
        container: &str,
        codec: &str,
        props: (Option<u32>, Option<u32>, Option<u8>),
    ) -> PathBuf {
        let (bitrate_kbps, sample_rate, channels) = props;
        let path = self.dir.join(format!("{id}.{container}"));
        std::fs::write(&path, bytes).unwrap();
        self.catalog.as_ref().unwrap().insert(
            id,
            FakeEntry {
                path: path.clone(),
                source: MediaSource {
                    path: path.clone(),
                    size: u64::try_from(bytes.len()).unwrap(),
                    container: container.to_owned(),
                    codec: codec.to_owned(),
                    duration: Duration::from_secs(10),
                    bitrate_kbps,
                    sample_rate,
                    channels,
                    bit_depth: None,
                },
            },
        );
        path
    }
}

pub(crate) fn next_chunk(
    stream: &mut Pin<Box<dyn Chunks + Send + Sync>>,
) -> Option<Fallible<Vec<u8>>> {
    block_on(NextChunk(stream))
}

struct NextChunk<'a>(&'a mut Pin<Box<dyn Chunks + Send + Sync>>);

impl std::future::Future for NextChunk<'_> {
    type Output = Option<Fallible<Vec<u8>>>;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.0.as_mut().poll_chunk(cx)
    }
}

pub(crate) fn drain_all(stream: &mut Pin<Box<dyn Chunks + Send + Sync>>) -> Fallible<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(res) = next_chunk(stream) {
        let chunk = res?;
        assert!(!chunk.is_empty(), "Chunks must never yield an empty Vec");
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

pub(crate) fn dummy_request(method: Method, headers: &[(&str, &str)]) -> Request {
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    Request {
        method,
        path: "/stream".to_owned(),
        param: None,
        params: Vec::new(),
        query: Vec::new(),
        headers: headers
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.as_bytes().to_vec()))
            .collect(),
        peer: SocketAddr::new(ip, 1234),
        client: ip,
        from_trusted_proxy: false,
        body: Body::Empty,
    }
}
