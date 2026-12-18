//! End-to-end tests for synced-first lyrics enrichment:
//! - Priority 1 local synced `.lrc` returns immediately with zero network
//! - Synced-over-plain upgrade (local plain USLT -> LRCLIB synced)
//! - Cross-provider priority (`apple` -> `yandex` -> `tidal` -> `ytm`) with
//!   0ms open-circuit provider skipping
//! - Persistent SQLite cache reuse (`library_enriched_lyrics`)
//! - Negative TTL cache AND non-poisoning on transient 503 errors
//! - Single-flight deduplication of concurrent lookups for one track

#[expect(
    dead_code,
    reason = "each test binary uses a subset of the shared fixture"
)]
mod support;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use support::Fixture;
use support::lyrics_http::{StubLyricsHttp, build_ctx};
use support::lyrics_providers::{FakeLyricsProviders, synced_fixture};
use timbre_kernel::block_on;
use timbre_kernel::entity::{EntityKind, EntityRef};
use timbre_kernel::identity::UserName;
use timbre_kernel::lyrics::LyricsEnricher;

fn populate(fixture: &Fixture) {
    fixture.flac(
        "local_synced/01.flac",
        &[("ARTIST", "Local Band"), ("TITLE", "Already Synced")],
    );
    fixture.write(
        "local_synced/01.lrc",
        b"[00:00.10]Local line 1\n[00:00.40]Local line 2\n[00:00.70]Local line 3\n",
    );
    fixture.flac(
        "plain_upgrade/01.flac",
        &[
            ("ARTIST", "Sync Artist"),
            ("TITLE", "Upgrade Me"),
            (
                "LYRICS",
                "Embedded plain 1\nEmbedded plain 2\nEmbedded plain 3",
            ),
        ],
    );
    fixture.flac(
        "plain_fallback/01.flac",
        &[
            ("ARTIST", "Obscure Artist"),
            ("TITLE", "Only Local Plain"),
            ("LYRICS", "Keep me 1\nKeep me 2\nKeep me 3"),
        ],
    );
    fixture.flac(
        "flaky/01.flac",
        &[("ARTIST", "Retry Band"), ("TITLE", "Flaky Song")],
    );
    fixture.flac(
        "flight/01.flac",
        &[("ARTIST", "Parallel Band"), ("TITLE", "Flight Song")],
    );
    fixture.flac(
        "missing/01.flac",
        &[("ARTIST", "No Such Band"), ("TITLE", "Totally Absent")],
    );
    fixture.scan(false);
}

#[test]
fn synced_first_upgrade_cache_negative_ttl_non_poisoning_and_single_flight() {
    let fixture = Fixture::new(&["music"]);
    populate(&fixture);

    let local_synced = fixture.track("Already Synced");
    let plain_upgrade = fixture.track("Upgrade Me");
    let plain_fallback = fixture.track("Only Local Plain");
    let flaky = fixture.track("Flaky Song");
    let flight = fixture.track("Flight Song");
    let missing = fixture.track("Totally Absent");
    let dur_secs = plain_upgrade.duration.as_secs_f64();

    let stub = StubLyricsHttp::start(dur_secs);
    let ctx = build_ctx(&fixture, stub.port, None);
    let enricher = ctx.ports().get::<dyn LyricsEnricher>().unwrap();

    // 1. Priority 1 local synced sidecar returns immediately with zero network traffic.
    let res = block_on(enricher.resolve_local(&ctx, None, &local_synced.id)).unwrap();
    assert_eq!(res.len(), 1);
    assert!(res[0].synced);
    assert_eq!(&*res[0].lines[0].text, "Local line 1");
    assert_eq!(stub.hits.load(Ordering::SeqCst), 0);

    // 2. Synced-over-plain upgrade: local plain upgrades to LRCLIB synced, and second call hits SQLite cache.
    let upgraded = block_on(enricher.resolve_local(&ctx, None, &plain_upgrade.id)).unwrap();
    assert_eq!(upgraded.len(), 1);
    assert!(upgraded[0].synced);
    assert_eq!(&*upgraded[0].lines[0].text, "Synced line 1");
    let hits_after_upgrade = stub.hits.load(Ordering::SeqCst);
    assert!(hits_after_upgrade >= 1);

    let cached = block_on(enricher.resolve_local(&ctx, None, &plain_upgrade.id)).unwrap();
    assert!(cached[0].synced);
    assert_eq!(&*cached[0].lines[0].text, "Synced line 1");
    assert_eq!(
        stub.hits.load(Ordering::SeqCst),
        hits_after_upgrade,
        "SQLite cache must serve synced lyrics with zero network hits"
    );

    // 3. When network misses cleanly, local plain fallback is preserved and negative-cached.
    let kept = block_on(enricher.resolve_local(&ctx, None, &plain_fallback.id)).unwrap();
    assert_eq!(kept.len(), 1);
    assert!(!kept[0].synced);
    assert_eq!(&*kept[0].lines[0].text, "Keep me 1");
    let hits_after_plain_miss = stub.hits.load(Ordering::SeqCst);
    let kept_again = block_on(enricher.resolve_local(&ctx, None, &plain_fallback.id)).unwrap();
    assert_eq!(&*kept_again[0].lines[0].text, "Keep me 1");
    assert_eq!(stub.hits.load(Ordering::SeqCst), hits_after_plain_miss);

    // 4. Clean 404/empty miss enters negative cache and blocks repeated upstream traffic.
    assert_eq!(
        block_on(enricher.resolve_local(&ctx, None, &missing.id)).unwrap(),
        Vec::new()
    );
    let hits_after_neg = stub.hits.load(Ordering::SeqCst);
    assert_eq!(
        block_on(enricher.resolve_local(&ctx, None, &missing.id)).unwrap(),
        Vec::new()
    );
    assert_eq!(
        stub.hits.load(Ordering::SeqCst),
        hits_after_neg,
        "negative TTL cache must block repeated lookups after clean miss"
    );

    // 5. Transient 503 MUST NOT poison negative cache: once upstream recovers, lyrics resolve.
    stub.transient_503.store(true, Ordering::SeqCst);
    assert_eq!(
        block_on(enricher.resolve_local(&ctx, None, &flaky.id)).unwrap(),
        Vec::new()
    );
    stub.transient_503.store(false, Ordering::SeqCst);
    let recovered = block_on(enricher.resolve_local(&ctx, None, &flaky.id)).unwrap();
    assert_eq!(recovered.len(), 1);
    assert!(recovered[0].synced);
    assert_eq!(&*recovered[0].lines[0].text, "Recovered line 1");

    // 6. Single-flight deduplication: 6 concurrent requests trigger exactly 1 upstream fetch.
    stub.delay_ms.store(120, Ordering::SeqCst);
    let hits_before_flight = stub.hits.load(Ordering::SeqCst);
    let mut handles = Vec::new();
    for _ in 0..6 {
        let e = Arc::clone(&enricher);
        let c = ctx.clone();
        let tid = flight.id.clone();
        handles.push(std::thread::spawn(move || {
            block_on(e.resolve_local(&c, None, &tid)).unwrap()
        }));
    }
    for h in handles {
        let got = h.join().unwrap();
        assert!(got[0].synced);
        assert_eq!(&*got[0].lines[0].text, "Flight 1");
    }
    assert_eq!(
        stub.hits.load(Ordering::SeqCst) - hits_before_flight,
        1,
        "single-flight must coalesce 6 parallel requests into 1 upstream call"
    );
}

#[test]
fn cross_provider_skips_open_circuit_and_follows_priority_order() {
    let fixture = Fixture::new(&["music"]);
    fixture.flac(
        "cross/01.flac",
        &[("ARTIST", "City Pop Star"), ("TITLE", "Night Drive")],
    );
    fixture.scan(false);
    let local_track = fixture.track("Night Drive");
    let dur_ms = u64::try_from(local_track.duration.as_millis()).unwrap();

    let providers = Arc::new(FakeLyricsProviders::default());
    // `apple` has an open circuit (retry_after_secs = 300) and MUST be skipped in 0ms.
    // `yandex` is ready/healthy and ranks ahead of `ytm`.
    *providers.statuses.lock().unwrap() = vec![
        FakeLyricsProviders::status_entry("ytm", false, true),
        FakeLyricsProviders::status_entry("apple", true, true),
        FakeLyricsProviders::status_entry("yandex", false, true),
        FakeLyricsProviders::status_entry("soundcloud", false, false),
    ];

    let yandex_item =
        FakeLyricsProviders::track_item("yandex", "ym-42", "City Pop Star", "Night Drive", dur_ms);
    let yandex_ref = yandex_item.entity_ref.clone();
    providers
        .search_results
        .lock()
        .unwrap()
        .insert("yandex".to_owned(), vec![yandex_item]);
    providers
        .lyrics_map
        .lock()
        .unwrap()
        .insert(yandex_ref, vec![synced_fixture("Yandex")]);

    let sc_item = FakeLyricsProviders::track_item(
        "soundcloud",
        "sc-99",
        "City Pop Star",
        "Night Drive",
        dur_ms,
    );
    let sc_ref = sc_item.entity_ref.clone();
    providers
        .snapshots
        .lock()
        .unwrap()
        .insert(sc_ref.clone(), sc_item);

    let stub = StubLyricsHttp::start(local_track.duration.as_secs_f64());
    let ctx = build_ctx(&fixture, stub.port, Some(Arc::clone(&providers)));
    let enricher = ctx.ports().get::<dyn LyricsEnricher>().unwrap();
    let alice = UserName::normalize("alice").unwrap();

    // Remote SoundCloud track (no Capability::Lyrics) skips open-circuit `apple`,
    // hits `yandex` first, stops before `ytm`, and never touches LRCLIB/NetEase.
    let remote = block_on(enricher.resolve_remote(&ctx, &alice, sc_ref)).unwrap();
    assert_eq!(remote.len(), 1);
    assert!(remote[0].synced);
    assert_eq!(&*remote[0].lines[0].text, "Yandex line 1");
    assert_eq!(
        *providers.search_calls.lock().unwrap(),
        vec!["yandex".to_owned()],
        "open-circuit apple must be skipped and ytm must not be called after yandex hits"
    );
    assert_eq!(stub.hits.load(Ordering::SeqCst), 0);

    // Local track with the same normalized song metadata immediately reuses the
    // cached Yandex synced lyrics from SQLite with zero provider or HTTP hits.
    let local = block_on(enricher.resolve_local(&ctx, Some(&alice), &local_track.id)).unwrap();
    assert!(local[0].synced);
    assert_eq!(&*local[0].lines[0].text, "Yandex line 1");
    assert_eq!(providers.search_calls.lock().unwrap().len(), 1);
    assert_eq!(stub.hits.load(Ordering::SeqCst), 0);

    // Unknown provider ref without metadata returns an empty result.
    let unknown_ref = EntityRef::parse_wire(EntityKind::Track, "ghost~missing").unwrap();
    assert_eq!(
        block_on(enricher.resolve_remote(&ctx, &alice, unknown_ref)).unwrap(),
        Vec::new()
    );
}
