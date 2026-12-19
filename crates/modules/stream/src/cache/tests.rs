use super::store::{is_safe_stem, sanitize_cache_key};
use super::*;
use std::io::Read as _;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use timbre_kernel::credential::{Credential, CredentialKind, CredentialProvider, Verdict};
use timbre_kernel::guard::{Denial, Extraction, Guard};
use timbre_kernel::http::{Body, Method, Request, Response};
use timbre_kernel::identity::{Identity, Permission, UserName};
use timbre_kernel::route::RouteMatch;
use timbre_kernel::testing::Shared;
use timbre_kernel::{
    BoxFuture, Fallible, Format, Kernel, LogFilter, Logger, Registry, Resources, Secret,
    ThreadRuntime, block_on,
};

const TEST_PERM: Permission = Permission::new("stream.cache_unit");

struct CapturedCtx(Mutex<Option<Ctx>>);

struct TestCreds;

impl CredentialProvider for TestCreds {
    fn check(&self, _ctx: Ctx, credential: Credential) -> BoxFuture<Verdict> {
        let user = match credential {
            Credential::Bearer(secret) => secret.expose().to_owned(),
            _ => String::new(),
        };
        Box::pin(async move {
            let u = UserName::normalize(&user).expect("user");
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
        *slot.0.lock().expect("capture lock") = Some(ctx);
    }
    Box::pin(async { Ok(Response::new(200)) })
}

struct TestKernel {
    kernel: Arc<Kernel>,
    captured: Arc<CapturedCtx>,
}

impl TestKernel {
    fn new() -> Self {
        let logger = Logger::new(
            LogFilter::parse("debug").unwrap_or_default(),
            Format::Json,
            Box::new(Shared::default()),
            timbre_kernel::testing::fixed,
        );
        let captured = Arc::new(CapturedCtx(Mutex::new(None)));
        let resources = Resources::new()
            .with(Arc::clone(&captured))
            .expect("captured");
        let registry = Registry::new()
            .module("test", |reg| {
                reg.permission(TEST_PERM, "test cache unit")?;
                reg.credential_provider(CredentialKind::Bearer, Arc::new(TestCreds))?;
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
            .expect("register test module");
        let kernel =
            registry.finish_with_resources(logger, Arc::new(ThreadRuntime::new()), resources);
        Self { kernel, captured }
    }

    fn ctx_as(&self, user: &str) -> Ctx {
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
        let RouteMatch::Found(matched) = self.kernel.find_route(Method::Get, "/_ctx") else {
            panic!("missing /_ctx route");
        };
        let Ok(auth) = block_on(self.kernel.guarded(Ctx::root(&self.kernel), &matched, &req))
        else {
            panic!("guard denied");
        };
        let _ = block_on(auth.run(req)).expect("run capture");
        self.captured
            .0
            .lock()
            .expect("capture lock")
            .take()
            .expect("captured ctx")
    }

    fn ctx_anonymous(&self) -> Ctx {
        Ctx::root(&self.kernel)
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "timbre-stream-cache-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn spec(user: &str, track_id: &str, expected_size: Option<u64>) -> CacheWriteSpec {
    CacheWriteSpec {
        user: user.to_owned(),
        track_id: track_id.to_owned(),
        codec: "opus".to_owned(),
        container: "webm".to_owned(),
        content_type: "audio/webm".to_owned(),
        duration_ms: 180_000,
        resolved_source: "ytm".to_owned(),
        expected_size,
        bitrate_kbps: Some(128),
        sample_rate: Some(48_000),
        channels: Some(2),
        is_preview: false,
        stream_duration_ms: Some(180_000),
        full_duration_ms: Some(180_000),
    }
}

#[test]
fn key_sanitization_blocks_path_traversal_and_delimiter_collisions() {
    for raw in [
        "../../etc/passwd",
        "ytm~..\\..\\evil",
        "sc~track/with/slashes?token=abc",
        "yandex~track:123\0nul",
    ] {
        let key = sanitize_cache_key("alice", raw);
        assert!(is_safe_stem(&key), "unsafe stem for {raw:?}: {key}");
        assert!(!key.contains('/'));
        assert!(!key.contains('\\'));
        assert!(!key.contains(".."));
    }
    assert_ne!(
        sanitize_cache_key("alice", "ytm~a"),
        sanitize_cache_key("alice", "ytm~b")
    );
    assert_ne!(
        sanitize_cache_key("alice", "ytm~a"),
        sanitize_cache_key("bob", "ytm~a")
    );
    // Length-prefixed user prevents boundary shifts between user and track_id.
    assert_ne!(sanitize_cache_key("ab", "c"), sanitize_cache_key("a", "bc"));
    assert_ne!(
        sanitize_cache_key("a\0", "b"),
        sanitize_cache_key("a", "\0b")
    );
}

#[test]
fn atomic_write_persists_across_restarts_and_rejects_truncated_empty_and_previews() {
    let tmp = TempDir::new("atomic");
    let tk = TestKernel::new();
    let ctx = tk.ctx_as("alice");
    let bob = tk.ctx_as("bob");
    let anon = tk.ctx_anonymous();
    let cfg = StreamCacheConfig {
        enabled: true,
        dir: tmp.0.clone(),
        max_bytes: 1024 * 1024,
    };
    let cache = StreamCache::new(cfg.clone());

    // 1. Atomic write on complete transfer.
    let payload = b"OpusHead-complete-audio-payload-0123456789";
    let mut w = cache
        .begin_write(&ctx, spec("alice", "ytm~good", Some(payload.len() as u64)))
        .expect("begin write");
    w.write_chunk(&payload[..10]);
    // Not visible before completion.
    assert!(cache.lookup_meta("alice", "ytm~good").is_none());
    w.write_chunk(&payload[10..]);
    drop(w);

    // Visible immediately after exact completion, and readable across a fresh cache instance.
    let reloaded = StreamCache::new(cfg);
    assert!(reloaded.lookup_meta("bob", "ytm~good").is_none());
    assert!(reloaded.open_cached(&bob, "ytm~good").is_none());
    assert!(reloaded.open_cached(&anon, "ytm~good").is_none());

    let (mut file, fs_meta, meta) = reloaded
        .open_cached(&ctx, "ytm~good")
        .expect("cache hit after reload");
    assert_eq!(fs_meta.len(), payload.len() as u64);
    assert_eq!(meta.user, "alice");
    assert_eq!(meta.codec, "opus");
    assert_eq!(meta.content_type, "audio/webm");
    assert_eq!(meta.duration_ms, 180_000);
    assert_eq!(meta.resolved_source, "ytm");
    let mut read_back = Vec::new();
    file.read_to_end(&mut read_back).expect("read cached");
    assert_eq!(read_back, payload);

    // 2. Truncated write (dropped before expected_size) must NOT commit and must clean up temp file.
    let mut trunc = cache
        .begin_write(&ctx, spec("alice", "ytm~trunc", Some(100)))
        .expect("begin trunc");
    trunc.write_chunk(b"only-20-bytes-here!!");
    drop(trunc);
    assert!(cache.lookup_meta("alice", "ytm~trunc").is_none());

    // 3. Zero-byte timed write must NOT commit.
    let mut empty = cache
        .begin_write(&ctx, spec("alice", "ytm~empty", None))
        .expect("begin empty");
    empty.finish_eof();
    assert!(cache.lookup_meta("alice", "ytm~empty").is_none());

    // 4. Preview-flagged and short (<15s when track is longer) streams must be rejected.
    let mut preview = spec("alice", "ytm~preview", Some(1024));
    preview.is_preview = true;
    assert!(cache.begin_write(&ctx, preview).is_none());

    let mut short_sample = spec("alice", "ytm~short_sample", Some(1024));
    short_sample.stream_duration_ms = Some(10_000);
    short_sample.full_duration_ms = Some(210_000);
    assert!(cache.begin_write(&ctx, short_sample).is_none());

    // Genuine short interlude (10s track whose full length is 10s) is allowed.
    let mut short_real = spec("alice", "ytm~interlude", Some(16));
    short_real.stream_duration_ms = Some(10_000);
    short_real.full_duration_ms = Some(10_000);
    assert!(cache.begin_write(&ctx, short_real).is_some());

    // Empty user is rejected.
    assert!(
        cache
            .begin_write(&ctx, spec("", "ytm~nouser", Some(16)))
            .is_none()
    );

    // Verify no leftover `.tmp-*` files remain on disk.
    let leftovers: Vec<_> = fs::read_dir(&tmp.0)
        .expect("read dir")
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "leftover tmp files: {leftovers:?}");
}

#[test]
fn scan_existing_purges_legacy_v1_entries() {
    let tmp = TempDir::new("v1purge");
    let stem = "a".repeat(64);
    let audio = store::audio_path(&tmp.0, &stem);
    let meta = store::meta_path(&tmp.0, &stem);
    fs::write(&audio, b"legacy-audio-bytes").expect("write v1 audio");
    fs::write(
        &meta,
        "v=1\ntrack_id=ytm~legacy\ncodec=opus\ncontainer=webm\ncontent_type=audio/webm\nduration_ms=1000\nresolved_source=ytm\nsize_bytes=18\nlast_accessed_at=1\n",
    )
    .expect("write v1 meta");

    let entries = scan_existing(&tmp.0);
    assert!(entries.is_empty(), "v=1 entries must be rejected");
    assert!(!meta.exists(), "v=1 meta must be deleted");
    assert!(!audio.exists(), "v=1 audio must be deleted");
}

#[test]
fn lru_eviction_enforces_max_bytes_and_preserves_recently_accessed_tracks() {
    let tmp = TempDir::new("lru");
    let tk = TestKernel::new();
    let ctx = tk.ctx_as("alice");
    let cache = StreamCache::new(StreamCacheConfig {
        enabled: true,
        dir: tmp.0.clone(),
        max_bytes: 100,
    });

    let write_track = |id: &str, byte: u8, len: usize| {
        let data = vec![byte; len];
        let mut w = cache
            .begin_write(&ctx, spec("alice", id, Some(len as u64)))
            .expect("begin");
        w.write_chunk(&data);
    };

    write_track("sc~t1", b'A', 40);
    write_track("sc~t2", b'B', 40);
    // Bump t1's last_accessed_at so t2 becomes the oldest entry.
    {
        let mut guard = cache.index.lock().expect("lock");
        let s1 = sanitize_cache_key("alice", "sc~t1");
        let s2 = sanitize_cache_key("alice", "sc~t2");
        guard.entries.get_mut(&s1).expect("t1").last_accessed_at = 2_000;
        guard.entries.get_mut(&s2).expect("t2").last_accessed_at = 1_000;
    }

    // Adding t3 (40 bytes) brings total to 120 > 100 -> must evict t2 (oldest), keeping t1 and t3.
    write_track("sc~t3", b'C', 40);
    assert!(
        cache.lookup_meta("alice", "sc~t2").is_none(),
        "oldest t2 evicted"
    );
    assert!(
        cache.lookup_meta("alice", "sc~t1").is_some(),
        "recent t1 kept"
    );
    assert!(cache.lookup_meta("alice", "sc~t3").is_some(), "new t3 kept");
    assert!(!audio_path(&tmp.0, &sanitize_cache_key("alice", "sc~t2")).exists());
}
