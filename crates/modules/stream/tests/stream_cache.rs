//! End-to-end integration tests for `[stream_cache]`: caching complete remote
//! transfers, serving full/Range/HEAD/decision hits from disk after the remote
//! provider goes offline, refusing to cache partial-only transfers, and
//! honoring `[stream_cache] enabled = false`.

#[expect(
    dead_code,
    reason = "each test binary uses a subset of the shared harness"
)]
mod support;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use support::providers::{FAKE_DOWN_CODE, FakeRemoteProviders};
use timbre_edge_byteserve::{ServeOptions, serve_asset};
use timbre_kernel::block_on;
use timbre_kernel::http::{Body, Method};
use timbre_kernel::media::{ClientCapabilities, PlaybackDecision, StreamProbe};
use timbre_kernel::providers::Providers;
use timbre_kernel::testing::json_string_field;

fn serve_and_drain(
    media: &dyn timbre_kernel::media::Media,
    ctx: &timbre_kernel::Ctx,
    track: &str,
    headers: &[(&str, &str)],
) -> timbre_kernel::Fallible<(timbre_kernel::http::Response, Option<Vec<u8>>)> {
    let asset = block_on(media.open(ctx, track))?;
    let mut resp = serve_asset(
        &support::dummy_request(Method::Get, headers),
        asset,
        &ServeOptions::default(),
    );
    let body = match std::mem::replace(&mut resp.body, Body::Empty) {
        Body::Stream(mut stream) => {
            let bytes = support::drain_all(&mut stream)?;
            drop(stream);
            Some(bytes)
        }
        _ => None,
    };
    Ok((resp, body))
}

#[test]
fn cached_remote_track_serves_full_range_head_and_decision_while_provider_is_offline() {
    let payload: Vec<u8> = (0u8..=255).cycle().take(65_536).collect();
    let providers = FakeRemoteProviders::new(payload.clone());
    let cache_dir =
        std::env::temp_dir().join(format!("timbre-stream-cache-it-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&cache_dir);
    let toml = format!(
        "[stream_cache]\nenabled = true\ndir = \"{}\"\nmax_bytes = 1048576\n",
        cache_dir.display()
    );
    let h = support::Harness::try_new_with_providers(
        "remote_cache_hit",
        &toml,
        true,
        Some(Arc::clone(&providers) as Arc<dyn Providers>),
    )
    .unwrap();
    let ctx = h.ctx_as("alice");
    let media = h.media();

    // 1. Range request on cache miss serves from remote but must NOT cache partial bytes.
    let (resp, partial) = serve_and_drain(
        media.as_ref(),
        &ctx,
        "ytm~song1",
        &[("range", "bytes=0-1023")],
    )
    .unwrap();
    assert_eq!(resp.status, 206);
    assert_eq!(partial.unwrap(), &payload[..1024]);
    assert_eq!(providers.open_calls.load(Ordering::Relaxed), 1);

    // 2. Full GET completes cleanly and populates the disk stream cache atomically.
    let (resp, full) = serve_and_drain(media.as_ref(), &ctx, "ytm~song1", &[]).unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(full.unwrap(), payload);
    assert_eq!(providers.open_calls.load(Ordering::Relaxed), 2);

    // 3. Simulate total remote provider outage.
    providers.offline.store(true, Ordering::Relaxed);

    // 4. Decision, HEAD, 206 Range, and full 200 GET all succeed straight from disk.
    let decision =
        block_on(media.decide(&ctx, "ytm~song1", ClientCapabilities::default())).unwrap();
    assert!(matches!(decision, PlaybackDecision::DirectPlay { .. }));

    let StreamProbe::Asset(head_asset) = block_on(media.head_stream(&ctx, "ytm~song1")).unwrap()
    else {
        panic!("expected cached Asset probe");
    };
    let head_resp = serve_asset(
        &support::dummy_request(Method::Head, &[]),
        head_asset,
        &ServeOptions::default(),
    );
    assert_eq!(head_resp.status, 200);
    assert_eq!(
        head_resp.header("content-length"),
        Some(b"65536".as_slice())
    );
    assert_eq!(
        head_resp.header("content-type"),
        Some(b"audio/webm".as_slice())
    );

    let (range_resp, cached_range) = serve_and_drain(
        media.as_ref(),
        &ctx,
        "ytm~song1",
        &[("range", "bytes=500-999")],
    )
    .unwrap();
    assert_eq!(range_resp.status, 206);
    assert_eq!(
        range_resp.header("content-range"),
        Some(b"bytes 500-999/65536".as_slice())
    );
    assert_eq!(cached_range.unwrap(), &payload[500..=999]);

    let (full_resp, cached_full) = serve_and_drain(media.as_ref(), &ctx, "ytm~song1", &[]).unwrap();
    assert_eq!(full_resp.status, 200);
    assert_eq!(cached_full.unwrap(), payload);

    // Provider was never touched again after going offline.
    assert_eq!(providers.open_calls.load(Ordering::Relaxed), 2);
    assert_eq!(providers.probe_calls.load(Ordering::Relaxed), 0);

    h.flush_logs();
    let stored = h.logs.lines_for("stream.cache_stored");
    assert_eq!(stored.len(), 1);
    assert_eq!(
        json_string_field(&stored[0], "resolved_source").as_deref(),
        Some("ytm")
    );
    let served = h.logs.lines_for("stream.audio_served");
    assert!(
        served
            .iter()
            .any(|line| json_string_field(line, "mode").as_deref() == Some("stream_cache"))
    );

    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[test]
fn disabled_stream_cache_does_not_write_or_serve_from_disk() {
    let payload: Vec<u8> = vec![0x5Au8; 16_384];
    let providers = FakeRemoteProviders::new(payload.clone());
    let cache_dir = std::env::temp_dir().join(format!(
        "timbre-stream-cache-disabled-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&cache_dir);
    let toml = format!(
        "[stream_cache]\nenabled = false\ndir = \"{}\"\n",
        cache_dir.display()
    );
    let h = support::Harness::try_new_with_providers(
        "remote_cache_disabled",
        &toml,
        true,
        Some(Arc::clone(&providers) as Arc<dyn Providers>),
    )
    .unwrap();
    let ctx = h.ctx_as("alice");
    let media = h.media();

    let asset = block_on(media.open(&ctx, "ytm~song2")).unwrap();
    let resp = serve_asset(
        &support::dummy_request(Method::Get, &[]),
        asset,
        &ServeOptions::default(),
    );
    let Body::Stream(mut full_stream) = resp.body else {
        panic!("expected full body");
    };
    assert_eq!(support::drain_all(&mut full_stream).unwrap(), payload);
    drop(full_stream);

    assert!(!cache_dir.exists(), "disabled cache must never create dir");

    providers.offline.store(true, Ordering::Relaxed);
    let Err(err) = block_on(media.open(&ctx, "ytm~song2")) else {
        panic!("disabled cache must fail when provider is offline");
    };
    assert_eq!(err.code(), FAKE_DOWN_CODE);
}

#[test]
fn cached_remote_track_is_isolated_per_user_and_rejects_anonymous_requests() {
    let payload: Vec<u8> = vec![0x3Cu8; 32_768];
    let providers = FakeRemoteProviders::new(payload.clone());
    let cache_dir = std::env::temp_dir().join(format!(
        "timbre-stream-cache-isolation-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&cache_dir);
    let toml = format!(
        "[stream_cache]\nenabled = true\ndir = \"{}\"\nmax_bytes = 1048576\n",
        cache_dir.display()
    );
    let h = support::Harness::try_new_with_providers(
        "remote_cache_isolation",
        &toml,
        true,
        Some(Arc::clone(&providers) as Arc<dyn Providers>),
    )
    .unwrap();
    let alice = h.ctx_as("alice");
    let bob = h.ctx_as("bob");
    let anon = h.ctx_anonymous();
    let media = h.media();

    let (resp, full) = serve_and_drain(media.as_ref(), &alice, "ytm~private1", &[]).unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(full.unwrap(), payload);

    providers.offline.store(true, Ordering::Relaxed);

    // Bob misses the cache and hits the offline provider.
    let Err(bob_open) = block_on(media.open(&bob, "ytm~private1")) else {
        panic!("bob must not receive alice's cached stream");
    };
    assert_eq!(bob_open.code(), FAKE_DOWN_CODE);

    let Err(bob_head) = block_on(media.head_stream(&bob, "ytm~private1")) else {
        panic!("bob HEAD must not hit alice's cached stream");
    };
    assert_eq!(bob_head.code(), FAKE_DOWN_CODE);

    let Err(bob_decide) =
        block_on(media.decide(&bob, "ytm~private1", ClientCapabilities::default()))
    else {
        panic!("bob decide must not hit alice's cached stream");
    };
    assert_eq!(bob_decide.code(), FAKE_DOWN_CODE);

    // Anonymous callers get Unauthenticated without touching the cache.
    let Err(anon_open) = block_on(media.open(&anon, "ytm~private1")) else {
        panic!("anonymous open must fail");
    };
    assert_eq!(anon_open.code(), timbre_stream::failures::UNAUTHENTICATED);

    let Err(anon_head) = block_on(media.head_stream(&anon, "ytm~private1")) else {
        panic!("anonymous HEAD must fail");
    };
    assert_eq!(anon_head.code(), timbre_stream::failures::UNAUTHENTICATED);

    let Err(anon_decide) =
        block_on(media.decide(&anon, "ytm~private1", ClientCapabilities::default()))
    else {
        panic!("anonymous decide must fail");
    };
    assert_eq!(anon_decide.code(), timbre_stream::failures::UNAUTHENTICATED);

    // Alice still gets a clean cache hit while offline.
    let (resp, cached) = serve_and_drain(media.as_ref(), &alice, "ytm~private1", &[]).unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(cached.unwrap(), payload);

    let _ = std::fs::remove_dir_all(&cache_dir);
}
