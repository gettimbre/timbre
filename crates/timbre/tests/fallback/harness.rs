//! Full-stack harness for playback fallback: several `provider-fixture`
//! processes under different ids, SQLite, every module and a music root the
//! test writes tagged files into.

#[path = "../../src/modules.rs"]
pub(crate) mod modules;

use std::fmt::Write as _;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};
use timbre_edge_api::serde_json::{self, Value};
use timbre_edge_config::Config;
use timbre_edge_crypto::sha256;
use timbre_edge_runtime::TokioRuntime;
use timbre_edge_sqlite::SharedDatabase;
use timbre_edge_tags::fixtures::{VorbisComments, WriteOptions, write};
use timbre_kernel::http::{Body, Method, Request, Response};
use timbre_kernel::route::RouteMatch;
use timbre_kernel::signals::DeviceIssued;
use timbre_kernel::testing::Shared;
use timbre_kernel::{Ctx, Fallible, Format, Kernel, LogFilter, Logger, Port, Resources, Runtime};

const TONE_FLAC: &[u8] = include_bytes!("../../../edge/tags/tests/fixtures/tone.flac");

struct CapturedSecret(Mutex<Option<String>>);
impl Port for CapturedSecret {}

#[expect(
    clippy::unnecessary_wraps,
    reason = "signature is Handler<DeviceIssued>"
)]
fn capture_secret(ctx: &Ctx, sig: &DeviceIssued) -> Fallible {
    if let Some(slot) = ctx.ports().get::<CapturedSecret>() {
        *slot.0.lock().unwrap() = Some(sig.secret.expose().clone());
    }
    Ok(())
}

fn build_fixture() -> (PathBuf, String) {
    static BUILT: OnceLock<(PathBuf, String)> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            let root = manifest_dir.parent().and_then(|p| p.parent()).unwrap();
            let manifest = root.join("plugin-sdk").join("Cargo.toml");
            let status = Command::new(env!("CARGO"))
                .args([
                    "build",
                    "--manifest-path",
                    manifest.to_str().unwrap(),
                    "--bin",
                    "provider-fixture",
                    "--locked",
                ])
                .status()
                .unwrap();
            assert!(status.success(), "provider-fixture build failed");
            let bin = root.join(format!(
                "plugin-sdk/target/debug/provider-fixture{}",
                std::env::consts::EXE_SUFFIX
            ));
            let digest = sha256(&fs::read(&bin).unwrap());
            let mut hex = String::new();
            for b in digest.as_bytes() {
                let _ = write!(hex, "{b:02x}");
            }
            (bin, hex)
        })
        .clone()
}

/// Byte at `pos` of the fixture's synthetic remote stream.
pub(crate) fn fixture_pattern_byte(pos: u64) -> u8 {
    let mixed = (pos ^ (pos >> 8) ^ (pos >> 16))
        .wrapping_mul(31)
        .wrapping_add(17);
    let [low, ..] = mixed.to_le_bytes();
    low
}

/// One extra provider: a fixture process announcing `id`.
pub(crate) struct Extra {
    pub(crate) id: &'static str,
    /// `TIMBRE_FIXTURE_ALT_PREVIEW`: `plays` or `refuses`.
    pub(crate) alt: &'static str,
    pub(crate) requires_account: bool,
    /// `TIMBRE_FIXTURE_SEARCH_DELAY_MS`; zero answers at once.
    pub(crate) search_delay_ms: u64,
}

pub(crate) struct Stack {
    kernel: Arc<Kernel>,
    runtime: Arc<TokioRuntime>,
    alice: String,
    music: PathBuf,
    dir: PathBuf,
    log: Shared,
}

impl Drop for Stack {
    fn drop(&mut self) {
        self.runtime.trigger_shutdown();
        let _ = self.kernel.wait_jobs(Duration::from_secs(5));
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Stack {
    /// The primary `fixture` provider, linked for alice, plus `extras`;
    /// `providers` goes into the `[providers]` table.
    pub(crate) async fn new(tag: &str, providers: &str, extras: &[Extra]) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "timbre-fallback-e2e-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let music = dir.join("music");
        let data = dir.join("data");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&music).unwrap();
        let (bin, sha) = build_fixture();
        let mut toml = format!(
            "[server]\ndata_dir = {:?}\n\n[library]\nroots = [{:?}]\nscan_on_start = false\nwatch = false\n\n[providers]\n{providers}\n\n[providers.plugins.fixture]\nbinary = {:?}\nsha256 = {sha:?}\nrequires_account = true\n\n[providers.plugins.fixture.env]\nTIMBRE_FIXTURE_LOCATE_LOG = {:?}\n",
            data.display().to_string(),
            music.display().to_string(),
            bin.display().to_string(),
            dir.join("locate-fixture.log").display().to_string(),
        );
        for extra in extras {
            let log = dir.join(format!("search-{}.log", extra.id));
            let _ = write!(
                toml,
                "\n[providers.plugins.{id}]\nbinary = {:?}\nsha256 = {sha:?}\nrequires_account = {}\n\n[providers.plugins.{id}.env]\nTIMBRE_FIXTURE_PROVIDER_ID = {id:?}\nTIMBRE_FIXTURE_ALT_PREVIEW = {:?}\nTIMBRE_FIXTURE_SEARCH_LOG = {:?}\nTIMBRE_FIXTURE_SEARCH_DELAY_MS = \"{}\"\n",
                bin.display().to_string(),
                extra.requires_account,
                extra.alt,
                log.display().to_string(),
                extra.search_delay_ms,
                id = extra.id,
            );
        }
        let cfg = dir.join("timbre.toml");
        fs::write(&cfg, toml).unwrap();
        let resources = Resources::new()
            .with(Arc::new(Config::load(Some(&cfg)).unwrap()))
            .unwrap()
            .with(Arc::new(SharedDatabase::new(
                data.join("timbre.db"),
                |_, _| Ok(()),
            )))
            .unwrap();
        let captured = Arc::new(CapturedSecret(Mutex::new(None)));
        let mut reg = modules::registry().unwrap();
        reg.provide(Arc::clone(&captured)).unwrap();
        reg.on::<DeviceIssued>(capture_secret);
        let runtime = TokioRuntime::current();
        let log = Shared::default();
        let kernel = reg.finish_with_resources(
            Logger::new(
                LogFilter::parse("info").unwrap(),
                Format::Json,
                Box::new(log.clone()),
                SystemTime::now,
            ),
            Arc::clone(&runtime) as Arc<dyn Runtime>,
            resources,
        );
        kernel.check_config().unwrap();
        let cli = Ctx::root(&kernel).for_cli();
        let (add_user, _) = kernel.find_command(&["user".into(), "add".into()]).unwrap();
        add_user(cli.clone(), vec!["alice".into(), "--admin".into()])
            .await
            .unwrap();
        let (issue, _) = kernel
            .find_command(&["device".into(), "issue".into()])
            .unwrap();
        issue(cli, vec!["alice".into(), "desktop".into()])
            .await
            .unwrap();
        let alice = captured.0.lock().unwrap().take().unwrap();
        kernel.start_jobs(&Ctx::root(&kernel));
        let stack = Self {
            kernel,
            runtime,
            alice,
            music,
            dir,
            log,
        };
        stack.wait_ready(1 + extras.len()).await;
        stack.link_fixture().await;
        stack
    }

    async fn wait_ready(&self, count: usize) {
        let mut ready = 0;
        for _ in 0..200 {
            ready = self.ready_count().await;
            if ready == count {
                break;
            }
            let _ = Ctx::root(&self.kernel)
                .blocking(|| std::thread::sleep(Duration::from_millis(50)))
                .await;
        }
        assert_eq!(ready, count, "providers did not become ready");
    }

    async fn ready_count(&self) -> usize {
        let (_, body) = self.call(Method::Get, "/api/v1/providers", &[], b"").await;
        body.pointer("/providers")
            .and_then(Value::as_array)
            .map_or(0, |all| {
                all.iter()
                    .filter(|p| p.pointer("/health").and_then(Value::as_str) == Some("ready"))
                    .count()
            })
    }

    /// Link, or relink, alice's account on the primary `fixture` provider.
    pub(crate) async fn link_fixture(&self) {
        let (st, _) = self
            .call(Method::Post, "/api/v1/providers/fixture/link", &[], b"{}")
            .await;
        assert_eq!(st, 200);
        let (st, _) = self
            .call(
                Method::Post,
                "/api/v1/providers/fixture/link/complete",
                &[],
                br#"{"method":"oauth_pkce","secret":"tok-alice-fallback"}"#,
            )
            .await;
        assert_eq!(st, 200);
    }

    /// Log lines of `event` written so far.
    pub(crate) fn logged(&self, event: &str) -> Vec<String> {
        assert!(self.kernel.flush_log(), "log sink did not catch up");
        self.log.lines_for(event)
    }

    /// Searches the provider `id` has answered.
    pub(crate) fn searches(&self, id: &str) -> usize {
        fs::read_to_string(self.dir.join(format!("search-{id}.log")))
            .map_or(0, |log| log.lines().count())
    }

    /// Times the primary `fixture` provider was asked to locate `native`.
    pub(crate) fn locates(&self, native: &str) -> usize {
        fs::read_to_string(self.dir.join("locate-fixture.log"))
            .map_or(0, |log| log.lines().filter(|line| *line == native).count())
    }

    /// Write a copy of the FLAC fixture tagged with `tags` and scan it in.
    pub(crate) async fn add_local(&self, relative: &str, tags: &[(&str, &str)]) -> Vec<u8> {
        let path = self.music.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, TONE_FLAC).unwrap();
        let mut tag = VorbisComments::new();
        for &(key, value) in tags {
            tag.push(key.to_owned(), value.to_owned());
        }
        write(&path, &tag, WriteOptions::default()).unwrap();
        let cli = Ctx::root(&self.kernel).for_cli();
        let (scan, _) = self.kernel.find_command(&["scan".into()]).unwrap();
        scan(cli, Vec::new()).await.unwrap();
        fs::read(&path).unwrap()
    }

    /// Send an authenticated request with extra `headers`.
    pub(crate) async fn send(
        &self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Response {
        let (clean_path, raw_query) = path.split_once('?').unwrap_or((path, ""));
        let query: Vec<(String, String)> = if raw_query.is_empty() {
            Vec::new()
        } else {
            raw_query
                .split('&')
                .filter_map(|pair| pair.split_once('='))
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect()
        };
        let matched = match self.kernel.find_route(method, clean_path) {
            RouteMatch::Found(m) => Some(m),
            _ => None,
        }
        .unwrap();
        let mut all = vec![
            ("x-timbre-key".to_owned(), self.alice.as_bytes().to_vec()),
            ("content-type".to_owned(), b"application/json".to_vec()),
        ];
        all.extend(
            headers
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.as_bytes().to_vec())),
        );
        let req = Request {
            method,
            path: clean_path.to_owned(),
            param: matched.param().map(str::to_owned),
            params: matched.params().to_vec(),
            query,
            headers: all,
            peer: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 40_000),
            client: IpAddr::V4(Ipv4Addr::LOCALHOST),
            from_trusted_proxy: false,
            body: if body.is_empty() {
                Body::Empty
            } else {
                Body::Bytes(body.to_vec())
            },
        };
        match self
            .kernel
            .guarded(Ctx::root(&self.kernel), &matched, &req)
            .await
        {
            Ok(auth) => auth.run(req).await.unwrap(),
            Err(denied) => denied,
        }
    }

    pub(crate) async fn call(
        &self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> (u16, Value) {
        let resp = self.send(method, path, headers, body).await;
        let bytes = drain(resp.body).await;
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        (resp.status, value)
    }
}

pub(crate) fn header(resp: &Response, name: &str) -> Option<String> {
    resp.header(name)
        .map(|v| String::from_utf8_lossy(v).into_owned())
}

pub(crate) async fn drain(body: Body) -> Vec<u8> {
    match body {
        Body::Empty => Vec::new(),
        Body::Bytes(v) => v,
        Body::Stream(mut stream) => {
            let mut out = Vec::new();
            while let Some(chunk) = std::future::poll_fn(|cx| stream.as_mut().poll_chunk(cx)).await
            {
                out.extend_from_slice(&chunk.unwrap());
            }
            out
        }
    }
}
