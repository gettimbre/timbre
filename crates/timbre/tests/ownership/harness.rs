//! Full-stack harness for local ownership upgrades: the real
//! `provider-fixture` child process, SQLite, every module, a music root the
//! test writes tagged files into, and CLI scans.

#![expect(
    clippy::unwrap_used,
    reason = "integration fixture setup failures must fail the test loudly"
)]

#[path = "../../src/modules.rs"]
pub(crate) mod modules;

use std::fmt::Write as _;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use timbre_edge_api::serde_json::{self, Value};
use timbre_edge_config::Config;
use timbre_edge_crypto::sha256;
use timbre_edge_runtime::TokioRuntime;
use timbre_edge_sqlite::SharedDatabase;
use timbre_edge_tags::fixtures::{VorbisComments, WriteOptions, write};
use timbre_kernel::http::{Body, Method, Request, Response};
use timbre_kernel::route::RouteMatch;
use timbre_kernel::signals::DeviceIssued;
use timbre_kernel::{Ctx, Fallible, Kernel, LogFilter, Logger, Port, Resources, Runtime};

pub(crate) const TONE_FLAC: &[u8] = include_bytes!("../../../edge/tags/tests/fixtures/tone.flac");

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

pub(crate) struct Stack {
    kernel: Arc<Kernel>,
    runtime: Arc<TokioRuntime>,
    pub(crate) alice: String,
    /// Device key of `bob`, who holds `api.listen` only.
    pub(crate) bob: String,
    pub(crate) music: PathBuf,
    dir: PathBuf,
}

impl Drop for Stack {
    fn drop(&mut self) {
        self.runtime.trigger_shutdown();
        let _ = self.kernel.wait_jobs(Duration::from_secs(5));
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Stack {
    /// A server whose library root is empty; `archive` sets `import_dir`.
    pub(crate) async fn new(tag: &str, archive: bool) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("timbre-own-e2e-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let music = dir.join("music");
        let data = dir.join("data");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&music).unwrap();
        let (bin, sha_hex) = build_fixture();
        let import = if archive {
            format!(
                "import_dir = {:?}\n",
                music.join("Archive").display().to_string()
            )
        } else {
            String::new()
        };
        let cfg = dir.join("timbre.toml");
        fs::write(
            &cfg,
            format!(
                "[server]\ndata_dir = {:?}\n\n[library]\nroots = [{:?}]\nscan_on_start = false\nwatch = false\n{import}\n[providers.plugins.fixture]\nbinary = {:?}\nsha256 = {:?}\nrequires_account = true\n",
                data.display().to_string(),
                music.display().to_string(),
                bin.display().to_string(),
                sha_hex,
            ),
        )
        .unwrap();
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
        let kernel = reg.finish_with_resources(
            Logger::stdout(LogFilter::parse("warn").unwrap_or_default()),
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
        issue(cli.clone(), vec!["alice".into(), "desktop".into()])
            .await
            .unwrap();
        let alice = captured.0.lock().unwrap().take().unwrap();
        add_user(cli.clone(), vec!["bob".into()]).await.unwrap();
        let (grant, _) = kernel
            .find_command(&["user".into(), "grant".into()])
            .unwrap();
        grant(cli.clone(), vec!["bob".into(), "api.listen".into()])
            .await
            .unwrap();
        issue(cli, vec!["bob".into(), "phone".into()])
            .await
            .unwrap();
        let bob = captured.0.lock().unwrap().take().unwrap();
        kernel.start_jobs(&Ctx::root(&kernel));
        let stack = Self {
            kernel,
            runtime,
            alice,
            bob,
            music,
            dir,
        };
        stack.link_fixture().await;
        stack
    }

    async fn link_fixture(&self) {
        for _ in 0..100 {
            let (_, body) = self.call(Method::Get, "/api/v1/providers", &[], b"").await;
            if body.pointer("/providers/0/health").and_then(Value::as_str) == Some("ready") {
                break;
            }
            let _ = Ctx::root(&self.kernel)
                .blocking(|| std::thread::sleep(Duration::from_millis(50)))
                .await;
        }
        let (st, _) = self
            .call(Method::Post, "/api/v1/providers/fixture/link", &[], b"{}")
            .await;
        assert_eq!(st, 200);
        let (st, _) = self
            .call(
                Method::Post,
                "/api/v1/providers/fixture/link/complete",
                &[],
                br#"{"method":"oauth_pkce","secret":"tok-alice-own"}"#,
            )
            .await;
        assert_eq!(st, 200);
    }

    /// Write a copy of the FLAC fixture tagged with `tags` under the music root.
    pub(crate) fn write_flac(&self, relative: &str, tags: &[(&str, &str)]) -> Vec<u8> {
        let path = self.music.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, TONE_FLAC).unwrap();
        let mut tag = VorbisComments::new();
        for &(key, value) in tags {
            tag.push(key.to_owned(), value.to_owned());
        }
        write(&path, &tag, WriteOptions::default()).unwrap();
        fs::read(&path).unwrap()
    }

    pub(crate) fn path(&self, relative: &str) -> PathBuf {
        self.music.join(relative)
    }

    /// Run the `scan` command to completion (`--full` rereads every tag).
    pub(crate) async fn scan(&self, full: bool) {
        let cli = Ctx::root(&self.kernel).for_cli();
        let (scan, _) = self.kernel.find_command(&["scan".into()]).unwrap();
        let args = if full {
            vec!["--full".into()]
        } else {
            Vec::new()
        };
        scan(cli, args).await.unwrap();
    }

    /// The id of the one local track titled `title`.
    pub(crate) async fn local_id(&self, title: &str) -> String {
        let (st, found) = self
            .call(Method::Get, "/api/v1/search", &[("q", title)], b"")
            .await;
        assert_eq!(st, 200);
        let items = found.pointer("/tracks/items").unwrap().as_array().unwrap();
        let hit = items
            .iter()
            .find(|t| t.pointer("/title").and_then(Value::as_str) == Some(title))
            .unwrap();
        hit.pointer("/id").unwrap().as_str().unwrap().to_owned()
    }

    /// Send an authenticated federated (`entities=1`) request as `alice`.
    pub(crate) async fn send(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: &[u8],
    ) -> Response {
        self.send_as(&self.alice, method, path, query, body).await
    }

    /// [`Self::send`] with the device key `key`.
    pub(crate) async fn send_as(
        &self,
        key: &str,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        body: &[u8],
    ) -> Response {
        let matched = match self.kernel.find_route(method, path) {
            RouteMatch::Found(m) => Some(m),
            _ => None,
        }
        .unwrap();
        let req = Request {
            method,
            path: path.to_owned(),
            param: matched.param().map(str::to_owned),
            params: matched.params().to_vec(),
            query: query
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            headers: vec![
                ("x-timbre-key".to_owned(), key.as_bytes().to_vec()),
                ("x-timbre-capabilities".to_owned(), b"entities=1".to_vec()),
                ("content-type".to_owned(), b"application/json".to_vec()),
            ],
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
        query: &[(&str, &str)],
        body: &[u8],
    ) -> (u16, Value) {
        let resp = self.send(method, path, query, body).await;
        let bytes = resp.body.as_bytes().unwrap_or(&[]);
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(bytes).unwrap()
        };
        (resp.status, value)
    }

    /// The full body of `GET /api/v1/stream/{id}`, with its status.
    pub(crate) async fn stream(&self, id: &str) -> (u16, Vec<u8>, bool) {
        let resp = self
            .send(Method::Get, &format!("/api/v1/stream/{id}"), &[], b"")
            .await;
        let local = resp.header("last-modified").is_some();
        let status = resp.status;
        (status, drain(resp.body).await, local)
    }

    /// The stored entity `id` as the API reports it.
    pub(crate) async fn entity(&self, id: &str) -> Value {
        let (st, batch) = self
            .call(Method::Get, "/api/v1/entities", &[("ids", id)], b"")
            .await;
        assert_eq!(st, 200);
        batch.pointer("/entities/0").unwrap().clone()
    }
}

/// `(source, native, origin)` of every link on an entity, in API order.
pub(crate) fn links(entity: &Value) -> Vec<(String, String, String)> {
    let text = |link: &Value, key: &str| link.get(key).unwrap().as_str().unwrap().to_owned();
    let mut out: Vec<_> = entity
        .get("sources")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|l| (text(l, "source"), text(l, "native"), text(l, "origin")))
        .collect();
    out.sort();
    out
}

pub(crate) fn exists(path: &Path) -> bool {
    path.is_file()
}

async fn drain(body: Body) -> Vec<u8> {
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
