//! Cached, single-flight, rate-limited MusicBrainz ISRC lookup with a single
//! `503` retry and a free Deezer ISRC fallback when MusicBrainz rate-limits
//! or returns no recordings.

use super::deezer;
use super::json::{JsonVal, field_str, parse};
use super::matching::{TrackFacts, folded_words, is_variant};
use super::pacer::AsyncPacer;
use crate::flight::SingleFlight;
use crate::log_events::FALLBACK_MUSICBRAINZ_LOOKUP;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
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
const MB_ERR_TTL: Duration = Duration::from_secs(30);
/// Strictly >= 1.2s between completed live MusicBrainz requests and the next.
const MB_MIN_INTERVAL: Duration = Duration::from_millis(1_200);
/// One polite retry delay after a MusicBrainz HTTP 503.
const MB_RETRY_DELAY: Duration = Duration::from_millis(1_500);
const MB_MAX_BYTES: u64 = 256 * 1024;
const MB_MAX_ENTRIES: usize = 1_024;
const MAX_MB_ALTERNATES: usize = 3;

/// Process-wide pacer guarding outbound HTTP requests to `musicbrainz.org`.
static MB_PACER: LazyLock<AsyncPacer> = LazyLock::new(AsyncPacer::new);

/// Alternative `(artist, title)` credit extracted from an ISRC lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MbCredit {
    pub(crate) artist: String,
    pub(crate) title: String,
}

struct CachedEntry {
    credits: Vec<MbCredit>,
    until: Instant,
}

/// In-memory cache and single-flight coordinator for ISRC lookups.
#[derive(Default)]
pub(crate) struct MusicBrainzCache {
    entries: Arc<Mutex<HashMap<String, CachedEntry>>>,
    flight: SingleFlight<String, Vec<MbCredit>>,
}

impl MusicBrainzCache {
    /// Look up alternative `(artist, title)` credits for a normalized ISRC.
    pub(crate) async fn lookup(&self, ctx: &Ctx, isrc: &str) -> Vec<MbCredit> {
        self.lookup_with(
            ctx,
            isrc,
            &MB_PACER,
            MB_MIN_INTERVAL,
            MB_RETRY_DELAY,
            |ctx, isrc| async move { fetch_isrc(&ctx, &isrc).await },
            |ctx, isrc| async move { deezer::fetch_isrc(&ctx, &isrc).await },
        )
        .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "injectable pacer, intervals and fetchers keep unit tests offline and fast"
    )]
    pub(super) async fn lookup_with<MbFn, MbFut, DzFn, DzFut>(
        &self,
        ctx: &Ctx,
        isrc: &str,
        pacer: &'static AsyncPacer,
        min_interval: Duration,
        retry_delay: Duration,
        mb_fetch: MbFn,
        dz_fetch: DzFn,
    ) -> Vec<MbCredit>
    where
        MbFn: Fn(Ctx, String) -> MbFut + Send + Sync + 'static,
        MbFut: Future<Output = (Vec<MbCredit>, u16)> + Send + 'static,
        DzFn: Fn(Ctx, String) -> DzFut + Send + Sync + 'static,
        DzFut: Future<Output = (Vec<MbCredit>, u16)> + Send + 'static,
    {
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
        let entries = Arc::clone(&self.entries);
        let leader_ctx = ctx.clone();
        let leader_isrc = isrc.to_owned();
        let key = isrc.to_owned();
        self.flight
            .run(ctx, key, move || {
                Box::pin(async move {
                    if let Some(cached) = get_cached_from(&entries, &leader_isrc) {
                        return Ok(cached);
                    }
                    let (mut credits, mut status) = {
                        let _guard = pacer.acquire_spaced(&leader_ctx, min_interval).await;
                        mb_fetch(leader_ctx.clone(), leader_isrc.clone()).await
                    };
                    if status == 503 {
                        leader_ctx.sleep(retry_delay).await;
                        let _guard = pacer.acquire_spaced(&leader_ctx, min_interval).await;
                        (credits, status) = mb_fetch(leader_ctx.clone(), leader_isrc.clone()).await;
                    }
                    log!(
                        leader_ctx,
                        info,
                        FALLBACK_MUSICBRAINZ_LOOKUP,
                        isrc = leader_isrc.as_str(),
                        recordings = credits.len(),
                        cached = false,
                        status = status
                    );
                    let mut from_deezer = false;
                    if (status == 503 || credits.is_empty()) && status != 404 {
                        let (dz_credits, _dz_status) =
                            dz_fetch(leader_ctx.clone(), leader_isrc.clone()).await;
                        if !dz_credits.is_empty() {
                            credits = dz_credits;
                            from_deezer = true;
                        }
                    }
                    let cache_ttl = if from_deezer || status == 404 || !credits.is_empty() {
                        Some(MB_CACHE_TTL)
                    } else if status == 503 {
                        // Never poison the cache with a transient MusicBrainz 503.
                        None
                    } else if status == 200 {
                        Some(MB_CACHE_TTL)
                    } else {
                        Some(MB_ERR_TTL)
                    };
                    if let Some(ttl) = cache_ttl {
                        put_cached_into(&entries, leader_isrc, credits.clone(), ttl);
                    }
                    Ok(credits)
                })
            })
            .await
            .unwrap_or_default()
    }

    fn get_cached(&self, isrc: &str) -> Option<Vec<MbCredit>> {
        get_cached_from(&self.entries, isrc)
    }
}

fn get_cached_from(
    entries: &Mutex<HashMap<String, CachedEntry>>,
    isrc: &str,
) -> Option<Vec<MbCredit>> {
    let now = Instant::now();
    let guard = entries.lock().unwrap_or_else(PoisonError::into_inner);
    guard
        .get(isrc)
        .filter(|entry| now < entry.until)
        .map(|entry| entry.credits.clone())
}

fn put_cached_into(
    entries: &Mutex<HashMap<String, CachedEntry>>,
    isrc: String,
    credits: Vec<MbCredit>,
    ttl: Duration,
) {
    let now = Instant::now();
    let mut guard = entries.lock().unwrap_or_else(PoisonError::into_inner);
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

fn is_valid_isrc(isrc: &str) -> bool {
    isrc.len() == 12 && isrc.bytes().all(|b| b.is_ascii_alphanumeric())
}

async fn fetch_isrc(ctx: &Ctx, isrc: &str) -> (Vec<MbCredit>, u16) {
    let policy = FetchPolicy {
        fetch_hosts: vec![MB_HOST.to_owned()],
        max_redirects: 2,
        max_bytes: MB_MAX_BYTES,
        timeout: MB_TIMEOUT,
        idle_timeout: MB_TIMEOUT,
        ..FetchPolicy::default()
    };
    let Ok(fetcher) = Fetcher::new(policy) else {
        return (Vec::new(), 0);
    };
    let url = format!("https://{MB_HOST}/ws/2/isrc/{isrc}?fmt=json&inc=artist-credits");
    let req = FetchRequest::get(url)
        .with_header("User-Agent", MB_USER_AGENT)
        .with_header("Accept", "application/json");
    let Ok(resp) = fetcher.fetch_bytes(ctx, req).await else {
        return (Vec::new(), 0);
    };
    match resp.status {
        200 => (parse_isrc_recordings(&resp.bytes), 200),
        status => (Vec::new(), status),
    }
}

/// Build alternate [`TrackFacts`] from ISRC credits for cross-script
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
