use super::*;
use timbre_kernel::entity::ArtistCreditRef;

fn mk(id: &str, artist: &str, title: &str, dur_ms: u64, isrc: Option<&str>) -> AutoRadioTrack {
    AutoRadioTrack {
        id: id.to_owned(),
        title: title.to_owned(),
        artists: vec![ArtistCreditRef {
            id: format!("ar-{artist}"),
            name: artist.to_owned(),
            role: Some("main".to_owned()),
        }],
        album_ref: None,
        album_name: None,
        duration_ms: Some(dur_ms),
        isrc: isrc.map(str::to_owned),
        art_id: None,
        explicit: None,
        year: None,
        discovery_source: "yandex".to_owned(),
        resolved_source: None,
    }
}

#[test]
fn deduplicates_by_isrc_and_normalized_metadata_within_5s() {
    let mut filter = SessionFilter::with_seed_title(Some("Seed Song"));
    filter.remember_track(&mk(
        "a~1",
        "Echo Unit",
        "Night Drive",
        200_000,
        Some("US-AAA-26-00001"),
    ));
    let batch = filter.select_batch(
        vec![
            mk(
                "b~1",
                "Other",
                "Different Title",
                200_000,
                Some("USAAA2600001"),
            ),
            mk(
                "b~2",
                "ECHO UNIT",
                "Night Drive (Remastered)",
                204_000,
                None,
            ),
            mk("b~3", "Echo Unit", "Night Drive", 210_000, None),
            mk("b~4", "Nova", "Fresh Track", 185_000, None),
        ],
        10,
    );
    let ids: Vec<&str> = batch.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, ["b~3", "b~4"]);
}

#[test]
fn enforces_artist_spacing_and_window_cap() {
    let mut filter = SessionFilter::with_seed_title(Some("Seed"));
    let candidates = vec![
        mk("t1", "Alpha", "One", 180_000, None),
        mk("t2", "Alpha", "Two", 181_000, None),
        mk("t3", "Beta", "One", 182_000, None),
        mk("t4", "Alpha", "Three", 183_000, None),
        mk("t5", "Gamma", "One", 184_000, None),
        mk("t6", "Alpha", "Four", 185_000, None),
        mk("t7", "Delta", "One", 186_000, None),
    ];
    let batch = filter.select_batch(candidates, 5);
    for pair in batch.windows(2) {
        assert_ne!(pair[0].artists[0].name, pair[1].artists[0].name);
    }
    let alpha_count = batch
        .iter()
        .filter(|t| t.artists[0].name == "Alpha")
        .count();
    assert!(alpha_count <= 2, "batch: {batch:?}");
}

#[test]
fn hygiene_rejects_variants_unless_seed_carries_them() {
    let mut strict = SessionFilter::with_seed_title(Some("Night Drive"));
    let picked = strict.select_batch(
        vec![
            mk("t1", "A", "Other (Sped Up)", 150_000, None),
            mk("t2", "B", "Other (Slowed + Reverb)", 240_000, None),
            mk("t3", "C", "Other - Karaoke", 180_000, None),
            mk("t4", "D", "Other (Live)", 210_000, None),
            mk("t5", "E", "Clean Studio Track", 190_000, None),
        ],
        10,
    );
    assert_eq!(picked.len(), 1);
    assert_eq!(picked[0].id, "t5");

    let mut live_seed = SessionFilter::with_seed_title(Some("Concert Song (Live)"));
    let picked = live_seed.select_batch(vec![mk("t4", "D", "Other (Live)", 210_000, None)], 5);
    assert_eq!(picked.len(), 1);
}

#[test]
fn early_skip_and_dislike_penalize_while_like_and_finish_drift_seed() {
    let mut filter = SessionFilter::with_seed_title(Some("Seed"));
    let tr_a = mk("t1", "SkipMe", "Track 1", 200_000, None);
    let tr_b = mk("t2", "KeepMe", "Track 2", 200_000, None);
    assert!(!filter.record_feedback(AutoRadioEvent::Skip, Some(&tr_a), Some(10_000), None));
    assert!(!filter.record_feedback(AutoRadioEvent::Skip, Some(&tr_a), Some(5_000), None));
    assert!(filter.record_feedback(AutoRadioEvent::Finished, Some(&tr_b), Some(160_000), None));
    assert!(filter.record_feedback(AutoRadioEvent::Like, Some(&tr_b), Some(30_000), None));

    let batch = filter.select_batch(
        vec![
            mk("t3", "SkipMe", "Track 3", 200_000, None),
            mk("t4", "KeepMe", "Track 4", 200_000, None),
        ],
        10,
    );
    let ids: Vec<&str> = batch.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, ["t4"]);
}
