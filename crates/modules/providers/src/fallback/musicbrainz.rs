//! Cached, rate-limited MusicBrainz ISRC lookup used as a cross-script
//! fallback when primary provider search returns `no_match` (for example
//! Latin `Soutaiseiriron - Cinderella` vs. Japanese `相対性理論 - シンデレラ`).

use super::json::{JsonVal, field_str, parse};
use super::matching::{TrackFacts, folded_words, is_variant};
use crate::log_events::FALLBACK_MUSICBRAINZ_LOOKUP;
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};
use timbre_edge_fetch::{FetchPolicy, FetchRequest, Fetcher};
use timbre_kernel::{Ctx, log};

const MB_HOST: &str = "musicbrainz.org";
const MB_USER_AGENT: &str = concat!(
    "Timbre/",
    env!("CARGO_PKG_VERSION"),
    " (https://timbre.lunateque.com)"
);
const MB_TIMEOUT: Duration = Duration::from_secs(3);
const MB_CACHE_TTL: Duration = Duration::from_hours(24);
const MB_ERR_TTL: Duration = Duration::from_secs(60);
const MB_MIN_INTERVAL: Duration = Duration::from_secs(1);
const MB_MAX_WAIT: Duration = Duration::from_secs(3);
const MB_MAX_BYTES: u64 = 256 * 1024;
const MB_MAX_ENTRIES: usize = 1_024;
const MAX_MB_ALTERNATES: usize = 3;

/// Alternative `(artist, title)` credit extracted from a MusicBrainz recording.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MbCredit {
    pub(crate) artist: String,
    pub(crate) title: String,
}

struct CachedEntry {
    credits: Vec<MbCredit>,
    until: Instant,
}

/// In-memory 24-hour cache and <= 1 req/s rate limiter for MusicBrainz ISRC lookups.
#[derive(Default)]
pub(crate) struct MusicBrainzCache {
    entries: Mutex<HashMap<String, CachedEntry>>,
    next_slot: Mutex<Option<Instant>>,
}

impl MusicBrainzCache {
    /// Look up alternative `(artist, title)` credits for a normalized ISRC.
    pub(crate) async fn lookup(&self, ctx: &Ctx, isrc: &str) -> Vec<MbCredit> {
        if !is_valid_isrc(isrc) {
            return Vec::new();
        }
        if let Some(cached) = self.get_cached(isrc) {
            log!(
                ctx,
                debug,
                FALLBACK_MUSICBRAINZ_LOOKUP,
                isrc = isrc,
                recordings = cached.len(),
                cached = true,
                status = 0_u16
            );
            return cached;
        }
        if !self.wait_rate_limit(ctx).await {
            return Vec::new();
        }
        let (credits, status, cache_ttl) = fetch_isrc(ctx, isrc).await;
        log!(
            ctx,
            info,
            FALLBACK_MUSICBRAINZ_LOOKUP,
            isrc = isrc,
            recordings = credits.len(),
            cached = false,
            status = status
        );
        self.put_cached(isrc.to_owned(), credits.clone(), cache_ttl);
        credits
    }

    fn get_cached(&self, isrc: &str) -> Option<Vec<MbCredit>> {
        let now = Instant::now();
        let guard = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .get(isrc)
            .filter(|entry| now < entry.until)
            .map(|entry| entry.credits.clone())
    }

    fn put_cached(&self, isrc: String, credits: Vec<MbCredit>, ttl: Duration) {
        let now = Instant::now();
        let mut guard = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.len() >= MB_MAX_ENTRIES {
            guard.retain(|_, entry| now < entry.until);
        }
        if guard.len() >= MB_MAX_ENTRIES {
            guard.clear();
        }
        guard.insert(
            isrc,
            CachedEntry {
                credits,
                until: now.checked_add(ttl).unwrap_or(now),
            },
        );
    }

    /// Reserve a slot spacing outbound requests by at least 1 second.
    async fn wait_rate_limit(&self, ctx: &Ctx) -> bool {
        let wait = {
            let now = Instant::now();
            let mut slot = self
                .next_slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let scheduled = slot.map_or(now, |next| next.max(now));
            let wait = scheduled.saturating_duration_since(now);
            if wait > MB_MAX_WAIT {
                return false;
            }
            *slot = scheduled.checked_add(MB_MIN_INTERVAL);
            wait
        };
        if !wait.is_zero() {
            ctx.sleep(wait).await;
        }
        true
    }
}

fn is_valid_isrc(isrc: &str) -> bool {
    isrc.len() == 12 && isrc.bytes().all(|b| b.is_ascii_alphanumeric())
}

async fn fetch_isrc(ctx: &Ctx, isrc: &str) -> (Vec<MbCredit>, u16, Duration) {
    let policy = FetchPolicy {
        fetch_hosts: vec![MB_HOST.to_owned()],
        max_redirects: 2,
        max_bytes: MB_MAX_BYTES,
        timeout: MB_TIMEOUT,
        idle_timeout: MB_TIMEOUT,
        ..FetchPolicy::default()
    };
    let Ok(fetcher) = Fetcher::new(policy) else {
        return (Vec::new(), 0, MB_ERR_TTL);
    };
    let url = format!("https://{MB_HOST}/ws/2/isrc/{isrc}?fmt=json&inc=artist-credits");
    let req = FetchRequest::get(url)
        .with_header("User-Agent", MB_USER_AGENT)
        .with_header("Accept", "application/json");
    let Ok(resp) = fetcher.fetch_bytes(ctx, req).await else {
        return (Vec::new(), 0, MB_ERR_TTL);
    };
    match resp.status {
        200 => (parse_isrc_recordings(&resp.bytes), 200, MB_CACHE_TTL),
        404 => (Vec::new(), 404, MB_CACHE_TTL),
        status => (Vec::new(), status, MB_ERR_TTL),
    }
}

/// Build alternate [`TrackFacts`] from MusicBrainz recordings for cross-script
/// matching while preserving duration and rejecting new variant words.
pub(super) fn alternate_facts(source: &TrackFacts, credits: &[MbCredit]) -> Vec<TrackFacts> {
    let source_variants: Vec<String> = folded_words(&source.title)
        .into_iter()
        .filter(|w| is_variant(w))
        .collect();
    let orig_query = folded_words(&source.query()).join(" ");
    let mut out = Vec::new();
    for credit in credits {
        let introduces_variant = folded_words(&credit.title)
            .into_iter()
            .filter(|w| is_variant(w))
            .any(|w| !source_variants.contains(&w));
        if introduces_variant {
            continue;
        }
        let artist = (!credit.artist.trim().is_empty()).then_some(credit.artist.as_str());
        let Some(alt) = TrackFacts::new(
            &credit.title,
            artist,
            source.duration_ms,
            source.isrc.as_deref(),
        ) else {
            continue;
        };
        if folded_words(&alt.query()).join(" ") == orig_query {
            continue;
        }
        out.push(alt);
        if out.len() >= MAX_MB_ALTERNATES {
            break;
        }
    }
    out
}

/// Extract deduplicated `(artist, title)` credits from a MusicBrainz
/// `/ws/2/isrc/{isrc}?fmt=json&inc=artist-credits` response body.
pub(crate) fn parse_isrc_recordings(bytes: &[u8]) -> Vec<MbCredit> {
    let Some(JsonVal::Object(root)) = parse(bytes) else {
        return Vec::new();
    };
    let Some(JsonVal::Array(recordings)) =
        root.iter().find(|(k, _)| k == "recordings").map(|(_, v)| v)
    else {
        return Vec::new();
    };
    let mut out: Vec<MbCredit> = Vec::new();
    for rec in recordings {
        let JsonVal::Object(fields) = rec else {
            continue;
        };
        let Some(title) = field_str(fields, "title")
            .map(str::trim)
            .filter(|t| !t.is_empty())
        else {
            continue;
        };
        let artist = fields
            .iter()
            .find(|(k, _)| k == "artist-credit")
            .and_then(|(_, v)| match v {
                JsonVal::Array(items) => Some(join_artist_credit(items)),
                _ => None,
            })
            .unwrap_or_default();
        let artist = artist.trim().to_owned();
        if out.iter().any(|existing| {
            existing.title.eq_ignore_ascii_case(title)
                && existing.artist.eq_ignore_ascii_case(&artist)
        }) {
            continue;
        }
        out.push(MbCredit {
            artist,
            title: title.to_owned(),
        });
    }
    out
}

fn join_artist_credit(items: &[JsonVal]) -> String {
    let mut joined = String::new();
    for item in items {
        let JsonVal::Object(fields) = item else {
            continue;
        };
        let name = field_str(fields, "name")
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                fields
                    .iter()
                    .find(|(k, _)| k == "artist")
                    .and_then(|(_, v)| match v {
                        JsonVal::Object(artist_fields) => field_str(artist_fields, "name"),
                        _ => None,
                    })
            });
        if let Some(name) = name {
            joined.push_str(name);
            if let Some(jp) = field_str(fields, "joinphrase") {
                joined.push_str(jp);
            }
        }
    }
    joined
}

#[cfg(test)]
#[path = "musicbrainz_tests.rs"]
mod tests;
