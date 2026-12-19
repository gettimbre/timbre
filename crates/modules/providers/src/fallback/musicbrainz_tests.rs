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
