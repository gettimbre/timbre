//! `NetEase` Cloud Music (`music.163.com`) fallback client for synced LRC
//! resolution with polite rate limiting, strict duration/metadata matching,
//! and Chinese credit/JSON boilerplate stripping.

use crate::LyricsQuery;
use crate::clean::{filter_netease_lines, strip_netease_json_lines};
use crate::log_events::{RATE_LIMITED, REJECTED, UPSTREAM_FAILED};
use crate::lrc::{
    lrc_language, parse_plain_lyrics, parse_synced_lrc, validate_plain_lines, validate_synced_lines,
};
use crate::lrclib::UpstreamResult;
use crate::matching::{CandidateMeta, score_track_candidate};
use crate::normalize::{primary_artist, strip_edition_noise};
use crate::rate_limit::{RateLimiter, parse_retry_after};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use timbre_edge_fetch::{FetchRequest, Fetcher};
use timbre_kernel::catalog::Lyrics;
use timbre_kernel::{Ctx, log};

/// Default `NetEase` Cloud Music API base URL.
pub(crate) const DEFAULT_BASE_URL: &str = "https://music.163.com";
/// Allowed hosts for `NetEase` Cloud Music API requests.
pub(crate) const ALLOWED_HOSTS: &[&str] = &["music.163.com"];
/// Maximum top-scored search hits fetched for lyrics before giving up.
const MAX_LYRIC_PROBES: usize = 3;

#[derive(Deserialize)]
struct SearchResponse {
    code: Option<i64>,
    result: Option<SearchResult>,
}

#[derive(Deserialize)]
struct SearchResult {
    #[serde(default)]
    songs: Vec<NeteaseSong>,
}

#[derive(Deserialize)]
struct NeteaseSong {
    id: u64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    artists: Vec<NeteaseArtist>,
    album: Option<NeteaseAlbum>,
    duration: Option<u64>,
}

#[derive(Deserialize)]
struct NeteaseArtist {
    #[serde(default)]
    name: String,
    #[serde(default)]
    alias: Vec<String>,
}

#[derive(Deserialize)]
struct NeteaseAlbum {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct LyricResponse {
    code: Option<i64>,
    lrc: Option<LyricBlob>,
    #[serde(default)]
    nolyric: bool,
    #[serde(default)]
    uncollected: bool,
}

#[derive(Deserialize)]
struct LyricBlob {
    lyric: Option<String>,
}

enum StepFetch<T> {
    Ok(T),
    NotFound,
    Transient,
}

/// Search `NetEase` Cloud Music for `query`, fetch synced LRC for the highest
/// matching songs, strip service metadata headers, and validate timestamps.
pub(crate) async fn resolve(
    ctx: &Ctx,
    fetcher: &Fetcher,
    limiter: &RateLimiter,
    base_url: &str,
    user_agent: &str,
    query: &LyricsQuery,
) -> UpstreamResult {
    let artist = primary_artist(&query.artist);
    let clean_title = strip_edition_noise(&query.title);
    let term = build_term(&artist, &clean_title);
    if term.is_empty() {
        return UpstreamResult::NotFound;
    }
    let search_url = format!(
        "{}/api/search/get/web?s={}&type=1&limit=10&offset=0",
        base_url.trim_end_matches('/'),
        utf8_percent_encode(&term, NON_ALPHANUMERIC)
    );
    let resp = match fetch_netease::<SearchResponse>(ctx, fetcher, limiter, user_agent, &search_url)
        .await
    {
        StepFetch::Ok(resp) => resp,
        StepFetch::NotFound => return UpstreamResult::NotFound,
        StepFetch::Transient => return UpstreamResult::TransientError,
    };

    let songs = resp.result.map_or_else(Vec::new, |r| r.songs);
    let ranked = rank_songs(query, &songs);
    let mut had_transient = false;
    let mut plain_fallback: Option<Lyrics> = None;

    for song_id in ranked.into_iter().take(MAX_LYRIC_PROBES) {
        match probe_song_lyrics(ctx, fetcher, limiter, base_url, user_agent, query, song_id).await {
            ProbeOutcome::Synced(lyrics) => {
                return UpstreamResult::Found {
                    lyrics,
                    had_transient,
                };
            }
            ProbeOutcome::Plain(lyrics) => {
                if plain_fallback.is_none() {
                    plain_fallback = Some(lyrics);
                }
            }
            ProbeOutcome::Miss => {}
            ProbeOutcome::Transient => had_transient = true,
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

enum ProbeOutcome {
    Synced(Lyrics),
    Plain(Lyrics),
    Miss,
    Transient,
}

fn rank_songs(query: &LyricsQuery, songs: &[NeteaseSong]) -> Vec<u64> {
    let mut ranked: Vec<(u32, u64, u64)> = Vec::new();
    for song in songs {
        let Some(score) = score_song(query, song) else {
            continue;
        };
        let dur_diff = match (
            query.duration_ms.filter(|&d| d > 0),
            song.duration.filter(|&d| d > 0),
        ) {
            (Some(w), Some(c)) => w.abs_diff(c),
            _ => u64::MAX / 2,
        };
        ranked.push((score, dur_diff, song.id));
    }
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    ranked.into_iter().map(|(_, _, id)| id).collect()
}

async fn probe_song_lyrics(
    ctx: &Ctx,
    fetcher: &Fetcher,
    limiter: &RateLimiter,
    base_url: &str,
    user_agent: &str,
    query: &LyricsQuery,
    song_id: u64,
) -> ProbeOutcome {
    let lyric_url = format!(
        "{}/api/song/lyric?id={song_id}&lv=1&kv=1&tv=-1",
        base_url.trim_end_matches('/')
    );
    let lyric_resp =
        match fetch_netease::<LyricResponse>(ctx, fetcher, limiter, user_agent, &lyric_url).await {
            StepFetch::Ok(r) => r,
            StepFetch::NotFound => return ProbeOutcome::Miss,
            StepFetch::Transient => return ProbeOutcome::Transient,
        };
    if lyric_resp.nolyric || lyric_resp.uncollected {
        return ProbeOutcome::Miss;
    }
    let Some(raw) = lyric_resp
        .lrc
        .and_then(|blob| blob.lyric)
        .filter(|s| !s.trim().is_empty())
    else {
        return ProbeOutcome::Miss;
    };

    let cleaned_raw = strip_netease_json_lines(&raw);
    let mut timed = parse_synced_lrc(&cleaned_raw);
    if !timed.is_empty() {
        filter_netease_lines(&mut timed);
        if validate_synced_lines(&timed, query.duration_ms) {
            return ProbeOutcome::Synced(Lyrics {
                language: lrc_language(&cleaned_raw),
                description: None,
                synced: true,
                lines: timed,
            });
        }
        log!(
            ctx,
            debug,
            REJECTED,
            provider = "netease",
            reason = "invalid_synced_lrc"
        );
        return ProbeOutcome::Miss;
    }

    let mut plain = parse_plain_lyrics(&cleaned_raw);
    filter_netease_lines(&mut plain);
    if validate_plain_lines(&plain) {
        return ProbeOutcome::Plain(Lyrics {
            language: None,
            description: None,
            synced: false,
            lines: plain,
        });
    }
    ProbeOutcome::Miss
}

fn score_song(query: &LyricsQuery, song: &NeteaseSong) -> Option<u32> {
    let combined_artist: String = song
        .artists
        .iter()
        .map(|a| a.name.as_str())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    let mut aliases: Vec<String> = Vec::new();
    for artist in &song.artists {
        if !artist.name.is_empty() {
            aliases.push(artist.name.clone());
        }
        for alias in &artist.alias {
            if !alias.is_empty() {
                aliases.push(alias.clone());
            }
        }
    }
    score_track_candidate(
        &query.artist,
        &query.title,
        query.album.as_deref(),
        query.duration_ms,
        CandidateMeta {
            artist: &combined_artist,
            artist_aliases: &aliases,
            title: &song.name,
            album: song.album.as_ref().map(|a| a.name.as_str()),
            duration_ms: song.duration,
        },
    )
}

fn build_term(artist: &str, title: &str) -> String {
    let a = artist.trim();
    let t = title.trim();
    if a.is_empty() {
        t.to_owned()
    } else if t.is_empty() {
        a.to_owned()
    } else {
        format!("{a} {t}")
    }
}

async fn fetch_netease<T: NeteaseCoded + serde::de::DeserializeOwned>(
    ctx: &Ctx,
    fetcher: &Fetcher,
    limiter: &RateLimiter,
    user_agent: &str,
    url: &str,
) -> StepFetch<T> {
    if !limiter.acquire().await {
        return StepFetch::Transient;
    }
    let req = FetchRequest::get(url)
        .with_header("User-Agent", user_agent)
        .with_header("Referer", "https://music.163.com/")
        .with_header("Accept", "application/json");
    let resp = match fetcher.fetch_bytes(ctx, req).await {
        Ok(resp) => resp,
        Err(err) => {
            log!(
                ctx,
                debug,
                UPSTREAM_FAILED,
                provider = "netease",
                code = err.code().as_str()
            );
            return StepFetch::Transient;
        }
    };
    if matches!(resp.status, 429 | 503) {
        let retry = parse_retry_after(&resp.headers);
        limiter.note_rate_limited(retry).await;
        log!(
            ctx,
            warn,
            RATE_LIMITED,
            provider = "netease",
            status = resp.status
        );
        return StepFetch::Transient;
    }
    if resp.status == 404 {
        return StepFetch::NotFound;
    }
    if resp.status != 200 {
        log!(
            ctx,
            debug,
            UPSTREAM_FAILED,
            provider = "netease",
            status = resp.status
        );
        return StepFetch::Transient;
    }
    let Ok(parsed) = serde_json::from_slice::<T>(&resp.bytes) else {
        log!(
            ctx,
            debug,
            UPSTREAM_FAILED,
            provider = "netease",
            reason = "invalid_json"
        );
        return StepFetch::Transient;
    };
    if let Some(code) = parsed.api_code()
        && code != 200
    {
        if matches!(code, -460 | 406 | 429 | 503) {
            limiter.note_rate_limited(None).await;
            log!(
                ctx,
                warn,
                RATE_LIMITED,
                provider = "netease",
                api_code = code
            );
        } else {
            log!(
                ctx,
                debug,
                UPSTREAM_FAILED,
                provider = "netease",
                api_code = code
            );
        }
        return StepFetch::Transient;
    }
    StepFetch::Ok(parsed)
}

trait NeteaseCoded {
    fn api_code(&self) -> Option<i64>;
}

impl NeteaseCoded for SearchResponse {
    fn api_code(&self) -> Option<i64> {
        self.code
    }
}

impl NeteaseCoded for LyricResponse {
    fn api_code(&self) -> Option<i64> {
        self.code
    }
}
