//! Strict duration-bounded candidate matching and recording-variant guards for
//! lyrics resolution across providers, LRCLIB, and `NetEase`.

use crate::normalize::{
    VARIANT_WORDS, clean_phrase, is_generic_album, primary_artist_norm, strip_edition_noise,
    text_similarity,
};
use std::collections::HashSet;

/// Maximum allowed duration delta between the requested track and a candidate
/// lyrics match (2.5 seconds).
pub const MAX_DURATION_DIFF_MS: u64 = 2_500;
/// Tighter duration delta required when bridging Latin and CJK/JP/KR artist
/// spellings on an exact title match.
const CROSS_SCRIPT_DURATION_DIFF_MS: u64 = 1_500;
/// Minimum composite match score required to accept an external candidate.
pub const MIN_MATCH_SCORE: u32 = 65;

/// Metadata candidate compared against a [`crate::LyricsQuery`].
#[derive(Clone, Copy, Debug)]
pub struct CandidateMeta<'a> {
    /// Candidate primary or combined artist string.
    pub artist: &'a str,
    /// Optional additional artist names or aliases (e.g. `NetEase` romanizations).
    pub artist_aliases: &'a [String],
    /// Candidate track title.
    pub title: &'a str,
    /// Candidate album name, when available.
    pub album: Option<&'a str>,
    /// Candidate duration in milliseconds, when known.
    pub duration_ms: Option<u64>,
}

/// Score a candidate track strictly against `(want_artist, want_title,
/// want_album, want_duration_ms)`.
///
/// Returns `None` when duration differs by more than [`MAX_DURATION_DIFF_MS`]
/// (`2.5s`), when recording variants disagree (`Remix`, `Live`, `Instrumental`,
/// `Karaoke`, ...), or when title/artist similarity falls below strict floors.
#[must_use]
pub fn score_track_candidate(
    want_artist: &str,
    want_title: &str,
    want_album: Option<&str>,
    want_duration_ms: Option<u64>,
    cand: CandidateMeta<'_>,
) -> Option<u32> {
    let dur_diff = match (
        want_duration_ms.filter(|&d| d > 0),
        cand.duration_ms.filter(|&d| d > 0),
    ) {
        (Some(w), Some(c)) => {
            let diff = w.abs_diff(c);
            if diff > MAX_DURATION_DIFF_MS {
                return None;
            }
            Some(diff)
        }
        _ => None,
    };

    let want_t_raw = clean_phrase(want_title);
    let cand_t_raw = clean_phrase(cand.title);
    if variant_mismatch(&want_t_raw, &cand_t_raw) {
        return None;
    }

    let want_t_clean = clean_phrase(&strip_edition_noise(want_title));
    let cand_t_clean = clean_phrase(&strip_edition_noise(cand.title));
    let title_score = text_similarity(&want_t_raw, &cand_t_raw)
        .max(text_similarity(&want_t_clean, &cand_t_clean))
        .max(text_similarity(&want_t_clean, &cand_t_raw))
        .max(text_similarity(&want_t_raw, &cand_t_clean));
    if title_score < 65 {
        return None;
    }

    let want_a = primary_artist_norm(want_artist);
    let want_a_full = clean_phrase(want_artist);
    let mut artist_score = best_artist_score(&want_a, &want_a_full, cand.artist);
    for alias in cand.artist_aliases {
        artist_score = artist_score.max(best_artist_score(&want_a, &want_a_full, alias));
    }

    let effective_artist_score = if want_a.is_empty() || is_various_artists(&want_a) {
        if title_score < 88 || dur_diff.is_none() {
            return None;
        }
        75
    } else if artist_score >= 55 {
        artist_score
    } else if cross_script_bridge(&want_a, cand.artist, &want_t_clean, title_score, dur_diff) {
        65
    } else {
        return None;
    };

    let mut total = (effective_artist_score * 40 + title_score * 60) / 100;
    if let Some(diff) = dur_diff {
        let bonus =
            u32::try_from((MAX_DURATION_DIFF_MS - diff) * 25 / MAX_DURATION_DIFF_MS).unwrap_or(0);
        total = total.saturating_add(bonus);
    }
    if !is_generic_album(want_album)
        && let (Some(wa), Some(ca)) = (want_album, cand.album.filter(|a| !a.trim().is_empty()))
    {
        let wa_n = clean_phrase(&strip_edition_noise(wa));
        let ca_n = clean_phrase(&strip_edition_noise(ca));
        if text_similarity(&wa_n, &ca_n) >= 70 {
            total = total.saturating_add(15);
        }
    }

    (total >= MIN_MATCH_SCORE).then_some(total)
}

fn best_artist_score(want_primary: &str, want_full: &str, cand_artist: &str) -> u32 {
    let cand_primary = primary_artist_norm(cand_artist);
    let cand_full = clean_phrase(cand_artist);
    text_similarity(want_primary, &cand_primary)
        .max(text_similarity(want_full, &cand_full))
        .max(text_similarity(want_primary, &cand_full))
}

fn variant_mismatch(want_norm: &str, cand_norm: &str) -> bool {
    let want_vars: HashSet<&str> = want_norm
        .split_whitespace()
        .filter(|w| VARIANT_WORDS.contains(w))
        .collect();
    let cand_vars: HashSet<&str> = cand_norm
        .split_whitespace()
        .filter(|w| VARIANT_WORDS.contains(w))
        .collect();
    want_vars != cand_vars
}

fn cross_script_bridge(
    want_artist_norm: &str,
    cand_artist: &str,
    want_title_clean: &str,
    title_score: u32,
    dur_diff: Option<u64>,
) -> bool {
    let Some(diff) = dur_diff else {
        return false;
    };
    if diff > CROSS_SCRIPT_DURATION_DIFF_MS || title_score < 95 {
        return false;
    }
    let long_enough =
        want_title_clean.chars().count() >= 6 || want_title_clean.split_whitespace().count() >= 2;
    if !long_enough {
        return false;
    }
    let want_cjk = has_cjk_or_kana_or_hangul(want_artist_norm);
    let cand_cjk = has_cjk_or_kana_or_hangul(cand_artist);
    want_cjk != cand_cjk
}

fn has_cjk_or_kana_or_hangul(text: &str) -> bool {
    text.chars().any(|ch| {
        matches!(
            ch as u32,
            0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF
        )
    })
}

fn is_various_artists(norm: &str) -> bool {
    matches!(
        norm,
        "various artists" | "various" | "va" | "soundtrack" | "original soundtrack"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::normalize::normalize_lyrics_key;

    #[test]
    fn enforces_duration_window_and_variant_guards() {
        let exact = score_track_candidate(
            "Mariya Takeuchi",
            "Plastic Love (2014 Remaster)",
            Some("Variety"),
            Some(291_000),
            CandidateMeta {
                artist: "Mariya Takeuchi",
                artist_aliases: &[],
                title: "Plastic Love",
                album: Some("Variety"),
                duration_ms: Some(292_500),
            },
        );
        assert!(exact.is_some_and(|s| s >= 100));

        // 2.6s duration delta must be rejected strictly.
        let too_far = score_track_candidate(
            "Mariya Takeuchi",
            "Plastic Love",
            Some("Variety"),
            Some(291_000),
            CandidateMeta {
                artist: "Mariya Takeuchi",
                artist_aliases: &[],
                title: "Plastic Love",
                album: Some("Variety"),
                duration_ms: Some(293_600),
            },
        );
        assert_eq!(too_far, None);

        // Instrumental / remix mismatch must be rejected.
        let remix = score_track_candidate(
            "Daft Punk",
            "Instant Crush",
            Some("Random Access Memories"),
            Some(338_000),
            CandidateMeta {
                artist: "Daft Punk",
                artist_aliases: &[],
                title: "Instant Crush (Remix)",
                album: Some("Random Access Memories"),
                duration_ms: Some(338_000),
            },
        );
        assert_eq!(remix, None);

        // Studio vs extended duration produce distinct cache keys.
        assert_ne!(
            normalize_lyrics_key("Mariya Takeuchi", "Plastic Love", Some(291_000)),
            normalize_lyrics_key("Mariya Takeuchi", "Plastic Love", Some(477_000))
        );
    }

    #[test]
    fn bridges_romanized_and_kanji_artist_on_exact_title_and_duration() {
        let matched = score_track_candidate(
            "Mariya Takeuchi",
            "Plastic Love",
            Some("Variety"),
            Some(291_000),
            CandidateMeta {
                artist: "竹内まりや",
                artist_aliases: &[],
                title: "Plastic Love",
                album: Some("VARIETY"),
                duration_ms: Some(291_500),
            },
        );
        assert!(matched.is_some());
    }
}
