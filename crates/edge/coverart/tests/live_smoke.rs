//! Live network smoke test against real public APIs (`iTunes` -> `Deezer` ->
//! MusicBrainz / Cover Art Archive) using 15 real missing-cover tracks sampled
//! across genres from the production Timbre library.
//!
//! Run manually with:
//! `cargo test -p timbre-edge-coverart --test live_smoke -- --ignored --nocapture`

use std::sync::Arc;
use std::time::Instant;
use timbre_edge_coverart::{
    CoverArtResolver, CoverQuery, CoverSource, ResolveOutcome, ResolverConfig,
};
use timbre_kernel::{Ctx, LogFilter, Logger, Registry, ThreadRuntime};

struct SampleTrack {
    genre: &'static str,
    artist: &'static str,
    album: &'static str,
    title: &'static str,
}

const SAMPLES: &[SampleTrack] = &[
    SampleTrack {
        genre: "Rap",
        artist: "$uicideboy$",
        album: "7th or St. Tammany",
        title: "Dead Batteries",
    },
    SampleTrack {
        genre: "Indie",
        artist: "Angus & Julia Stone",
        album: "A Book Like This",
        title: "Mango Tree",
    },
    SampleTrack {
        genre: "Indie",
        artist: "Beach Bunny",
        album: "Honeymoon",
        title: "Promises",
    },
    SampleTrack {
        genre: "Electronic",
        artist: "100 gecs",
        album: "1000 gecs (instrumentals)",
        title: "745 sticky (instrumental)",
    },
    SampleTrack {
        genre: "Electronic",
        artist: "Autechre",
        album: "Amber",
        title: "Foil",
    },
    SampleTrack {
        genre: "Pop",
        artist: "American Authors",
        album: "Best Night of My Life",
        title: "Best Night of My Life",
    },
    SampleTrack {
        genre: "RU Indie",
        artist: "Atlantida Project",
        album: "Бездна",
        title: "Бездна",
    },
    SampleTrack {
        genre: "RU Rap",
        artist: "FACE",
        album: "12",
        title: "ВЫХОДИ",
    },
    SampleTrack {
        genre: "RU Punk-Rap",
        artist: "MILKOVSKYI",
        album: "В моей комнате",
        title: "Фабрика",
    },
    SampleTrack {
        genre: "City Pop",
        artist: "Anri",
        album: "BOOGIE WOOGIE MAINLAND",
        title: "BOOGIE WOOGIE MAINLAND",
    },
    SampleTrack {
        genre: "City Pop (Singles)",
        artist: "Serani Poji",
        album: "Одиночные и синглы",
        title: "Sugar Boo",
    },
    SampleTrack {
        genre: "Other (Singles)",
        artist: "2Pac featuring Eric Williams of BLACKstreet",
        album: "Одиночные и синглы",
        title: "Do for Love",
    },
    SampleTrack {
        genre: "Electronic",
        artist: "Justice",
        album: "Justice",
        title: "Genesis",
    },
    SampleTrack {
        genre: "Jazz Hop",
        artist: "Fat Jon",
        album: "Kreature",
        title: "Kreature",
    },
    SampleTrack {
        genre: "Indie",
        artist: "Black Country, New Road",
        album: "Forever Howlong",
        title: "Besties",
    },
];

#[tokio::test]
#[ignore = "live network smoke test against public cover art APIs"]
async fn live_smoke_15_missing_library_tracks() {
    let kernel = Registry::new().finish(
        Logger::stdout(LogFilter::default()),
        Arc::new(ThreadRuntime::new()),
    );
    let ctx = Ctx::root(&kernel);
    let resolver = CoverArtResolver::new(ResolverConfig::default()).unwrap();

    let mut found_total = 0usize;
    let mut itunes_cnt = 0usize;
    let mut deezer_cnt = 0usize;
    let mut mb_cnt = 0usize;
    let mut missed_cnt = 0usize;
    let mut transient_cnt = 0usize;

    println!(
        "=== LIVE COVER ART SMOKE TEST ({} tracks) ===",
        SAMPLES.len()
    );
    for (idx, sample) in SAMPLES.iter().enumerate() {
        let query = CoverQuery {
            artist: sample.artist.to_owned(),
            album: Some(sample.album.to_owned()),
            title: Some(sample.title.to_owned()),
            mb_release_id: None,
            mb_release_group_id: None,
        };
        let started = Instant::now();
        let outcome = resolver.resolve(&ctx, &query).await;
        let ms = started.elapsed().as_millis();
        match outcome {
            ResolveOutcome::Found(cover) => {
                found_total += 1;
                match cover.source {
                    CoverSource::Itunes => itunes_cnt += 1,
                    CoverSource::Deezer => deezer_cnt += 1,
                    CoverSource::MusicBrainz => mb_cnt += 1,
                }
                println!(
                    "[{:02}] FOUND {:11} | {:18} | {} - {} ({}) | {}x{} ({} B, {} ms)",
                    idx + 1,
                    cover.source.as_str(),
                    sample.genre,
                    sample.artist,
                    sample.album,
                    sample.title,
                    cover.image.width,
                    cover.image.height,
                    cover.image.bytes.len(),
                    ms
                );
            }
            ResolveOutcome::NotFound => {
                missed_cnt += 1;
                println!(
                    "[{:02}] MISS              | {:18} | {} - {} ({}) ({} ms)",
                    idx + 1,
                    sample.genre,
                    sample.artist,
                    sample.album,
                    sample.title,
                    ms
                );
            }
            ResolveOutcome::TransientFailure => {
                transient_cnt += 1;
                println!(
                    "[{:02}] TRANSIENT         | {:18} | {} - {} ({}) ({} ms)",
                    idx + 1,
                    sample.genre,
                    sample.artist,
                    sample.album,
                    sample.title,
                    ms
                );
            }
        }
    }

    let pct = f64::from(u32::try_from(found_total).unwrap_or(0)) * 100.0
        / f64::from(u32::try_from(SAMPLES.len()).unwrap_or(1));
    println!(
        "=== RESULT: BEFORE 0/{} (0.0%) -> AFTER {}/{} ({pct:.1}%) | itunes={} deezer={} musicbrainz={} miss={} transient={} ===",
        SAMPLES.len(),
        found_total,
        SAMPLES.len(),
        itunes_cnt,
        deezer_cnt,
        mb_cnt,
        missed_cnt,
        transient_cnt
    );
    assert!(
        found_total >= 11,
        "expected >= 73% live cover art coverage on real tracks, got {found_total}/{}",
        SAMPLES.len()
    );
}
