//! MusicBrainz (`musicbrainz.org/ws/2`) + Cover Art Archive
//! (`coverartarchive.org`) fallback cover art lookup.

use crate::CoverQuery;
use crate::itunes::{UpstreamResult, parse_retry_after};
use crate::log_events::{RATE_LIMITED, UPSTREAM_FAILED};
use crate::normalize::{is_generic_album, primary_artist, score_candidate, strip_edition_noise};
use crate::rate_limit::RateLimiter;
use crate::validate::{validate_and_encode_image, validate_image_url};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use timbre_edge_fetch::{FetchRequest, Fetcher};
use timbre_kernel::{Ctx, log};

/// Default MusicBrainz Web Service v2 base URL.
pub(crate) const DEFAULT_MB_BASE_URL: &str = "https://musicbrainz.org";
/// Default Cover Art Archive base URL.
pub(crate) const DEFAULT_CAA_BASE_URL: &str = "https://coverartarchive.org";
/// Allowed hosts across MusicBrainz API, Cover Art Archive, and Internet Archive CDNs.
pub(crate) const ALLOWED_HOSTS: &[&str] = &[
    "musicbrainz.org",
    "coverartarchive.org",
    "*.coverartarchive.org",
    "archive.org",
    "*.archive.org",
];
/// Minimum similarity score required to accept a MusicBrainz release match.
const MIN_SCORE: u32 = 65;

#[derive(Deserialize)]
struct ReleaseGroupSearch {
    #[serde(default, rename = "release-groups")]
    release_groups: Vec<MbReleaseGroup>,
}

#[derive(Deserialize)]
struct MbReleaseGroup {
    id: Option<String>,
    title: Option<String>,
    #[serde(default, rename = "artist-credit")]
    artist_credit: Vec<MbArtistCredit>,
}

#[derive(Deserialize)]
struct RecordingSearch {
    #[serde(default)]
    recordings: Vec<MbRecording>,
}

#[derive(Deserialize)]
struct MbRecording {
    title: Option<String>,
    #[serde(default, rename = "artist-credit")]
    artist_credit: Vec<MbArtistCredit>,
    #[serde(default)]
    releases: Vec<MbReleaseRef>,
}

#[derive(Deserialize)]
struct MbReleaseRef {
    id: Option<String>,
}

#[derive(Deserialize)]
struct MbArtistCredit {
    name: Option<String>,
    artist: Option<MbArtistName>,
}

#[derive(Deserialize)]
struct MbArtistName {
    name: Option<String>,
}

struct MbContext<'a> {
    ctx: &'a Ctx,
    fetcher: &'a Fetcher,
    limiter: &'a RateLimiter,
    mb_base_url: &'a str,
    caa_base_url: &'a str,
    user_agent: &'a str,
}

enum MbStep {
    Found(Vec<String>),
    NotFound,
    Transient,
}

/// Resolve cover art via MusicBrainz + Cover Art Archive.
///
/// Local tags carrying a MusicBrainz release or release-group MBID hit Cover
/// Art Archive directly without spending a MusicBrainz search call.
pub(crate) async fn resolve(
    ctx: &Ctx,
    fetcher: &Fetcher,
    limiter: &RateLimiter,
    mb_base_url: &str,
    caa_base_url: &str,
    user_agent: &str,
    query: &CoverQuery,
) -> UpstreamResult {
    let mb = MbContext {
        ctx,
        fetcher,
        limiter,
        mb_base_url,
        caa_base_url,
        user_agent,
    };
    if let Some(mbid) = query
        .mb_release_id
        .as_deref()
        .filter(|id| is_valid_mbid(id))
        && let Some(found) = fetch_caa(&mb, "release", mbid).await
    {
        return found;
    }
    if let Some(rgid) = query
        .mb_release_group_id
        .as_deref()
        .filter(|id| is_valid_mbid(id))
        && let Some(found) = fetch_caa(&mb, "release-group", rgid).await
    {
        return found;
    }

    let artist = primary_artist(&query.artist);
    if !is_generic_album(query.album.as_deref())
        && let Some(album) = query.album.as_deref()
    {
        let clean_album = strip_edition_noise(album);
        match search_release_group(&mb, &artist, &clean_album, &query.artist, album).await {
            MbStep::Found(ids) => {
                for id in ids {
                    if let Some(found) = fetch_caa(&mb, "release-group", &id).await {
                        return found;
                    }
                }
            }
            MbStep::NotFound => {}
            MbStep::Transient => return UpstreamResult::TransientError,
        }
    }

    if let Some(title) = query.title.as_deref().filter(|t| !t.trim().is_empty()) {
        let clean_title = strip_edition_noise(title);
        match search_recording_release(&mb, &artist, &clean_title, &query.artist, title).await {
            MbStep::Found(ids) => {
                for id in ids {
                    if let Some(found) = fetch_caa(&mb, "release", &id).await {
                        return found;
                    }
                }
            }
            MbStep::NotFound => {}
            MbStep::Transient => return UpstreamResult::TransientError,
        }
    }

    UpstreamResult::NotFound
}

async fn search_release_group(
    mb: &MbContext<'_>,
    artist: &str,
    clean_album: &str,
    want_artist: &str,
    want_album: &str,
) -> MbStep {
    let lucene = build_lucene("releasegroup", clean_album, artist);
    let Some(bytes) = fetch_mb(mb, "release-group", &lucene).await else {
        return MbStep::Transient;
    };
    let Ok(parsed) = serde_json::from_slice::<ReleaseGroupSearch>(&bytes) else {
        return MbStep::Transient;
    };
    let mut ranked: Vec<(u32, String)> = parsed
        .release_groups
        .into_iter()
        .filter_map(|rg| {
            let id = rg.id.filter(|id| is_valid_mbid(id))?;
            let title = rg.title.as_deref()?;
            let cand_artist = join_artist_credit(&rg.artist_credit);
            let score = score_candidate(want_artist, want_album, &cand_artist, title);
            (score >= MIN_SCORE).then_some((score, id))
        })
        .collect();
    top_ids(&mut ranked)
}

async fn search_recording_release(
    mb: &MbContext<'_>,
    artist: &str,
    clean_title: &str,
    want_artist: &str,
    want_title: &str,
) -> MbStep {
    let lucene = build_lucene("recording", clean_title, artist);
    let Some(bytes) = fetch_mb(mb, "recording", &lucene).await else {
        return MbStep::Transient;
    };
    let Ok(parsed) = serde_json::from_slice::<RecordingSearch>(&bytes) else {
        return MbStep::Transient;
    };
    let mut ranked: Vec<(u32, String)> = parsed
        .recordings
        .into_iter()
        .filter_map(|rec| {
            let title = rec.title.as_deref()?;
            let cand_artist = join_artist_credit(&rec.artist_credit);
            let score = score_candidate(want_artist, want_title, &cand_artist, title);
            if score < MIN_SCORE {
                return None;
            }
            let rel_id = rec
                .releases
                .into_iter()
                .find_map(|r| r.id.filter(|id| is_valid_mbid(id)))?;
            Some((score, rel_id))
        })
        .collect();
    top_ids(&mut ranked)
}

fn top_ids(ranked: &mut Vec<(u32, String)>) -> MbStep {
    ranked.sort_by_key(|a| std::cmp::Reverse(a.0));
    ranked.truncate(2);
    if ranked.is_empty() {
        MbStep::NotFound
    } else {
        MbStep::Found(ranked.drain(..).map(|(_, id)| id).collect())
    }
}

async fn fetch_mb(mb: &MbContext<'_>, endpoint: &str, lucene: &str) -> Option<Vec<u8>> {
    if lucene.is_empty() || !mb.limiter.acquire().await {
        return None;
    }
    let encoded = utf8_percent_encode(lucene, NON_ALPHANUMERIC).to_string();
    let url = format!(
        "{}/ws/2/{endpoint}/?query={encoded}&fmt=json&limit=5",
        mb.mb_base_url.trim_end_matches('/')
    );
    let req = FetchRequest::get(url)
        .with_header("User-Agent", mb.user_agent)
        .with_header("Accept", "application/json");
    let resp = match mb.fetcher.fetch_bytes(mb.ctx, req).await {
        Ok(resp) => resp,
        Err(err) => {
            log!(
                mb.ctx,
                debug,
                UPSTREAM_FAILED,
                provider = "musicbrainz",
                code = err.code().as_str()
            );
            return None;
        }
    };
    if matches!(resp.status, 429 | 503) {
        mb.limiter
            .note_rate_limited(parse_retry_after(&resp.headers))
            .await;
        log!(
            mb.ctx,
            warn,
            RATE_LIMITED,
            provider = "musicbrainz",
            status = resp.status
        );
        return None;
    }
    if resp.status != 200 {
        log!(
            mb.ctx,
            debug,
            UPSTREAM_FAILED,
            provider = "musicbrainz",
            status = resp.status
        );
        return None;
    }
    Some(resp.bytes)
}

async fn fetch_caa(mb: &MbContext<'_>, kind: &str, mbid: &str) -> Option<UpstreamResult> {
    let policy = mb.fetcher.policy();
    // Prefer 1200px (600x600+), fall back to 500px or original front cover.
    for variant in ["front-1200", "front-500", "front"] {
        let raw_url = format!(
            "{}/{kind}/{mbid}/{variant}",
            mb.caa_base_url.trim_end_matches('/')
        );
        let Ok(url) = validate_image_url(&raw_url, &policy.fetch_hosts, policy.allow_http) else {
            return None;
        };
        let req = FetchRequest::get(url.clone())
            .with_header("User-Agent", mb.user_agent)
            .with_header("Accept", "image/jpeg,image/png,image/webp,*/*;q=0.5");
        let Ok(resp) = mb.fetcher.fetch_bytes(mb.ctx, req).await else {
            return Some(UpstreamResult::TransientError);
        };
        if resp.status == 404 {
            return None;
        }
        if matches!(resp.status, 429 | 500..=599) {
            return Some(UpstreamResult::TransientError);
        }
        if resp.status != 200 {
            continue;
        }
        if let Ok(image) = validate_and_encode_image(
            mb.ctx,
            "musicbrainz",
            resp.content_type.as_deref(),
            &resp.bytes,
        ) {
            return Some(UpstreamResult::Found {
                image,
                source_url: url,
            });
        }
    }
    None
}

fn build_lucene(field: &str, target: &str, artist: &str) -> String {
    let clean_target = escape_lucene(target);
    let clean_artist = escape_lucene(artist);
    if clean_target.is_empty() {
        return String::new();
    }
    if clean_artist.is_empty() {
        format!("{field}:\"{clean_target}\"")
    } else {
        format!("{field}:\"{clean_target}\" AND artist:\"{clean_artist}\"")
    }
}

fn escape_lucene(raw: &str) -> String {
    const SPECIAL: &str = "+-&|!(){}[]^\"~*?:\\/";
    let mut out = String::with_capacity(raw.len());
    for ch in raw.trim().chars() {
        out.push(if SPECIAL.contains(ch) { ' ' } else { ch });
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn join_artist_credit(credits: &[MbArtistCredit]) -> String {
    credits
        .iter()
        .filter_map(|c| {
            c.name
                .as_deref()
                .or_else(|| c.artist.as_ref().and_then(|a| a.name.as_deref()))
                .map(str::trim)
                .filter(|n| !n.is_empty())
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Validate a canonical hyphenated UUID (MusicBrainz identifier).
#[must_use]
pub fn is_valid_mbid(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(idx, &b)| {
            if matches!(idx, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}
