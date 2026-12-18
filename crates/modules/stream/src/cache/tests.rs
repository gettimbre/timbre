use super::store::{is_safe_stem, sanitize_cache_key};
use super::*;
use std::io::Read as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use timbre_kernel::testing::Shared;
use timbre_kernel::{Format, LogFilter, Logger, Registry, Resources, ThreadRuntime};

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

fn test_ctx() -> Ctx {
    let logger = Logger::new(
        LogFilter::parse("debug").unwrap_or_default(),
        Format::Json,
        Box::new(Shared::default()),
        timbre_kernel::testing::fixed,
    );
    let kernel = Registry::new().finish_with_resources(
        logger,
        Arc::new(ThreadRuntime::new()),
        Resources::new(),
    );
    Ctx::root(&kernel)
}

fn spec(track_id: &str, expected_size: Option<u64>) -> CacheWriteSpec {
    CacheWriteSpec {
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
fn key_sanitization_blocks_path_traversal_and_special_chars() {
    for raw in [
        "../../etc/passwd",
        "ytm~..\\..\\evil",
        "sc~track/with/slashes?token=abc",
        "yandex~track:123\0nul",
    ] {
        let key = sanitize_cache_key(raw);
        assert!(is_safe_stem(&key), "unsafe stem for {raw:?}: {key}");
        assert!(!key.contains('/'));
        assert!(!key.contains('\\'));
        assert!(!key.contains(".."));
    }
    assert_ne!(sanitize_cache_key("ytm~a"), sanitize_cache_key("ytm~b"));
}

#[test]
fn atomic_write_persists_across_restarts_and_rejects_truncated_empty_and_previews() {
    let tmp = TempDir::new("atomic");
    let ctx = test_ctx();
    let cfg = StreamCacheConfig {
        enabled: true,
        dir: tmp.0.clone(),
        max_bytes: 1024 * 1024,
    };
    let cache = StreamCache::new(cfg.clone());

    // 1. Atomic write on complete transfer.
    let payload = b"OpusHead-complete-audio-payload-0123456789";
    let mut w = cache
        .begin_write(&ctx, spec("ytm~good", Some(payload.len() as u64)))
        .expect("begin write");
    w.write_chunk(&payload[..10]);
    // Not visible before completion.
    assert!(cache.lookup_meta("ytm~good").is_none());
    w.write_chunk(&payload[10..]);
    drop(w);

    // Visible immediately after exact completion, and readable across a fresh cache instance.
    let reloaded = StreamCache::new(cfg);
    let (mut file, fs_meta, meta) = reloaded
        .open_cached(&ctx, "ytm~good")
        .expect("cache hit after reload");
    assert_eq!(fs_meta.len(), payload.len() as u64);
    assert_eq!(meta.codec, "opus");
    assert_eq!(meta.content_type, "audio/webm");
    assert_eq!(meta.duration_ms, 180_000);
    assert_eq!(meta.resolved_source, "ytm");
    let mut read_back = Vec::new();
    file.read_to_end(&mut read_back).expect("read cached");
    assert_eq!(read_back, payload);

    // 2. Truncated write (dropped before expected_size) must NOT commit and must clean up temp file.
    let mut trunc = cache
        .begin_write(&ctx, spec("ytm~trunc", Some(100)))
        .expect("begin trunc");
    trunc.write_chunk(b"only-20-bytes-here!!");
    drop(trunc);
    assert!(cache.lookup_meta("ytm~trunc").is_none());

    // 3. Zero-byte timed write must NOT commit.
    let mut empty = cache
        .begin_write(&ctx, spec("ytm~empty", None))
        .expect("begin empty");
    empty.finish_eof();
    assert!(cache.lookup_meta("ytm~empty").is_none());

    // 4. Preview-flagged and short (<15s when track is longer) streams must be rejected.
    let mut preview = spec("ytm~preview", Some(1024));
    preview.is_preview = true;
    assert!(cache.begin_write(&ctx, preview).is_none());

    let mut short_sample = spec("ytm~short_sample", Some(1024));
    short_sample.stream_duration_ms = Some(10_000);
    short_sample.full_duration_ms = Some(210_000);
    assert!(cache.begin_write(&ctx, short_sample).is_none());

    // Genuine short interlude (10s track whose full length is 10s) is allowed.
    let mut short_real = spec("ytm~interlude", Some(16));
    short_real.stream_duration_ms = Some(10_000);
    short_real.full_duration_ms = Some(10_000);
    assert!(cache.begin_write(&ctx, short_real).is_some());

    // Verify no leftover `.tmp-*` files remain on disk.
    let leftovers: Vec<_> = fs::read_dir(&tmp.0)
        .expect("read dir")
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "leftover tmp files: {leftovers:?}");
}

#[test]
fn lru_eviction_enforces_max_bytes_and_preserves_recently_accessed_tracks() {
    let tmp = TempDir::new("lru");
    let ctx = test_ctx();
    let cache = StreamCache::new(StreamCacheConfig {
        enabled: true,
        dir: tmp.0.clone(),
        max_bytes: 100,
    });

    let write_track = |id: &str, byte: u8, len: usize| {
        let data = vec![byte; len];
        let mut w = cache
            .begin_write(&ctx, spec(id, Some(len as u64)))
            .expect("begin");
        w.write_chunk(&data);
    };

    write_track("sc~t1", b'A', 40);
    write_track("sc~t2", b'B', 40);
    // Bump t1's last_accessed_at so t2 becomes the oldest entry.
    {
        let mut guard = cache.index.lock().expect("lock");
        let s1 = sanitize_cache_key("sc~t1");
        let s2 = sanitize_cache_key("sc~t2");
        guard.entries.get_mut(&s1).expect("t1").last_accessed_at = 2_000;
        guard.entries.get_mut(&s2).expect("t2").last_accessed_at = 1_000;
    }

    // Adding t3 (40 bytes) brings total to 120 > 100 -> must evict t2 (oldest), keeping t1 and t3.
    write_track("sc~t3", b'C', 40);
    assert!(cache.lookup_meta("sc~t2").is_none(), "oldest t2 evicted");
    assert!(cache.lookup_meta("sc~t1").is_some(), "recent t1 kept");
    assert!(cache.lookup_meta("sc~t3").is_some(), "new t3 kept");
    assert!(!audio_path(&tmp.0, &sanitize_cache_key("sc~t2")).exists());
}
