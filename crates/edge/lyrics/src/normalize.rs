//! Track metadata normalization, edition-noise stripping, canonical cache
//! lookup keys, and Unicode-folded phrase similarity.

use std::collections::HashSet;
use timbre_edge_text::fold;

/// Punctuation separators split into spaces before per-token Unicode folding.
const TOKEN_SEPS: &str = "-/:;,()[]{}+&|_!?\"\\\u{2013}\u{2014}.'";

/// Album bucket labels treated as non-informative for album matching.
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

/// Bracketed edition keywords stripped to normalize titles without touching
/// version-altering variant keywords.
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
    "official",
    "audio",
    "video",
    "lyric",
    "lyrics",
    "visualizer",
    "hd",
    "hq",
    "4k",
    "album",
    "single",
    "original",
    "feat",
    "ft",
    "featuring",
    "with",
    "prod",
];

/// Variant words indicating a distinct recording whose timestamps will not
/// align with the original studio track.
pub(crate) const VARIANT_WORDS: &[&str] = &[
    "remix",
    "remixed",
    "karaoke",
    "instrumental",
    "sped",
    "slowed",
    "nightcore",
    "cover",
    "live",
    "8d",
    "acapella",
    "tribute",
    "lofi",
    "acoustic",
    "unplugged",
    "reverb",
    "demo",
    "mashup",
];

/// Return `true` when `album` is absent or a generic bucket name.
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

/// Normalize metadata text into Unicode-folded, punctuation-free tokens.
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

/// Strip trailing featured-artist clauses from an artist name.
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
/// `(Deluxe Edition)`) while preserving recording variants (`Live`, `Remix`,
/// `Acoustic`, `Instrumental`).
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
            if !closed || !looks_like_edition_only(&inner) {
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

fn looks_like_edition_only(inner: &str) -> bool {
    let tokens: Vec<String> = clean_phrase(inner)
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    if tokens.is_empty() {
        return true;
    }
    if tokens
        .iter()
        .any(|tok| VARIANT_WORDS.contains(&tok.as_str()))
    {
        return false;
    }
    tokens.iter().any(|tok| {
        EDITION_KEYWORDS.contains(&tok.as_str())
            || (tok.len() == 4
                && tok.bytes().all(|b| b.is_ascii_digit())
                && (tok.starts_with("19") || tok.starts_with("20")))
    })
}

/// Canonical SQLite and single-flight cache key for a track's lyrics lookup.
///
/// Includes normalized artist, edition-stripped title (preserving variant
/// words), and rounded duration in seconds so studio and extended versions of
/// the same song never collide in the cache.
#[must_use]
pub fn normalize_lyrics_key(artist: &str, title: &str, duration_ms: Option<u64>) -> Option<String> {
    let title_norm = clean_phrase(&strip_edition_noise(title));
    if title_norm.is_empty() {
        return None;
    }
    let artist_norm = primary_artist_norm(artist);
    let dur_secs = duration_ms
        .filter(|&ms| ms > 0)
        .map_or(0, |ms| ms.saturating_add(500) / 1_000);
    Some(format!("lyrics:{artist_norm}\0{title_norm}\0{dur_secs}"))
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
        let ratio = (min_len * 100) / a_tokens.len().max(b_tokens.len()).max(1);
        70 + (ratio * 25) / 100
    } else {
        (jaccard * 70 + overlap * 30) / 100
    };

    let a_chars = a_compact.chars().count();
    let b_chars = b_compact.chars().count();
    if (a_compact.contains(&b_compact) || b_compact.contains(&a_compact))
        && a_chars.min(b_chars) >= 3
    {
        let ratio = (a_chars.min(b_chars) * 100) / a_chars.max(b_chars).max(1);
        let contain_score = 65 + (ratio * 30) / 100;
        score = score.max(contain_score);
    }

    u32::try_from(score.min(100)).unwrap_or(100)
}
