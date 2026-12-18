//! Shared full-stack harness for `crates/timbre/tests/subsonic`.

#![expect(
    clippy::unwrap_used,
    reason = "integration fixture setup failures must fail the test"
)]

#[path = "../../src/modules.rs"]
pub(crate) mod modules;

use std::fmt::Write as _;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use timbre_edge_config::Config;
use timbre_edge_sqlite::SharedDatabase;
use timbre_edge_subsonic::serde_json::Value;
use timbre_kernel::http::{Body, Method, Request, Response};
use timbre_kernel::route::RouteMatch;
use timbre_kernel::signals::DeviceIssued;
use timbre_kernel::{
    Ctx, Fallible, Kernel, LogFilter, Logger, Port, Resources, ThreadRuntime, block_on,
};

pub(crate) struct CapturedSecret(std::sync::Mutex<Option<String>>);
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

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub(crate) struct FullStack {
    pub(crate) kernel: Arc<Kernel>,
    pub(crate) api_key: Option<String>,
    pub(crate) bob_key: Option<String>,
    // Declared last so `kernel` closes SQLite handles before the directory is removed on Windows.
    _dir: TempDir,
}

impl FullStack {
    pub(crate) fn new(tag: &str) -> Self {
        Self::with_config(tag, "")
    }

    /// The default one-track library under `extra` appended to the config.
    pub(crate) fn with_config(tag: &str, extra: &str) -> Self {
        Self::build(tag, extra, |music| {
            let album_dir = music.join("Alpha");
            fs::create_dir_all(&album_dir).unwrap();
            fs::write(
                album_dir.join("track.flac"),
                include_bytes!("../../../edge/tags/tests/fixtures/tone.flac"),
            )
            .unwrap();
            fs::write(
                album_dir.join("cover.png"),
                include_bytes!("../../../edge/tags/tests/fixtures/cover.png"),
            )
            .unwrap();
            fs::write(
                album_dir.join("track.lrc"),
                b"[00:01.00] Hello world
[00:02.00] Second line
",
            )
            .unwrap();
        })
    }

    pub(crate) fn with_library(tag: &str, populate: impl FnOnce(&Path)) -> Self {
        Self::build(tag, "", populate)
    }

    fn build(tag: &str, extra: &str, populate: impl FnOnce(&Path)) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nonce = hex_encode(&timbre_edge_crypto::random_bytes::<8>().unwrap());
        let dir = std::env::temp_dir().join(format!(
            "timbre-subsonic-e2e-{tag}-{}-{n}-{nonce}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let music = dir.join("music");
        let data = dir.join("data");
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&music).unwrap();
        populate(&music);

        let cfg = dir.join("timbre.toml");
        fs::write(
            &cfg,
            format!(
                "[server]\ndata_dir = '{}'\n[library]\nroots = ['{}']\nscan_on_start = false\nwatch = false\nenrich_lyrics = false\n{extra}",
                data.display(),
                music.display()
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

        let captured = Arc::new(CapturedSecret(std::sync::Mutex::new(None)));
        let mut reg = modules::registry().unwrap();
        reg.provide(Arc::clone(&captured)).unwrap();
        reg.on::<DeviceIssued>(capture_secret);
        let kernel = reg.finish_with_resources(
            Logger::stdout(LogFilter::default()),
            Arc::new(ThreadRuntime::new()),
            resources,
        );
        kernel.check_config().unwrap();
        let ctx = Ctx::root(&kernel).for_cli();

        if let Some((scan_cmd, _)) = kernel.find_command(&["scan".into()]) {
            block_on(scan_cmd(ctx.clone(), Vec::new())).unwrap();
        }
        let mut api_key = None;
        let mut bob_key = None;
        if let Some((add_user, _)) = kernel.find_command(&["user".into(), "add".into()]) {
            block_on(add_user(
                ctx.clone(),
                vec!["alice".into(), "--admin".into()],
            ))
            .unwrap();
            block_on(add_user(ctx.clone(), vec!["bob".into()])).unwrap();
        }
        if let Some((grant, _)) = kernel.find_command(&["user".into(), "grant".into()])
            && (matches!(
                kernel.find_route(Method::Get, "/rest/ping"),
                RouteMatch::Found(_)
            ) || matches!(
                kernel.find_route(Method::Get, "/rest/search2"),
                RouteMatch::Found(_)
            ))
        {
            let _ = block_on(grant(
                ctx.clone(),
                vec!["bob".into(), "subsonic.listen".into()],
            ));
        }
        if let Some((issue, _)) = kernel.find_command(&["device".into(), "issue".into()]) {
            block_on(issue(ctx.clone(), vec!["alice".into(), "phone".into()])).unwrap();
            api_key = captured.0.lock().unwrap().take();
            block_on(issue(ctx, vec!["bob".into(), "tablet".into()])).unwrap();
            bob_key = captured.0.lock().unwrap().take();
        }

        Self {
            kernel,
            api_key,
            bob_key,
            _dir: TempDir(dir),
        }
    }

    /// Run a CLI command line; returns the secret it issued, if any.
    pub(crate) fn command(&self, line: &str) -> Option<String> {
        let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        let (handler, rest) = self.kernel.find_command(&args).unwrap();
        block_on(handler(Ctx::root(&self.kernel).for_cli(), rest)).unwrap();
        let captured = Ctx::root(&self.kernel).ports().get::<CapturedSecret>()?;
        captured.0.lock().unwrap().take()
    }

    pub(crate) fn has_route(&self, method: Method, path: &str) -> bool {
        matches!(self.kernel.find_route(method, path), RouteMatch::Found(_))
    }

    pub(crate) fn send_raw(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, &str)],
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> Response {
        let matched = match self.kernel.find_route(method, path) {
            RouteMatch::Found(matched) => Some(matched),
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
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_ascii_lowercase(), v.as_bytes().to_vec()))
                .collect(),
            peer: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4533),
            client: IpAddr::V4(Ipv4Addr::LOCALHOST),
            from_trusted_proxy: false,
            body: if body.is_empty() {
                Body::Empty
            } else {
                Body::Bytes(body)
            },
        };
        match block_on(self.kernel.guarded(Ctx::root(&self.kernel), &matched, &req)) {
            Ok(auth) => block_on(auth.run(req)).unwrap(),
            Err(denied) => denied,
        }
    }

    pub(crate) fn json(&self, path: &str, query: &[(&str, &str)]) -> Value {
        let mut q = query.to_vec();
        if !q.iter().any(|(k, _)| *k == "f") {
            q.push(("f", "json"));
        }
        let resp = self.send_raw(Method::Get, path, &q, &[], Vec::new());
        let bytes = resp.body.as_bytes().unwrap_or(&[]);
        timbre_edge_subsonic::serde_json::from_slice(bytes).unwrap()
    }

    pub(crate) fn authed_json(&self, path: &str, extra: &[(&str, &str)]) -> Value {
        let key = self.api_key.as_deref().unwrap();
        self.authed_json_as(key, path, extra)
    }

    pub(crate) fn authed_json_as(&self, key: &str, path: &str, extra: &[(&str, &str)]) -> Value {
        let mut q = vec![("apiKey", key), ("f", "json"), ("c", "TestClient")];
        q.extend_from_slice(extra);
        let resp = self.send_raw(Method::Get, path, &q, &[], Vec::new());
        assert_eq!(resp.status, 200, "{path} status");
        let bytes = resp.body.as_bytes().unwrap_or(&[]);
        timbre_edge_subsonic::serde_json::from_slice(bytes).unwrap()
    }
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

pub(crate) fn drain_body(body: Body) -> Vec<u8> {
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
