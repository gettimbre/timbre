//! Canonical normalization, variant hygiene, and relevance scoring for
//! unified search deduplication.

use super::dedup::RawCandidate;
use crate::fallback::latin::transliterate;
use crate::fallback::matching::{dash_split, folded_words, is_variant, title_words};
use std::collections::BTreeSet;
use timbre_kernel::catalog::{TrackKey, normalize_key};
use timbre_kernel::entity::EntityKind;

/// Maximum duration difference (ms) for metadata-based track deduplication.
pub(crate) const DEDUP_DURATION_TOLERANCE_MS: u64 = 4_000;

/// Cyrillic variant spellings (after `fold` + canonical transliteration) that
/// mark distinct recordings when only one side carries them.
const TRANSLIT_VARIANT_WORDS: &[&str] = &[
    "remiks",
    "laiv",
    "akustika",
    "akustik",
    "karaoke",
    "instrumental",
    "kontsert",
    "kapella",
    "akappella",
    "demo",
    "kaver",
    "sped",
    "slowed",
    "reverb",
];

#[derive(Clone, Debug)]
pub(crate) struct Reading {
    pub(crate) title: String,
    pub(crate) artists: Vec<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct DedupKey {
    pub(crate) isrc: Option<String>,
    pub(crate) readings: Vec<Reading>,
    pub(crate) variants: BTreeSet<String>,
    pub(crate) full_duration_ms: Option<u64>,
    pub(crate) is_preview: bool,
}

/// Build the normalized deduplication key for one raw candidate.
pub(crate) fn build_key(cand: &RawCandidate) -> DedupKey {
    let isrc = cand
        .isrc
        .as_deref()
        .and_then(|raw| normalize_key(TrackKey::Isrc, raw));
    let artist_names: Vec<&str> = cand.artists.iter().map(|a| a.name.as_str()).collect();
    let readings = build_readings(&cand.title, &artist_names);
    let variants = if cand.kind == EntityKind::Artist {
        BTreeSet::new()
    } else {
        extract_variants(&cand.title)
    };
    DedupKey {
        isrc,
        readings,
        variants,
        full_duration_ms: effective_duration_ms(cand),
        is_preview: cand.is_preview,
    }
}

/// Full track length in milliseconds when known (never a truncated preview length).
pub(crate) fn effective_duration_ms(cand: &RawCandidate) -> Option<u64> {
    if cand.is_preview {
        cand.meta
            .preview
            .and_then(|p| p.full_duration_ms)
            .filter(|&ms| ms > 0)
    } else {
        cand.duration_ms.filter(|&ms| ms > 0)
    }
}

/// Symmetric metadata comparison for tracks: identical variant sets, matching
/// canonical `(artist, title)` readings, and duration within `+-4s`.
pub(crate) fn track_keys_match(a: &DedupKey, b: &DedupKey) -> bool {
    if a.variants != b.variants {
        return false;
    }
    if !readings_match(&a.readings, &b.readings) {
        return false;
    }
    match (a.full_duration_ms, b.full_duration_ms) {
        (Some(da), Some(db)) => da.abs_diff(db) <= DEDUP_DURATION_TOLERANCE_MS,
        // Previews without a known full length collapse into the matching full
        // track rather than showing as duplicate unplayable rows.
        (None, Some(_)) | (Some(_), None) if a.is_preview || b.is_preview => true,
        (None, _) | (_, None) => true,
    }
}

/// Prevent transitive duration chaining across a group: if `cand` carries a
/// full duration, it must stay within `+-4s` of every full duration already in
/// the group.
pub(crate) fn group_durations_compatible(existing: &[DedupKey], cand: &DedupKey) -> bool {
    let Some(cand_dur) = cand.full_duration_ms else {
        return true;
    };
    existing.iter().all(|key| match key.full_duration_ms {
        Some(other) => other.abs_diff(cand_dur) <= DEDUP_DURATION_TOLERANCE_MS,
        None => true,
    })
}

/// Symmetric metadata comparison for albums.
pub(crate) fn album_keys_match(a: &DedupKey, b: &DedupKey) -> bool {
    a.variants == b.variants && readings_match(&a.readings, &b.readings)
}

/// Canonical Latin-transliterated artist name with spaces and punctuation removed.
pub(crate) fn canonical_artist_name(raw: &str) -> String {
    folded_words(raw)
        .iter()
        .map(|word| transliterate(word, true))
        .collect()
}

/// Canonical space-joined Latin-transliterated phrase for query matching.
pub(crate) fn canonical_phrase(text: &str) -> String {
    canonical_tokens(text).join(" ")
}

/// Canonical Latin-transliterated tokens for query matching and relevance scoring.
pub(crate) fn canonical_tokens(text: &str) -> Vec<String> {
    folded_words(text)
        .into_iter()
        .map(|w| transliterate(&w, true))
        .filter(|w| !w.is_empty())
        .collect()
}

/// Relevance score of `cand` against the canonicalized query.
pub(crate) fn score_relevance(
    cand: &RawCandidate,
    query_canon: &str,
    query_tokens: &[String],
) -> u32 {
    if query_canon.is_empty() {
        return 0;
    }
    let title_phrase = canonical_phrase(&cand.title);
    let artist_joined = cand
        .artists
        .iter()
        .map(|a| a.name.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let artist_phrase = canonical_phrase(&artist_joined);
    let album_phrase = cand.album_name.as_deref().map_or_default(canonical_phrase);

    let mut score = field_score(&title_phrase, query_canon, 1_000, 820, 660, 440);
    score = score.max(field_score(&artist_phrase, query_canon, 780, 640, 520, 340));
    score = score.max(field_score(&album_phrase, query_canon, 640, 500, 420, 260));
    if score == 0 && !query_tokens.is_empty() {
        let combined = format!("{title_phrase} {artist_phrase} {album_phrase}");
        let matched = query_tokens
            .iter()
            .filter(|tok| combined.contains(tok.as_str()))
            .count();
        if matched == query_tokens.len() {
            score = 360;
        } else if matched > 0 {
            score = u32::try_from(matched.saturating_mul(120)).unwrap_or(240);
        }
    }
    score
}

fn readings_match(a: &[Reading], b: &[Reading]) -> bool {
    for ra in a {
        for rb in b {
            if ra.title != rb.title || ra.title.is_empty() {
                continue;
            }
            if artists_overlap(&ra.artists, &rb.artists) {
                return true;
            }
        }
    }
    false
}

fn artists_overlap(a: &[String], b: &[String]) -> bool {
    let (Some(first_a), Some(first_b)) = (a.first(), b.first()) else {
        return false;
    };
    b.contains(first_a) || a.contains(first_b)
}

fn build_readings(title: &str, artist_names: &[&str]) -> Vec<Reading> {
    let mut out = Vec::with_capacity(2);
    let whole_title = canonical_title_key(title);
    let credited = split_canonical_artists(artist_names);
    if !whole_title.is_empty() {
        out.push(Reading {
            title: whole_title,
            artists: credited,
        });
    }
    if let Some((head, tail)) = dash_split(title) {
        let dash_artists = split_canonical_artists(&[head]);
        let dash_title = canonical_title_key(tail);
        if !dash_artists.is_empty() && !dash_title.is_empty() {
            out.push(Reading {
                title: dash_title,
                artists: dash_artists,
            });
        }
    }
    out
}

fn canonical_title_key(title: &str) -> String {
    title_words(title)
        .iter()
        .map(|word| canonical_variant_label(&transliterate(word, true)))
        .collect()
}

fn split_canonical_artists(names: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for raw in names {
        for segment in split_artist_separators(raw) {
            let key = canonical_artist_name(segment);
            if !key.is_empty() && !out.contains(&key) {
                out.push(key);
            }
        }
    }
    out
}

fn split_artist_separators(raw: &str) -> Vec<&str> {
    let mut parts = vec![raw];
    for sep in [
        ",",
        ";",
        " & ",
        " feat. ",
        " ft. ",
        " featuring ",
        " x ",
        " \u{00d7} ",
    ] {
        parts = parts
            .into_iter()
            .flat_map(|chunk| chunk.split(sep))
            .collect();
    }
    parts
}

fn extract_variants(title: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for word in folded_words(title) {
        if is_variant(&word) {
            out.insert(canonical_variant_label(&word));
            continue;
        }
        let latin = transliterate(&word, true);
        if is_variant(&latin) || TRANSLIT_VARIANT_WORDS.contains(&latin.as_str()) {
            out.insert(canonical_variant_label(&latin));
        }
    }
    out
}

fn canonical_variant_label(word: &str) -> String {
    match word {
        "remixed" | "remiks" => "remix".to_owned(),
        "laiv" | "kontsert" => "live".to_owned(),
        "akustika" | "akustik" | "unplugged" => "acoustic".to_owned(),
        "kapella" | "akappella" => "acapella".to_owned(),
        "kaver" => "cover".to_owned(),
        other => other.to_owned(),
    }
}

fn field_score(
    field: &str,
    query: &str,
    exact: u32,
    prefix: u32,
    word_prefix: u32,
    substring: u32,
) -> u32 {
    if field.is_empty() {
        return 0;
    }
    if field == query {
        return exact;
    }
    if field.starts_with(query) {
        return prefix;
    }
    if field.split(' ').any(|word| word.starts_with(query)) {
        return word_prefix;
    }
    if field.contains(query) {
        return substring;
    }
    0
}
