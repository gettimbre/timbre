use super::*;

fn facts(title: &str, artist: Option<&str>, duration_ms: Option<u64>) -> TrackFacts {
    TrackFacts::new(title, artist, duration_ms, None).expect("facts")
}

fn candidate<'a>(title: &'a str, artist: &'a str, duration_ms: Option<u64>) -> Candidate<'a> {
    Candidate {
        title,
        artist,
        duration_ms,
        isrcs: &[],
        preview: false,
    }
}

fn method(source: &TrackFacts, cand: &Candidate<'_>) -> Option<MatchMethod> {
    assess(source, cand).map(|verdict| verdict.method)
}

#[test]
fn an_equal_isrc_wins_over_any_title_difference() {
    let source = TrackFacts::new(
        "Night Drive",
        Some("Echo Unit"),
        Some(214_000),
        Some("us-abc-26-00007"),
    )
    .expect("facts");
    let isrcs = ["USABC2600007".to_owned()];
    let cand = Candidate {
        isrcs: &isrcs,
        ..candidate("Night Drive (Single)", "Someone Else", Some(213_000))
    };
    assert_eq!(method(&source, &cand), Some(MatchMethod::Isrc));
}

#[test]
fn previews_lose_even_with_an_equal_isrc() {
    let source = TrackFacts::new(
        "Night Drive",
        Some("Echo Unit"),
        Some(214_000),
        Some("USABC2600007"),
    )
    .expect("facts");
    let isrcs = ["USABC2600007".to_owned()];
    let flagged = Candidate {
        isrcs: &isrcs,
        preview: true,
        ..candidate("Night Drive", "Echo Unit", Some(214_000))
    };
    let clipped = Candidate {
        isrcs: &isrcs,
        ..candidate("Night Drive", "Echo Unit", Some(30_000))
    };
    assert_eq!(method(&source, &flagged), None);
    assert_eq!(method(&source, &clipped), None);
}

#[test]
fn case_accents_features_and_edition_notes_do_not_matter() {
    let source = facts(
        "Café del Mar (feat. Guest Voice)",
        Some("Echo Unit"),
        Some(200_000),
    );
    for title in [
        "CAFE DEL MAR",
        "Cafe Del Mar [2011 Remaster]",
        "Café del Mar - Remastered 2011",
        "Cafe del Mar ft. Guest Voice",
    ] {
        let cand = candidate(title, "Echo Unit, Guest Voice", Some(201_000));
        assert_eq!(
            method(&source, &cand),
            Some(MatchMethod::Metadata),
            "{title}"
        );
    }
}

#[test]
fn variants_the_source_does_not_carry_are_rejected() {
    let source = facts("Night Drive", Some("Echo Unit"), Some(200_000));
    for title in [
        "Night Drive (Remix)",
        "Night Drive - Karaoke Version",
        "Night Drive (Sped Up)",
        "Night Drive (Live)",
        "Night Drive [Instrumental]",
        "Night Drive (Nightcore)",
    ] {
        let cand = candidate(title, "Echo Unit", Some(200_000));
        assert_eq!(method(&source, &cand), None, "{title}");
    }
    let remix = facts("Night Drive (Remix)", Some("Echo Unit"), Some(200_000));
    let cand = candidate("Night Drive (Remix)", "Echo Unit", Some(200_000));
    assert_eq!(method(&remix, &cand), Some(MatchMethod::Metadata));
}

#[test]
fn durations_must_agree_within_eight_percent_or_five_seconds() {
    let long = facts("Night Drive", Some("Echo Unit"), Some(200_000));
    let short = facts("Night Drive", Some("Echo Unit"), Some(60_000));
    let at = |source: &TrackFacts, ms: u64| {
        method(source, &candidate("Night Drive", "Echo Unit", Some(ms)))
    };
    assert_eq!(at(&long, 216_000), Some(MatchMethod::Metadata));
    assert_eq!(at(&long, 217_000), None);
    assert_eq!(at(&short, 65_000), Some(MatchMethod::Metadata));
    assert_eq!(at(&short, 65_001), None);
    assert_eq!(at(&long, 30_000), None);
}

#[test]
fn the_closer_duration_scores_higher() {
    let source = facts("Night Drive", Some("Echo Unit"), Some(200_000));
    let near = assess(
        &source,
        &candidate("Night Drive", "Echo Unit", Some(200_500)),
    )
    .expect("near");
    let far = assess(
        &source,
        &candidate("Night Drive", "Echo Unit", Some(210_000)),
    )
    .expect("far");
    assert!(near.score > far.score);
}

#[test]
fn a_different_artist_or_title_is_rejected() {
    let source = facts("Night Drive", Some("Echo Unit"), Some(200_000));
    assert_eq!(
        method(
            &source,
            &candidate("Night Drive", "Other Band", Some(200_000))
        ),
        None
    );
    assert_eq!(
        method(
            &source,
            &candidate("Night Drives", "Echo Unit", Some(200_000))
        ),
        None
    );
    assert_eq!(
        method(&source, &candidate("Night", "Echo Unit", Some(200_000))),
        None
    );
}

#[test]
fn without_an_artist_a_duration_is_required() {
    let source = facts("Night Drive", None, None);
    assert_eq!(
        method(
            &source,
            &candidate("Night Drive", "Echo Unit", Some(200_000))
        ),
        None
    );
    let timed = facts("Night Drive", None, Some(200_000));
    assert_eq!(
        method(
            &timed,
            &candidate("Night Drive", "Echo Unit", Some(200_000))
        ),
        Some(MatchMethod::Metadata)
    );
}

#[test]
fn metadata_match_rejects_candidate_without_duration_when_source_is_timed() {
    let timed = facts("Night Drive", Some("Echo Unit"), Some(200_000));
    assert_eq!(
        method(&timed, &candidate("Night Drive", "Echo Unit", None)),
        None
    );

    let with_isrc = TrackFacts::new(
        "Night Drive",
        Some("Echo Unit"),
        Some(200_000),
        Some("USABC2600007"),
    )
    .expect("facts");
    let isrcs = ["USABC2600007".to_owned()];
    let isrc_cand = Candidate {
        isrcs: &isrcs,
        ..candidate("Night Drive", "Echo Unit", None)
    };
    assert_eq!(method(&with_isrc, &isrc_cand), Some(MatchMethod::Isrc));

    let untimed = facts("Night Drive", Some("Echo Unit"), None);
    assert_eq!(
        method(&untimed, &candidate("Night Drive", "Echo Unit", None)),
        Some(MatchMethod::Metadata)
    );
}

#[test]
fn nothing_to_match_on_yields_no_facts() {
    assert_eq!(
        TrackFacts::new("  ", Some("Echo Unit"), Some(1), None),
        None
    );
    assert!(TrackFacts::new("", None, None, Some("USABC2600007")).is_some());
}

#[test]
fn an_artist_dash_title_upload_matches_across_channel_credits_and_scripts() {
    // A video credited to the channel that posted it, and the label upload
    // of the same song spelled in Latin letters.
    let source = facts("Moldanazar - Жауап бар ма?", Some("GAKKU TV"), None);
    let label = candidate(
        "MOLDANAZAR - Zhauap Barma",
        "Yummytop Recording",
        Some(233_581),
    );
    assert_eq!(method(&source, &label), Some(MatchMethod::Metadata));

    let credited = facts("Жауап бар ма?", Some("Молданазар"), Some(233_000));
    assert_eq!(method(&credited, &label), Some(MatchMethod::Metadata));
    let plain = candidate("Zhauap Barma", "Moldanazar", Some(233_581));
    assert_eq!(method(&source, &plain), Some(MatchMethod::Metadata));
}

#[test]
fn a_dash_reading_still_needs_the_same_artist_and_title() {
    let source = facts("Moldanazar - Жауап бар ма?", Some("GAKKU TV"), None);
    for (title, artist) in [
        ("Other Singer - Zhauap Barma", "Yummytop Recording"),
        ("MOLDANAZAR - Zhauap Bar", "Yummytop Recording"),
        ("Zhauap Barma", "Yummytop Recording"),
        ("MOLDANAZAR - Zhauap Barma (Remix)", "Yummytop Recording"),
    ] {
        assert_eq!(
            method(&source, &candidate(title, artist, Some(233_581))),
            None,
            "{title}"
        );
    }
}

#[test]
fn an_upload_that_names_the_artist_in_its_title_matches_the_credited_track() {
    let source = facts("Night Drive", Some("Echo Unit"), Some(200_000));
    let upload = candidate("Echo Unit - Night Drive", "nightdrivefan99", Some(201_000));
    assert_eq!(method(&source, &upload), Some(MatchMethod::Metadata));
}

#[test]
fn the_search_text_skips_the_channel_and_adds_a_latin_spelling() {
    let source = facts("Moldanazar - Жауап бар ма?", Some("GAKKU TV"), None);
    assert_eq!(
        source.queries(),
        vec![
            "moldanazar жауап бар ма".to_owned(),
            "moldanazar zhauap bar ma".to_owned()
        ]
    );
    let latin = facts("Night Drive", Some("Echo Unit"), None);
    assert_eq!(latin.queries(), vec!["echo unit night drive".to_owned()]);
}

#[test]
fn the_search_text_drops_features_and_edition_notes() {
    let source = facts(
        "Café del Mar (feat. Guest) [2011 Remaster]",
        Some("Echo Unit"),
        None,
    );
    assert_eq!(source.query(), "echo unit café del mar");
}

#[test]
fn fallback_queries_append_normalized_isrc_and_assess_still_requires_proof() {
    let source = TrackFacts::new(
        "Cinderella",
        Some("Soutaiseiriron"),
        Some(199_413),
        Some("tc-jpe-16-69885"),
    )
    .expect("facts");
    let texts: Vec<String> = super::super::resolve::fallback_queries(&source)
        .into_iter()
        .map(|q| q.text)
        .collect();
    assert_eq!(
        texts,
        vec![
            "soutaiseiriron cinderella".to_owned(),
            "TCJPE1669885".to_owned()
        ]
    );

    let isrcs = ["TCJPE1669885".to_owned()];
    let jp_with_isrc = Candidate {
        isrcs: &isrcs,
        ..candidate("シンデレラ", "相対性理論", Some(199_000))
    };
    assert_eq!(method(&source, &jp_with_isrc), Some(MatchMethod::Isrc));

    // Catalogs that ignore ISRC in search can return unrelated songs whose
    // duration happens to fall within a few seconds; without matching ISRC or
    // title/artist metadata they must be rejected.
    let unrelated_same_len = candidate("Salt on my lips", "G.D.R.", Some(199_000));
    assert_eq!(method(&source, &unrelated_same_len), None);
}
