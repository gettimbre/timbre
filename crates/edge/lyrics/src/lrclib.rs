//! LRCLIB (`https://lrclib.net`) client with `/api/get` exact lookup,
//! `/api/search` fallback, strict duration matching (+/-2.5s), and hard
//! synced-over-plain priority.

use crate::LyricsQuery;
use crate::log_events::{RATE_LIMITED, REJECTED, UPSTREAM_FAILED};
use crate::lrc::{build_plain_lyrics, build_synced_lyrics};
use crate::matching::{CandidateMeta, score_track_candidate};
use crate::normalize::{is_generic_album, primary_artist, strip_edition_noise};
use crate::rate_limit::{RateLimiter, parse_retry_after};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use timbre_edge_fetch::{FetchRequest, Fetcher};
use timbre_kernel::catalog::Lyrics;
use timbre_kernel::{Ctx, log};

/// Default LRCLIB API base URL.
pub(crate) const DEFAULT_BASE_URL: &str = "https://lrclib.net";
/// Allowed hosts for LRCLIB requests.
pub(crate) const ALLOWED_HOSTS: &[&str] = &["lrclib.net"];

#[derive(Deserialize)]
struct LrclibRecord {
    #[serde(rename = "trackName")]
    track_name: Option<String>,
    #[serde(rename = "artistName")]
    artist_name: Option<String>,
    #[serde(rename = "albumName")]
    album_name: Option<String>,
    duration: Option<f64>,
    #[serde(default)]
    instrumental: bool,
    #[serde(rename = "syncedLyrics")]
    synced_lyrics: Option<String>,
    #[serde(rename = "plainLyrics")]
    plain_lyrics: Option<String>,
}

/// Outcome of querying one external lyrics provider.
pub(crate) enum UpstreamResult {
    /// Validated lyrics were found (`synced` preferred over plain).
    Found {
        /// Validated lyrics payload.
        lyrics: Lyrics,
        /// `true` if a secondary step failed transiently while falling back.
        had_transient: bool,
    },
    /// Upstream answered cleanly with no confident match.
    NotFound,
    /// Upstream failed transiently (429/5xx/network/timeout) and must not be
    /// placed into the negative cache.
    TransientError,
}

enum FetchJson<T> {
    Ok(T),
    NotFound,
    Transient,
}

struct LrclibClient<'a> {
    ctx: &'a Ctx,
    fetcher: &'a Fetcher,
    limiter: &'a RateLimiter,
    base_url: &'a str,
    user_agent: &'a str,
}

/// Query LRCLIB `/api/get` first, then `/api/search` whenever `/api/get` did
/// not yield validated synced lyrics.
pub(crate) async fn resolve(
    ctx: &Ctx,
    fetcher: &Fetcher,
    limiter: &RateLimiter,
    base_url: &str,
    user_agent: &str,
    query: &LyricsQuery,
) -> UpstreamResult {
    let client = LrclibClient {
        ctx,
        fetcher,
        limiter,
        base_url: base_url.trim_end_matches('/'),
        user_agent,
    };
    let mut had_transient = false;
    let mut plain_fallback: Option<Lyrics> = None;

    if let Some(dur_secs) = duration_secs(query.duration_ms)
        && !query.artist.trim().is_empty()
        && !query.title.trim().is_empty()
    {
        let url = build_get_url(client.base_url, query, dur_secs);
        match client.fetch_json::<LrclibRecord>(&url).await {
            FetchJson::Ok(record) => {
                if let Some(lyrics) = accept_record(ctx, query, &record, true) {
                    return UpstreamResult::Found {
                        lyrics,
                        had_transient: false,
                    };
                }
                plain_fallback = accept_record(ctx, query, &record, false);
            }
            FetchJson::NotFound => {}
            FetchJson::Transient => had_transient = true,
        }
    }

    let artist = primary_artist(&query.artist);
    let clean_title = strip_edition_noise(&query.title);
    let mut urls = Vec::new();
    if !clean_title.trim().is_empty() {
        urls.push(build_structured_search_url(
            client.base_url,
            &clean_title,
            &artist,
        ));
    }
    let free_q = match (artist.trim(), clean_title.trim()) {
        ("", t) => t.to_owned(),
        (a, "") => a.to_owned(),
        (a, t) => format!("{a} {t}"),
    };
    if !free_q.is_empty() {
        urls.push(format!(
            "{}/api/search?q={}",
            client.base_url,
            encode_param(&free_q)
        ));
    }

    for (idx, url) in urls.iter().enumerate() {
        if idx > 0 && plain_fallback.is_some() {
            break;
        }
        match client.fetch_json::<Vec<LrclibRecord>>(url).await {
            FetchJson::Ok(records) => {
                let (synced, plain) = pick_best_from_records(ctx, query, &records);
                if let Some(lyrics) = synced {
                    return UpstreamResult::Found {
                        lyrics,
                        had_transient,
                    };
                }
                if plain_fallback.is_none() {
                    plain_fallback = plain;
                }
                if idx == 0 && !records.is_empty() {
                    break;
                }
            }
            FetchJson::NotFound => {}
            FetchJson::Transient => had_transient = true,
        }
    }

    if let Some(lyrics) = plain_fallback {
        return UpstreamResult::Found {
            lyrics,
            had_transient,
        };
    }
    if had_transient {
        UpstreamResult::TransientError
    } else {
        UpstreamResult::NotFound
    }
}

impl LrclibClient<'_> {
    async fn fetch_json<T: serde::de::DeserializeOwned>(&self, url: &str) -> FetchJson<T> {
        if !self.limiter.acquire().await {
            return FetchJson::Transient;
        }
        let req = FetchRequest::get(url)
            .with_header("User-Agent", self.user_agent)
            .with_header("Accept", "application/json");
        let resp = match self.fetcher.fetch_bytes(self.ctx, req).await {
            Ok(resp) => resp,
            Err(err) => {
                log!(
                    self.ctx,
                    debug,
                    UPSTREAM_FAILED,
                    provider = "lrclib",
                    code = err.code().as_str()
                );
                return FetchJson::Transient;
            }
        };
        if matches!(resp.status, 429 | 503) {
            let retry = parse_retry_after(&resp.headers);
            self.limiter.note_rate_limited(retry).await;
            log!(
                self.ctx,
                warn,
                RATE_LIMITED,
                provider = "lrclib",
                status = resp.status
            );
            return FetchJson::Transient;
        }
        if matches!(resp.status, 400 | 404) {
            return FetchJson::NotFound;
        }
        if resp.status != 200 {
            log!(
                self.ctx,
                debug,
                UPSTREAM_FAILED,
                provider = "lrclib",
                status = resp.status
            );
            return FetchJson::Transient;
        }
        if let Ok(parsed) = serde_json::from_slice::<T>(&resp.bytes) {
            FetchJson::Ok(parsed)
        } else {
            log!(
                self.ctx,
                debug,
                UPSTREAM_FAILED,
                provider = "lrclib",
                reason = "invalid_json"
            );
            FetchJson::Transient
        }
    }
}

fn pick_best_from_records(
    ctx: &Ctx,
    query: &LyricsQuery,
    records: &[LrclibRecord],
) -> (Option<Lyrics>, Option<Lyrics>) {
    let mut best_synced: Option<(u32, u64, Lyrics)> = None;
    let mut best_plain: Option<(u32, u64, Lyrics)> = None;

    for record in records {
        if record.instrumental
            && record
                .synced_lyrics
                .as_deref()
                .unwrap_or("")
                .trim()
                .is_empty()
            && record
                .plain_lyrics
                .as_deref()
                .unwrap_or("")
                .trim()
                .is_empty()
        {
            continue;
        }
        let Some(score) = score_record(query, record) else {
            continue;
        };
        let dur_diff = duration_diff(query.duration_ms, record_duration_ms(record));
        if let Some(raw_synced) = record
            .synced_lyrics
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            if let Some(lyrics) = build_synced_lyrics(raw_synced, query.duration_ms) {
                update_best(&mut best_synced, score, dur_diff, lyrics);
                continue;
            }
            log!(
                ctx,
                debug,
                REJECTED,
                provider = "lrclib",
                reason = "invalid_synced_lrc"
            );
        }
        if let Some(raw_plain) = record
            .plain_lyrics
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            && let Some(lyrics) = build_plain_lyrics(raw_plain)
        {
            update_best(&mut best_plain, score, dur_diff, lyrics);
        }
    }
    (
        best_synced.map(|(_, _, l)| l),
        best_plain.map(|(_, _, l)| l),
    )
}

fn update_best(slot: &mut Option<(u32, u64, Lyrics)>, score: u32, dur_diff: u64, lyrics: Lyrics) {
    let beats = slot
        .as_ref()
        .is_none_or(|(ps, pd, _)| score > *ps || (score == *ps && dur_diff < *pd));
    if beats {
        *slot = Some((score, dur_diff, lyrics));
    }
}

fn accept_record(
    ctx: &Ctx,
    query: &LyricsQuery,
    record: &LrclibRecord,
    want_synced: bool,
) -> Option<Lyrics> {
    score_record(query, record)?;
    if want_synced {
        let raw = record.synced_lyrics.as_deref()?.trim();
        let parsed = (!raw.is_empty()).then(|| build_synced_lyrics(raw, query.duration_ms))?;
        if parsed.is_none() {
            log!(
                ctx,
                debug,
                REJECTED,
                provider = "lrclib",
                reason = "invalid_synced_lrc"
            );
        }
        parsed
    } else {
        let raw = record.plain_lyrics.as_deref()?.trim();
        (!raw.is_empty()).then(|| build_plain_lyrics(raw))?
    }
}

fn score_record(query: &LyricsQuery, record: &LrclibRecord) -> Option<u32> {
    score_track_candidate(
        &query.artist,
        &query.title,
        query.album.as_deref(),
        query.duration_ms,
        CandidateMeta {
            artist: record.artist_name.as_deref().unwrap_or_default(),
            artist_aliases: &[],
            title: record.track_name.as_deref().unwrap_or_default(),
            album: record.album_name.as_deref(),
            duration_ms: record_duration_ms(record),
        },
    )
}

fn record_duration_ms(record: &LrclibRecord) -> Option<u64> {
    let secs = record.duration?;
    if !secs.is_finite() || secs <= 0.0 || secs > 86_400.0 {
        return None;
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "duration seconds are verified finite and bounded within (0, 86400]"
    )]
    Some((secs * 1_000.0).round() as u64)
}

fn duration_diff(want: Option<u64>, cand: Option<u64>) -> u64 {
    match (want.filter(|&d| d > 0), cand.filter(|&d| d > 0)) {
        (Some(w), Some(c)) => w.abs_diff(c),
        _ => u64::MAX / 2,
    }
}

fn duration_secs(duration_ms: Option<u64>) -> Option<u64> {
    let ms = duration_ms.filter(|&d| d > 0)?;
    Some(ms.saturating_add(500) / 1_000)
}

fn build_get_url(base_url: &str, query: &LyricsQuery, dur_secs: u64) -> String {
    let mut url = format!(
        "{base_url}/api/get?track_name={}&artist_name={}&duration={dur_secs}",
        encode_param(query.title.trim()),
        encode_param(&primary_artist(&query.artist))
    );
    if !is_generic_album(query.album.as_deref())
        && let Some(album) = query.album.as_deref().map(str::trim)
    {
        url.push_str("&album_name=");
        url.push_str(&encode_param(album));
    }
    url
}

fn build_structured_search_url(base_url: &str, title: &str, artist: &str) -> String {
    let mut url = format!(
        "{base_url}/api/search?track_name={}",
        encode_param(title.trim())
    );
    if !artist.trim().is_empty() {
        url.push_str("&artist_name=");
        url.push_str(&encode_param(artist.trim()));
    }
    url
}

fn encode_param(value: &str) -> String {
    utf8_percent_encode(value, NON_ALPHANUMERIC).to_string()
}
