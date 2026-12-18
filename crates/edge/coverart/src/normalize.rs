//! Query normalization, deduplication keys, generic-album detection, and
//! strict candidate similarity scoring.

use std::collections::HashSet;
use timbre_edge_text::fold;

/// Album names that act as generic buckets rather than real releases, so
/// tracks inside them must be deduplicated and searched by `(artist, title)`.
const GENERIC_ALBUMS: &[&str] = &[
    "",
    "unknown",
    "unknown album",
    "singles",
    "single",
    "misc",
    "miscellaneous",
    "various",
    "other",
    "none",
    "non album tracks",
    "non-album tracks",
    "loose tracks",
    "tracks",
    "audio",
    "music",
    "downloads",
    "одиночные и синглы",
    "синглы",
    "без альбома",
    "неизвестный альбом",
    "разное",
];

/// Bracketed or parenthesized edition words stripped when building cleaner
/// search terms and comparing release titles.
const EDITION_KEYWORDS: &[&str] = &[
    "deluxe",
    "remaster",
    "remastered",
    "edition",
    "version",
    "expanded",
    "anniversary",
    "explicit",
    "clean",
    "bonus",
    "special",
    "complete",
    "super",
    "collector",
    "collectors",
    "standard",
    "digital",
    "mono",
    "stereo",
    "ep",
    "lp",
    "single",
    "ost",
    "soundtrack",
    "instrumental",
    "instrumentals",
    "feat",
    "ft",
    "featuring",
    "with",
    "prod",
];

/// Return `true` when `album` is absent or a generic bucket name (such as
/// `"Unknown Album"`, `"Singles"`, or localized single-bucket labels).
#[must_use]
pub fn is_generic_album(album: Option<&str>) -> bool {
    let Some(raw) = album else {
        return true;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return true;
    }
    let normalized = clean_phrase(trimmed);
    GENERIC_ALBUMS
        .iter()
        .any(|&generic| clean_phrase(generic) == normalized)
}

/// Build the canonical deduplication key for a cover art lookup.
///
/// Real albums share one key (`album:<artist>\0<album>`) across all tracks;
/// generic-bucket or albumless tracks key individually by
/// (`track:<artist>\0<title>`). Returns `None` when there is not enough
/// metadata to form a meaningful query.
#[must_use]
pub fn normalize_lookup_key(
    artist: &str,
    album: Option<&str>,
    title: Option<&str>,
) -> Option<String> {
    let artist_norm = primary_artist_norm(artist);
    if !is_generic_album(album) {
        let album_norm = clean_phrase(album.unwrap_or_default());
        if !album_norm.is_empty() && (!artist_norm.is_empty() || album_norm.len() >= 4) {
            return Some(format!("album:{artist_norm}\0{album_norm}"));
        }
    }
    let title_norm = clean_phrase(title.unwrap_or_default());
    if !title_norm.is_empty() && !artist_norm.is_empty() {
        return Some(format!("track:{artist_norm}\0{title_norm}"));
    }
    None
}

/// Punctuation characters that split words before per-token Unicode folding.
const TOKEN_SEPS: &str = "-/:;,()[]{}+&|_!?\"\\\u{2013}\u{2014}.";

/// Normalize free-form metadata text into Unicode-folded, punctuation-free
/// tokens separated by single spaces.
#[must_use]
pub fn clean_phrase(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for part in text.split(|ch: char| ch.is_whitespace() || TOKEN_SEPS.contains(ch)) {
        let token = fold(part);
        if !token.is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(&token);
        }
    }
    out
}

/// Strip trailing featured-artist clauses (`feat.`, `ft.`, `featuring`) from
/// an artist string for search and primary-artist comparison.
#[must_use]
pub fn primary_artist(artist: &str) -> String {
    let trimmed = artist.trim();
    let lower = trimmed.to_ascii_lowercase();
    for marker in [
        " feat. ",
        " feat ",
        " ft. ",
        " ft ",
        " featuring ",
        " (feat.",
        " [feat.",
    ] {
        if let Some(pos) = lower.find(marker)
            && let Some(head) = trimmed.get(..pos)
        {
            let head = head.trim();
            if !head.is_empty() {
                return head.to_owned();
            }
        }
    }
    trimmed.to_owned()
}

/// Normalized primary artist string.
#[must_use]
pub fn primary_artist_norm(artist: &str) -> String {
    clean_phrase(&primary_artist(artist))
}

/// Strip parenthesized or bracketed edition noise (such as `(2021 Remaster)` or
/// `(Deluxe Edition)`) from a release or track title when a clean core remains.
#[must_use]
pub fn strip_edition_noise(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '(' || ch == '[' {
            let close = if ch == '(' { ')' } else { ']' };
            let mut inner = String::new();
            let mut closed = false;
            for next in chars.by_ref() {
                if next == close {
                    closed = true;
                    break;
                }
                inner.push(next);
            }
            if !closed || !looks_like_edition(&inner) {
                result.push(ch);
                result.push_str(&inner);
                if closed {
                    result.push(close);
                }
            }
        } else {
            result.push(ch);
        }
    }
    let trimmed = result.split_whitespace().collect::<Vec<_>>().join(" ");
    if trimmed.is_empty() {
        text.trim().to_owned()
    } else {
        trimmed
    }
}

fn looks_like_edition(inner: &str) -> bool {
    let tokens: Vec<String> = clean_phrase(inner)
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    if tokens.is_empty() {
        return true;
    }
    tokens.iter().any(|tok| {
        EDITION_KEYWORDS.contains(&tok.as_str())
            || (tok.len() == 4
                && tok.bytes().all(|b| b.is_ascii_digit())
                && (tok.starts_with("19") || tok.starts_with("20")))
    })
}

/// Score a candidate `(cand_artist, cand_name)` against a target
/// `(want_artist, want_name)` in `0..=100`.
///
/// Returns `0` when either the artist or the release/track title fails a
/// minimum similarity floor so unrelated covers are never attached.
#[must_use]
pub fn score_candidate(
    want_artist: &str,
    want_name: &str,
    cand_artist: &str,
    cand_name: &str,
) -> u32 {
    let want_a = primary_artist_norm(want_artist);
    let cand_a = primary_artist_norm(cand_artist);
    let want_n = clean_phrase(want_name);
    let cand_n = clean_phrase(cand_name);
    let want_n_clean = clean_phrase(&strip_edition_noise(want_name));
    let cand_n_clean = clean_phrase(&strip_edition_noise(cand_name));

    let name_score = text_similarity(&want_n, &cand_n)
        .max(text_similarity(&want_n_clean, &cand_n_clean))
        .max(text_similarity(&want_n_clean, &cand_n))
        .max(text_similarity(&want_n, &cand_n_clean));

    if name_score < 55 {
        return 0;
    }

    if want_a.is_empty() || is_various_artists(&want_a) {
        return if name_score >= 80 { name_score } else { 0 };
    }

    let artist_score = text_similarity(&want_a, &cand_a).max(text_similarity(
        &clean_phrase(want_artist),
        &clean_phrase(cand_artist),
    ));

    // Allow soundtrack/compilation credits ("Various Artists") only on near-exact
    // release title matches (for example game OSTs tagged under the composer).
    if artist_score < 50 {
        if is_various_artists(&cand_a) && name_score >= 88 {
            return (name_score * 80) / 100;
        }
        return 0;
    }

    (artist_score * 45 + name_score * 55) / 100
}

fn is_various_artists(norm: &str) -> bool {
    matches!(
        norm,
        "various artists" | "various" | "va" | "soundtrack" | "original soundtrack"
    )
}

/// Similarity between two normalized phrases in `0..=100`.
#[must_use]
pub fn text_similarity(a: &str, b: &str) -> u32 {
    if a.is_empty() || b.is_empty() {
        return 0;
    }
    if a == b {
        return 100;
    }
    let a_compact: String = a.chars().filter(|c| !c.is_whitespace()).collect();
    let b_compact: String = b.chars().filter(|c| !c.is_whitespace()).collect();
    if !a_compact.is_empty() && a_compact == b_compact {
        return 96;
    }
    let a_tokens: HashSet<&str> = a.split_whitespace().collect();
    let b_tokens: HashSet<&str> = b.split_whitespace().collect();
    if a_tokens.is_empty() || b_tokens.is_empty() {
        return 0;
    }
    let common = a_tokens.intersection(&b_tokens).count();
    let union = a_tokens.union(&b_tokens).count();
    let min_len = a_tokens.len().min(b_tokens.len());

    let jaccard = (common * 100) / union.max(1);
    let overlap = (common * 100) / min_len.max(1);

    let mut score = if common == min_len && min_len >= 1 {
        // Every token of the shorter title appears in the longer one.
        let ratio = (min_len * 100) / a_tokens.len().max(b_tokens.len()).max(1);
        70 + (ratio * 25) / 100
    } else {
        (jaccard * 70 + overlap * 30) / 100
    };

    // Substring containment handles Japanese/CJK titles without word spaces
    // and slight punctuation differences.
    if (a_compact.contains(&b_compact) || b_compact.contains(&a_compact))
        && a_compact.len().min(b_compact.len()) >= 3
    {
        let ratio = (a_compact.len().min(b_compact.len()) * 100)
            / a_compact.len().max(b_compact.len()).max(1);
        let contain_score = 65 + (ratio * 30) / 100;
        score = score.max(contain_score);
    }

    u32::try_from(score.min(100)).unwrap_or(100)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_albums_switch_lookup_key_to_track_level() {
        assert!(is_generic_album(None));
        assert!(is_generic_album(Some("Одиночные и синглы")));
        assert!(is_generic_album(Some("Unknown Album")));
        assert!(!is_generic_album(Some("A Book Like This")));

        let album_key = normalize_lookup_key(
            "Angus & Julia Stone",
            Some("A Book Like This"),
            Some("Mango Tree"),
        );
        assert!(
            album_key
                .as_deref()
                .is_some_and(|k| k.starts_with("album:"))
        );

        let single_key =
            normalize_lookup_key("Serani Poji", Some("Одиночные и синглы"), Some("Sugar Boo"));
        assert!(
            single_key
                .as_deref()
                .is_some_and(|k| k.starts_with("track:"))
        );
        assert_ne!(
            normalize_lookup_key("Serani Poji", Some("Одиночные и синглы"), Some("Sugar Boo")),
            normalize_lookup_key(
                "Serani Poji",
                Some("Одиночные и синглы"),
                Some("Pipo Pippo")
            )
        );
    }

    #[test]
    fn scoring_accepts_remasters_and_rejects_wrong_artists() {
        assert_eq!(
            clean_phrase("Dark Side (2023 Remaster)"),
            "dark side 2023 remaster"
        );
        assert_eq!(
            strip_edition_noise("Dark Side (2023 Remaster)"),
            "Dark Side"
        );
        let good = score_candidate(
            "Kaoru Akimoto",
            "Cologne+1 (2021 Remaster)",
            "Kaoru Akimoto",
            "Cologne",
        );
        assert!(good >= 60, "expected solid match, got {good}");
        assert_eq!(score_candidate("FACE", "12", "Taylor Swift", "12"), 0);
        assert_eq!(
            score_candidate(
                "Beach Bunny",
                "Honeymoon",
                "Beach Bunny",
                "Emotional Creature"
            ),
            0
        );
        let feat = score_candidate(
            "2Pac featuring Eric Williams of BLACKstreet",
            "Do for Love",
            "2Pac",
            "Do For Love",
        );
        assert!(feat >= 85, "expected featured-artist match, got {feat}");
    }
}
