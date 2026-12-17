//! Pure candidate filtering, deduplication, artist spacing, version hygiene,
//! and live taste drift for the Auto-Radio engine.

use std::collections::{HashMap, HashSet, VecDeque};
use timbre_kernel::catalog::{TrackKey, normalize_key};
use timbre_kernel::radio::{AutoRadioEvent, AutoRadioTrack};

/// Sliding window size for artist diversity enforcement.
const ARTIST_WINDOW: usize = 10;
/// Maximum tracks by the same primary artist within [`ARTIST_WINDOW`].
const MAX_ARTIST_IN_WINDOW: usize = 2;
/// Maximum duration difference (ms) for normalized `(artist, title)` dedup.
const DEDUP_DURATION_SLACK_MS: u64 = 5_000;
/// Skips earlier than this threshold penalize the track's artist/branch.
const EARLY_SKIP_MS: u64 = 25_000;
/// Max fingerprints remembered per session (covers queue + ~50 recent + batches).
const MAX_SEEN_FINGERPRINTS: usize = 192;
/// Penalty at or above which an artist is excluded from upcoming batches.
const BLOCKED_PENALTY: i8 = 3;

/// Version-hygiene tokens filtered out unless the seed track itself carries them.
const HYGIENE_WORDS: &[&str] = &[
    "sped",
    "slowed",
    "reverb",
    "karaoke",
    "live",
    "instrumental",
    "nightcore",
    "8d",
    "acapella",
    "tribute",
    "lofi",
];

const FEATURE_WORDS: &[&str] = &["feat", "ft", "featuring"];
const EDITION_WORDS: &[&str] = &[
    "remaster",
    "remastered",
    "explicit",
    "clean",
    "version",
    "edit",
    "radio",
    "album",
    "single",
    "original",
    "deluxe",
];

#[derive(Clone, Debug)]
struct Fingerprint {
    artist: String,
    title: String,
    duration_ms: Option<u64>,
}

/// Stateful per-session filter enforcing dedup, spacing, hygiene, and drift.
#[derive(Clone, Debug, Default)]
pub(crate) struct SessionFilter {
    seen_ids: HashSet<String>,
    seen_isrcs: HashSet<String>,
    seen_fingerprints: VecDeque<Fingerprint>,
    artist_window: VecDeque<String>,
    artist_penalties: HashMap<String, i8>,
    allowed_variants: HashSet<&'static str>,
}

impl SessionFilter {
    /// Initialize hygiene rules from the seed track's title (if any).
    pub(crate) fn with_seed_title(seed_title: Option<&str>) -> Self {
        let mut filter = Self::default();
        if let Some(title) = seed_title {
            for word in folded_words(title) {
                if let Some(&variant) = HYGIENE_WORDS.iter().find(|&&v| v == word.as_str()) {
                    filter.allowed_variants.insert(variant);
                }
            }
        }
        filter
    }

    /// Exclude track ids already in the caller's queue or recent ~50 history.
    pub(crate) fn exclude_ids<'a>(&mut self, ids: impl IntoIterator<Item = &'a str>) {
        for id in ids {
            let trimmed = id.trim();
            if !trimmed.is_empty() {
                self.seen_ids.insert(trimmed.to_owned());
            }
        }
    }

    /// Record a known track's id, ISRC, and metadata fingerprint so duplicates
    /// across sources are never emitted.
    pub(crate) fn remember_track(&mut self, track: &AutoRadioTrack) {
        self.seen_ids.insert(track.id.clone());
        if let Some(isrc) = track
            .isrc
            .as_deref()
            .and_then(|raw| normalize_key(TrackKey::Isrc, raw))
        {
            self.seen_isrcs.insert(isrc);
        }
        if let Some(fp) = fingerprint_of(track) {
            if self.seen_fingerprints.len() >= MAX_SEEN_FINGERPRINTS {
                self.seen_fingerprints.pop_front();
            }
            self.seen_fingerprints.push_back(fp);
        }
    }

    /// Filter, deduplicate, and space `candidates` down to at most `limit` items.
    pub(crate) fn select_batch(
        &mut self,
        candidates: Vec<AutoRadioTrack>,
        limit: usize,
    ) -> Vec<AutoRadioTrack> {
        if limit == 0 {
            return Vec::new();
        }
        let mut clean = Vec::new();
        let mut penalized = Vec::new();
        for cand in candidates {
            if self.is_duplicate(&cand) || !self.passes_hygiene(&cand.title) {
                continue;
            }
            let artist_key = primary_artist_key(&cand);
            let penalty = artist_key
                .as_deref()
                .and_then(|k| self.artist_penalties.get(k).copied())
                .unwrap_or(0);
            if penalty >= BLOCKED_PENALTY {
                continue;
            }
            if penalty > 0 {
                penalized.push(cand);
            } else {
                clean.push(cand);
            }
        }
        clean.extend(penalized);

        let mut picked = Vec::with_capacity(limit.min(clean.len()));
        let mut deferred = Vec::new();

        for cand in clean {
            if picked.len() >= limit {
                break;
            }
            if self.is_duplicate(&cand) {
                continue;
            }
            if !self.fits_artist_spacing(&cand, false) {
                deferred.push(cand);
                continue;
            }
            self.commit(&cand);
            picked.push(cand);
        }

        // If strict window spacing left slots empty, allow deferred candidates
        // as long as they still avoid back-to-back repeats of the same artist.
        for cand in deferred {
            if picked.len() >= limit {
                break;
            }
            if self.is_duplicate(&cand) || !self.fits_artist_spacing(&cand, true) {
                continue;
            }
            self.commit(&cand);
            picked.push(cand);
        }

        picked
    }

    /// Apply a listening feedback event to live taste drift.
    /// Returns `true` when the active seed should gently drift toward `track`.
    pub(crate) fn record_feedback(
        &mut self,
        event: AutoRadioEvent,
        track: Option<&AutoRadioTrack>,
        position_ms: Option<u64>,
        duration_ms: Option<u64>,
    ) -> bool {
        let artist_key = track.and_then(primary_artist_key);
        let eff_dur = duration_ms.or_else(|| track.and_then(|t| t.duration_ms));
        match event {
            AutoRadioEvent::Started => false,
            AutoRadioEvent::Skip => {
                let played = position_ms.unwrap_or(0);
                if played < EARLY_SKIP_MS {
                    if let Some(key) = artist_key {
                        let entry = self.artist_penalties.entry(key).or_insert(0);
                        *entry = entry.saturating_add(2);
                    }
                    false
                } else {
                    is_mostly_completed(played, eff_dur)
                }
            }
            AutoRadioEvent::Dislike => {
                if let Some(t) = track {
                    self.remember_track(t);
                }
                if let Some(key) = artist_key {
                    let entry = self.artist_penalties.entry(key).or_insert(0);
                    *entry = entry.saturating_add(4);
                }
                false
            }
            AutoRadioEvent::Like => {
                if let Some(key) = artist_key {
                    self.artist_penalties.remove(&key);
                }
                true
            }
            AutoRadioEvent::Finished => {
                let completed = match (position_ms, eff_dur) {
                    (Some(pos), Some(dur)) if dur > 0 => is_mostly_completed(pos, Some(dur)),
                    _ => true,
                };
                if completed && let Some(key) = artist_key {
                    self.artist_penalties.remove(&key);
                }
                completed
            }
        }
    }

    fn is_duplicate(&self, cand: &AutoRadioTrack) -> bool {
        if self.seen_ids.contains(&cand.id) {
            return true;
        }
        if let Some(isrc) = cand
            .isrc
            .as_deref()
            .and_then(|raw| normalize_key(TrackKey::Isrc, raw))
            && self.seen_isrcs.contains(&isrc)
        {
            return true;
        }
        if let Some(fp) = fingerprint_of(cand) {
            return self
                .seen_fingerprints
                .iter()
                .any(|seen| fingerprints_match(seen, &fp));
        }
        false
    }

    fn passes_hygiene(&self, title: &str) -> bool {
        for word in folded_words(title) {
            if HYGIENE_WORDS.contains(&word.as_str())
                && !self.allowed_variants.contains(word.as_str())
            {
                return false;
            }
        }
        true
    }

    fn fits_artist_spacing(&self, cand: &AutoRadioTrack, relax_window: bool) -> bool {
        let Some(artist) = primary_artist_key(cand) else {
            return true;
        };
        if self
            .artist_window
            .back()
            .is_some_and(|last| last == &artist)
        {
            return false;
        }
        if relax_window {
            return true;
        }
        let count = self.artist_window.iter().filter(|a| *a == &artist).count();
        count < MAX_ARTIST_IN_WINDOW
    }

    fn commit(&mut self, track: &AutoRadioTrack) {
        self.remember_track(track);
        if let Some(artist) = primary_artist_key(track) {
            if self.artist_window.len() >= ARTIST_WINDOW {
                self.artist_window.pop_front();
            }
            self.artist_window.push_back(artist);
        }
    }
}

fn is_mostly_completed(played_ms: u64, duration_ms: Option<u64>) -> bool {
    let Some(dur) = duration_ms.filter(|&d| d > 0) else {
        return false;
    };
    u128::from(played_ms).saturating_mul(10) >= u128::from(dur).saturating_mul(7)
}

fn primary_artist_key(track: &AutoRadioTrack) -> Option<String> {
    let name = track.artists.first()?.name.trim();
    let folded = timbre_edge_text::fold(name);
    (!folded.is_empty()).then_some(folded)
}

fn fingerprint_of(track: &AutoRadioTrack) -> Option<Fingerprint> {
    let artist = primary_artist_key(track)?;
    let title = canonical_title(&track.title);
    if title.is_empty() {
        return None;
    }
    Some(Fingerprint {
        artist,
        title,
        duration_ms: track.duration_ms.filter(|&d| d > 0),
    })
}

fn fingerprints_match(a: &Fingerprint, b: &Fingerprint) -> bool {
    if a.artist != b.artist || a.title != b.title {
        return false;
    }
    match (a.duration_ms, b.duration_ms) {
        (Some(da), Some(db)) => da.abs_diff(db) <= DEDUP_DURATION_SLACK_MS,
        _ => true,
    }
}

fn folded_words(text: &str) -> Vec<String> {
    text.split(|c: char| {
        c.is_whitespace() || matches!(c, '/' | '&' | ',' | '+' | '-' | '(' | ')' | '[' | ']')
    })
    .map(timbre_edge_text::fold)
    .filter(|word| !word.is_empty())
    .collect()
}

fn canonical_title(title: &str) -> String {
    let words: Vec<String> = folded_words(title)
        .into_iter()
        .take_while(|w| !FEATURE_WORDS.contains(&w.as_str()))
        .filter(|w| !EDITION_WORDS.contains(&w.as_str()))
        .collect();
    words.join(" ")
}

#[cfg(test)]
#[path = "filter_tests.rs"]
mod tests;
