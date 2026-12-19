use crate::fallback::matching::{Candidate, TrackFacts, assess};
use timbre_kernel::providers::MatchMethod;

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
fn cross_script_artist_matches_strict_title_and_duration() {
    let source = facts(
        "Boys Come Back To Me",
        Some("Yakushimaru Etsuko"),
        Some(388_000),
    );
    let jp_cand = candidate("Boys Come Back To Me", "やくしまるえつこ", Some(388_000));
    assert_eq!(method(&source, &jp_cand), Some(MatchMethod::Metadata));

    // Dash-separated upload with Japanese artist in title.
    let dash_cand = candidate(
        "やくしまるえつこ - Boys Come Back To Me",
        "Official Topic",
        Some(386_500),
    );
    assert_eq!(method(&source, &dash_cand), Some(MatchMethod::Metadata));

    // Within +/-4s slack is accepted; just outside is rejected.
    assert_eq!(
        method(
            &source,
            &candidate("Boys Come Back To Me", "やくしまるえつこ", Some(392_000))
        ),
        Some(MatchMethod::Metadata)
    );
    assert_eq!(
        method(
            &source,
            &candidate("Boys Come Back To Me", "やくしまるえつこ", Some(392_001))
        ),
        None
    );

    // Reverse direction: Japanese title with Latin vs. Japanese artist.
    let jp_title_src = facts("シンデレラ", Some("Soutaiseiriron"), Some(199_413));
    assert_eq!(
        method(
            &jp_title_src,
            &candidate("シンデレラ", "相対性理論", Some(199_000))
        ),
        Some(MatchMethod::Metadata)
    );
    // Same Japanese title with same Latin artist also matches normally.
    assert_eq!(
        method(
            &jp_title_src,
            &candidate("シンデレラ", "Soutaiseiriron", Some(199_000))
        ),
        Some(MatchMethod::Metadata)
    );
}

#[test]
fn cross_script_artist_rejects_bad_duration_variants_and_generic_titles() {
    let source = facts(
        "Boys Come Back To Me",
        Some("Yakushimaru Etsuko"),
        Some(388_000),
    );
    // Wrong duration (300s vs 388s).
    assert_eq!(
        method(
            &source,
            &candidate("Boys Come Back To Me", "やくしまるえつこ", Some(300_000))
        ),
        None
    );
    // Variants (cover / remix / live / acoustic).
    for variant in [
        "Boys Come Back To Me (Cover)",
        "Boys Come Back To Me (Remix)",
        "Boys Come Back To Me (Live)",
        "Boys Come Back To Me (Acoustic)",
    ] {
        assert_eq!(
            method(
                &source,
                &candidate(variant, "やくしまるえつこ", Some(388_000))
            ),
            None,
            "{variant}"
        );
    }
    // Missing candidate duration.
    assert_eq!(
        method(
            &source,
            &candidate("Boys Come Back To Me", "やくしまるえつこ", None)
        ),
        None
    );
    // Trivial / generic single-word titles.
    for short in ["Home", "Intro", "Go", "Love"] {
        let s = facts(short, Some("Echo Unit"), Some(200_000));
        assert_eq!(
            method(&s, &candidate(short, "エコーユニット", Some(200_000))),
            None,
            "{short}"
        );
    }
    // Two different Latin artists are never matched by cross-script branch.
    assert_eq!(
        method(
            &source,
            &candidate("Boys Come Back To Me", "Other Artist", Some(388_000))
        ),
        None
    );
}
