//! Unit tests for MusicBrainz ISRC parsing and cross-script matching without
//! live network calls.

use super::*;
use crate::fallback::matching::{Candidate, TrackFacts, assess};
use timbre_kernel::providers::MatchMethod;

const SOUTAISEIRIRON_MB_JSON: &str = r#"{
  "isrc": "TCJPE1669885",
  "recordings": [
    {
      "id": "00000000-0000-0000-0000-000000000001",
      "title": "\u30b7\u30f3\u30c7\u30ec\u30e9",
      "length": 199413,
      "artist-credit": [
        {
          "name": "相対性理論",
          "joinphrase": "",
          "artist": { "name": "相対性理論" }
        }
      ]
    },
    {
      "id": "00000000-0000-0000-0000-000000000002",
      "title": "シンデレラ",
      "artist-credit": [
        {
          "joinphrase": "",
          "artist": { "name": "相対性理論" }
        }
      ]
    },
    {
      "id": "00000000-0000-0000-0000-000000000003",
      "title": "シンデレラ (Remix)",
      "artist-credit": [
        {
          "name": "相対性理論",
          "joinphrase": "",
          "artist": { "name": "相対性理論" }
        }
      ]
    },
    {
      "id": "00000000-0000-0000-0000-000000000004",
      "title": "Cinderella",
      "artist-credit": [
        {
          "name": "Soutaiseiriron",
          "joinphrase": "",
          "artist": { "name": "Soutaiseiriron" }
        }
      ]
    }
  ]
}"#;

#[test]
fn parses_musicbrainz_isrc_response_with_unicode_escapes_and_deduplicates() {
    let credits = parse_isrc_recordings(SOUTAISEIRIRON_MB_JSON.as_bytes());
    assert_eq!(
        credits,
        vec![
            MbCredit {
                artist: "相対性理論".to_owned(),
                title: "シンデレラ".to_owned(),
            },
            MbCredit {
                artist: "相対性理論".to_owned(),
                title: "シンデレラ (Remix)".to_owned(),
            },
            MbCredit {
                artist: "Soutaiseiriron".to_owned(),
                title: "Cinderella".to_owned(),
            },
        ]
    );
}

#[test]
fn joins_multi_artist_credits_and_rejects_malformed_json() {
    let body = br#"{
      "recordings": [{
        "title": "Night Drive",
        "artist-credit": [
          {"name": "Alpha", "joinphrase": " & ", "artist": {"name": "Alpha"}},
          {"artist": {"name": "Beta"}}
        ]
      }]
    }"#;
    assert_eq!(
        parse_isrc_recordings(body),
        vec![MbCredit {
            artist: "Alpha & Beta".to_owned(),
            title: "Night Drive".to_owned(),
        }]
    );
    assert_eq!(parse_isrc_recordings(b"{broken"), []);
}

#[test]
fn cross_script_match_accepts_exact_cjk_track_and_rejects_variants_or_bad_duration() {
    let source = TrackFacts::new(
        "Cinderella",
        Some("Soutaiseiriron"),
        Some(199_413),
        Some("TCJPE1669885"),
    )
    .expect("facts");
    let credits = parse_isrc_recordings(SOUTAISEIRIRON_MB_JSON.as_bytes());
    let alts = alternate_facts(&source, &credits);

    // Identical Latin credit and Remix credit are both filtered out.
    assert_eq!(alts.len(), 1);
    let jp = &alts[0];
    assert_eq!(jp.title, "シンデレラ");
    assert_eq!(jp.artist.as_deref(), Some("相対性理論"));
    assert_eq!(jp.duration_ms, Some(199_413));
    assert_eq!(jp.isrc.as_deref(), Some("TCJPE1669885"));
    assert_eq!(jp.queries(), vec!["相対性理論 シンデレラ".to_owned()]);

    let cand = |title, artist, duration_ms| Candidate {
        title,
        artist,
        duration_ms,
        isrcs: &[],
        preview: false,
    };

    assert_eq!(
        assess(jp, &cand("シンデレラ", "相対性理論", Some(199_000))).map(|v| v.method),
        Some(MatchMethod::Metadata)
    );
    assert_eq!(
        assess(jp, &cand("シンデレラ (Remix)", "相対性理論", Some(199_000))),
        None
    );
    assert_eq!(
        assess(jp, &cand("シンデレラ (Cover)", "相対性理論", Some(199_000))),
        None
    );
    assert_eq!(
        assess(jp, &cand("シンデレラ", "相対性理論", Some(260_000))),
        None
    );
    assert_eq!(
        assess(jp, &cand("シンデレラ", "別のバンド", Some(199_000))),
        None
    );
    // SoundCloud/YouTube uploads without a dash often place `Artist Title` in
    // the title and credit the uploader channel as the artist.
    assert_eq!(
        assess(jp, &cand("相対性理論 シンデレラ", "dedess", Some(198_443))).map(|v| v.method),
        Some(MatchMethod::Metadata)
    );
    assert_eq!(
        assess(
            jp,
            &cand(
                "相対性理論 - シンデレラ (Matitann FutureFunk Bootleg)",
                "相対性理論",
                Some(194_273)
            )
        ),
        None
    );
    assert_eq!(
        assess(
            jp,
            &cand(
                "相対性理論 - シンデレラ（tsuppi House Edit）",
                "tsupi",
                Some(272_951)
            )
        ),
        None
    );
}

#[test]
fn parses_deezer_isrc_response_and_rejects_errors() {
    let ok = br#"{
      "id": 123456,
      "title": "Boys Come Back To Me",
      "duration": 388,
      "artist": { "id": 789, "name": "\u3084\u304f\u3057\u307e\u308b\u3048\u3064\u3053" }
    }"#;
    assert_eq!(
        crate::fallback::deezer::parse_isrc_track(ok),
        vec![MbCredit {
            artist: "やくしまるえつこ".to_owned(),
            title: "Boys Come Back To Me".to_owned(),
        }]
    );
    let err = br#"{"error":{"type":"DataException","message":"no data","code":800}}"#;
    assert_eq!(crate::fallback::deezer::parse_isrc_track(err), []);
    assert_eq!(crate::fallback::deezer::parse_isrc_track(b"{bad"), []);
}

#[test]
fn single_flight_coalesces_concurrent_isrc_lookups() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use timbre_edge_runtime::TokioRuntime;
    use timbre_kernel::{LogFilter, Logger, Registry, Runtime};

    static TEST_PACER: AsyncPacer = AsyncPacer::new();

    TokioRuntime::block_on(async {
        let runtime = TokioRuntime::current();
        let kernel = Registry::new().finish(
            Logger::stdout(LogFilter::default()),
            runtime as Arc<dyn Runtime>,
        );
        let ctx = Ctx::root(&kernel);
        let cache = MusicBrainzCache::default();

        let mb_calls = Arc::new(AtomicUsize::new(0));
        let dz_calls = Arc::new(AtomicUsize::new(0));
        let c1 = Arc::clone(&mb_calls);
        let d1 = Arc::clone(&dz_calls);
        let f1 = cache.lookup_with(
            &ctx,
            "JPM571000015",
            &TEST_PACER,
            Duration::from_millis(5),
            Duration::from_millis(5),
            move |ctx, _| {
                let c = Arc::clone(&c1);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    ctx.sleep(Duration::from_millis(30)).await;
                    (
                        vec![MbCredit {
                            artist: "やくしまるえつこ".to_owned(),
                            title: "Boys Come Back To Me".to_owned(),
                        }],
                        200,
                    )
                }
            },
            move |_, _| {
                let d = Arc::clone(&d1);
                async move {
                    d.fetch_add(1, Ordering::SeqCst);
                    (Vec::new(), 404)
                }
            },
        );
        let c2 = Arc::clone(&mb_calls);
        let d2 = Arc::clone(&dz_calls);
        let f2 = cache.lookup_with(
            &ctx,
            "JPM571000015",
            &TEST_PACER,
            Duration::from_millis(5),
            Duration::from_millis(5),
            move |_, _| {
                let c = Arc::clone(&c2);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    (Vec::new(), 503)
                }
            },
            move |_, _| {
                let d = Arc::clone(&d2);
                async move {
                    d.fetch_add(1, Ordering::SeqCst);
                    (Vec::new(), 404)
                }
            },
        );
        let (r1, r2) = (f1.await, f2.await);
        assert_eq!(r1.len(), 1);
        assert_eq!(r1, r2);
        assert_eq!(mb_calls.load(Ordering::SeqCst), 1);
        assert_eq!(dz_calls.load(Ordering::SeqCst), 0);
    })
    .expect("tokio");
}

#[test]
fn status_503_retries_once_uses_deezer_fallback_and_skips_empty_cache() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use timbre_edge_runtime::TokioRuntime;
    use timbre_kernel::{LogFilter, Logger, Registry, Runtime};

    static TEST_PACER: AsyncPacer = AsyncPacer::new();

    TokioRuntime::block_on(async {
        let runtime = TokioRuntime::current();
        let kernel = Registry::new().finish(
            Logger::stdout(LogFilter::default()),
            runtime as Arc<dyn Runtime>,
        );
        let ctx = Ctx::root(&kernel);
        let cache = MusicBrainzCache::default();

        // Repeated 503 retries once, calls Deezer fallback, and does not cache empty 503.
        let retry_calls = Arc::new(AtomicUsize::new(0));
        let dz_fallback_calls = Arc::new(AtomicUsize::new(0));
        for _ in 0..2 {
            let rc = Arc::clone(&retry_calls);
            let dc = Arc::clone(&dz_fallback_calls);
            let out = cache
                .lookup_with(
                    &ctx,
                    "USABC2600099",
                    &TEST_PACER,
                    Duration::from_millis(5),
                    Duration::from_millis(5),
                    move |_, _| {
                        let rc = Arc::clone(&rc);
                        async move {
                            rc.fetch_add(1, Ordering::SeqCst);
                            (Vec::new(), 503)
                        }
                    },
                    move |_, _| {
                        let dc = Arc::clone(&dc);
                        async move {
                            dc.fetch_add(1, Ordering::SeqCst);
                            (Vec::new(), 404)
                        }
                    },
                )
                .await;
            assert_eq!(out, []);
        }
        // Two uncached lookups * (1 initial + 1 retry) = 4 MB calls, 2 Deezer calls.
        assert_eq!(retry_calls.load(Ordering::SeqCst), 4);
        assert_eq!(dz_fallback_calls.load(Ordering::SeqCst), 2);

        // When MB returns 503 and Deezer succeeds, Deezer credit is returned and cached.
        let dz_hit_calls = Arc::new(AtomicUsize::new(0));
        for _ in 0..2 {
            let dc = Arc::clone(&dz_hit_calls);
            let out = cache
                .lookup_with(
                    &ctx,
                    "TCJPE1669885",
                    &TEST_PACER,
                    Duration::from_millis(5),
                    Duration::from_millis(5),
                    |_, _| async { (Vec::new(), 503) },
                    move |_, _| {
                        let dc = Arc::clone(&dc);
                        async move {
                            dc.fetch_add(1, Ordering::SeqCst);
                            (
                                vec![MbCredit {
                                    artist: "相対性理論".to_owned(),
                                    title: "シンデレラ".to_owned(),
                                }],
                                200,
                            )
                        }
                    },
                )
                .await;
            assert_eq!(out.len(), 1);
            assert_eq!(out[0].artist, "相対性理論");
        }
        assert_eq!(dz_hit_calls.load(Ordering::SeqCst), 1);
    })
    .expect("tokio");
}
