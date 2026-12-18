//! Live network smoke test against LRCLIB (`https://lrclib.net`) on 5 real
//! tracks across genres (electronic, indie, city pop, rock, hip-hop).
//!
//! Run manually with:
//! `cargo test -p timbre-edge-lyrics --test live_smoke -- --ignored --nocapture`

use std::sync::Arc;
use timbre_edge_lyrics::{LyricsQuery, LyricsResolver, ResolveOutcome, ResolverConfig};
use timbre_kernel::{Ctx, LogFilter, Logger, Registry, ThreadRuntime};

struct SampleTrack {
    artist: &'static str,
    title: &'static str,
    album: &'static str,
    duration_ms: u64,
}

const SAMPLES: &[SampleTrack] = &[
    SampleTrack {
        artist: "Daft Punk",
        title: "Instant Crush",
        album: "Random Access Memories",
        duration_ms: 337_560,
    },
    SampleTrack {
        artist: "Radiohead",
        title: "Creep",
        album: "Pablo Honey",
        duration_ms: 238_640,
    },
    SampleTrack {
        artist: "Tame Impala",
        title: "The Less I Know The Better",
        album: "Currents",
        duration_ms: 216_320,
    },
    SampleTrack {
        artist: "Billie Eilish",
        title: "bad guy",
        album: "WHEN WE ALL FALL ASLEEP, WHERE DO WE GO?",
        duration_ms: 194_088,
    },
    SampleTrack {
        artist: "Queen",
        title: "Bohemian Rhapsody",
        album: "A Night at the Opera",
        duration_ms: 354_320,
    },
];

#[tokio::test]
#[ignore = "live network smoke test against LRCLIB"]
async fn live_smoke_lrclib_five_real_tracks() {
    let kernel = Registry::new().finish(
        Logger::stdout(LogFilter::default()),
        Arc::new(ThreadRuntime::new()),
    );
    let ctx = Ctx::root(&kernel);

    let cfg = ResolverConfig {
        netease_enabled: false,
        ..ResolverConfig::default()
    };
    let resolver = LyricsResolver::new(cfg).expect("resolver init");

    let mut synced_hits = 0_usize;
    for sample in SAMPLES {
        let outcome = resolver
            .resolve(
                &ctx,
                &LyricsQuery {
                    artist: sample.artist.to_owned(),
                    title: sample.title.to_owned(),
                    album: Some(sample.album.to_owned()),
                    duration_ms: Some(sample.duration_ms),
                },
            )
            .await;
        match outcome {
            ResolveOutcome::Found { resolved, .. } => {
                assert!(
                    resolved.lyrics.synced,
                    "expected synced lyrics for {} - {}",
                    sample.artist, sample.title
                );
                assert!(
                    resolved.lyrics.lines.len() >= 10,
                    "unexpectedly few lines for {} - {}: {}",
                    sample.artist,
                    sample.title,
                    resolved.lyrics.lines.len()
                );
                synced_hits += 1;
            }
            other => panic!(
                "failed to resolve synced lyrics for {} - {}: {other:?}",
                sample.artist, sample.title
            ),
        }
    }
    assert_eq!(synced_hits, SAMPLES.len());
}
