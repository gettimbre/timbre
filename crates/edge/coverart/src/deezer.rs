//! Deezer Public API (`api.deezer.com/search`) cover art lookup preferring
//! 1000x1000 `cover_xl` with `cover_big` fallback and empty-cover filtering.

use crate::CoverQuery;
use crate::itunes::{UpstreamResult, build_term, parse_retry_after};
use crate::log_events::{RATE_LIMITED, UPSTREAM_FAILED};
use crate::normalize::{is_generic_album, primary_artist, score_candidate, strip_edition_noise};
use crate::rate_limit::RateLimiter;
use crate::validate::{validate_and_encode_image, validate_image_url};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use timbre_edge_fetch::{FetchRequest, Fetcher};
use timbre_kernel::{Ctx, log};

/// Default Deezer Public API base URL.
pub(crate) const DEFAULT_BASE_URL: &str = "https://api.deezer.com";
/// Allowed hosts for Deezer API and CDN artwork.
pub(crate) const ALLOWED_HOSTS: &[&str] = &["api.deezer.com", "*.dzcdn.net", "*.deezer.com"];
/// Deezer returns the MD5 hash of the empty string for albums without artwork.
const EMPTY_COVER_HASH: &str = "d41d8cd98f00b204e9800998ecf8427e";
/// Minimum similarity score required to accept a Deezer match.
const MIN_SCORE: u32 = 62;

#[derive(Deserialize)]
struct ApiError {
    code: Option<u32>,
}

#[derive(Deserialize)]
struct AlbumSearchResponse {
    #[serde(default)]
    data: Vec<AlbumItem>,
    error: Option<ApiError>,
}

#[derive(Deserialize)]
struct AlbumItem {
    title: Option<String>,
    cover_xl: Option<String>,
    cover_big: Option<String>,
    artist: Option<ArtistItem>,
}

#[derive(Deserialize)]
struct TrackSearchResponse {
    #[serde(default)]
    data: Vec<TrackItem>,
    error: Option<ApiError>,
}

#[derive(Deserialize)]
struct TrackItem {
    title: Option<String>,
    artist: Option<ArtistItem>,
    album: Option<TrackAlbum>,
}

#[derive(Deserialize)]
struct TrackAlbum {
    title: Option<String>,
    cover_xl: Option<String>,
    cover_big: Option<String>,
}

#[derive(Deserialize)]
struct ArtistItem {
    name: Option<String>,
}

/// Query Deezer Public API for `query`, download the highest-resolution cover
/// (`cover_xl` 1000x1000, falling back to `cover_big` 500x500), and validate.
pub(crate) async fn resolve(
    ctx: &Ctx,
    fetcher: &Fetcher,
    limiter: &RateLimiter,
    base_url: &str,
    user_agent: &str,
    query: &CoverQuery,
) -> UpstreamResult {
    let artist = primary_artist(&query.artist);
    let has_real_album = !is_generic_album(query.album.as_deref());

    if has_real_album && let Some(album) = query.album.as_deref() {
        let clean_album = strip_edition_noise(album);
        let term = build_term(&artist, &clean_album);
        match search_album(
            ctx,
            fetcher,
            limiter,
            base_url,
            user_agent,
            &term,
            &query.artist,
            album,
        )
        .await
        {
            Step::Candidate(url) => {
                if let Some(found) = download_cover(ctx, fetcher, user_agent, &url).await {
                    return found;
                }
            }
            Step::NotFound => {}
            Step::Transient => return UpstreamResult::TransientError,
        }
    }

    if let Some(title) = query.title.as_deref().filter(|t| !t.trim().is_empty()) {
        let clean_title = strip_edition_noise(title);
        let term = build_term(&artist, &clean_title);
        match search_track(
            ctx,
            fetcher,
            limiter,
            base_url,
            user_agent,
            &term,
            &query.artist,
            title,
        )
        .await
        {
            Step::Candidate(url) => {
                if let Some(found) = download_cover(ctx, fetcher, user_agent, &url).await {
                    return found;
                }
            }
            Step::NotFound => {}
            Step::Transient => return UpstreamResult::TransientError,
        }
    }

    UpstreamResult::NotFound
}

enum Step {
    Candidate(String),
    NotFound,
    Transient,
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal search helper threading shared fetcher, limiter, and target metadata"
)]
async fn search_album(
    ctx: &Ctx,
    fetcher: &Fetcher,
    limiter: &RateLimiter,
    base_url: &str,
    user_agent: &str,
    term: &str,
    want_artist: &str,
    want_album: &str,
) -> Step {
    let Some(bytes) = fetch_json(ctx, fetcher, limiter, base_url, user_agent, "album", term).await
    else {
        return Step::Transient;
    };
    let Ok(parsed) = serde_json::from_slice::<AlbumSearchResponse>(&bytes) else {
        return Step::Transient;
    };
    if let Some(err) = parsed.error {
        if err.code == Some(4) {
            limiter.note_rate_limited(None).await;
            log!(
                ctx,
                warn,
                RATE_LIMITED,
                provider = "deezer",
                quota_code = 4_u32
            );
        }
        return Step::Transient;
    }
    let mut best: Option<(u32, String)> = None;
    for item in parsed.data {
        let (Some(cand_title), Some(cand_artist)) = (
            item.title.as_deref(),
            item.artist.as_ref().and_then(|a| a.name.as_deref()),
        ) else {
            continue;
        };
        let Some(url) = pick_cover_url(item.cover_xl.as_deref(), item.cover_big.as_deref()) else {
            continue;
        };
        let score = score_candidate(want_artist, want_album, cand_artist, cand_title);
        if score >= MIN_SCORE && best.as_ref().is_none_or(|(prev, _)| score > *prev) {
            best = Some((score, url));
        }
    }
    match best {
        Some((_, url)) => Step::Candidate(url),
        None => Step::NotFound,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal search helper threading shared fetcher, limiter, and target metadata"
)]
async fn search_track(
    ctx: &Ctx,
    fetcher: &Fetcher,
    limiter: &RateLimiter,
    base_url: &str,
    user_agent: &str,
    term: &str,
    want_artist: &str,
    want_title: &str,
) -> Step {
    let Some(bytes) = fetch_json(ctx, fetcher, limiter, base_url, user_agent, "track", term).await
    else {
        return Step::Transient;
    };
    let Ok(parsed) = serde_json::from_slice::<TrackSearchResponse>(&bytes) else {
        return Step::Transient;
    };
    if let Some(err) = parsed.error {
        if err.code == Some(4) {
            limiter.note_rate_limited(None).await;
            log!(
                ctx,
                warn,
                RATE_LIMITED,
                provider = "deezer",
                quota_code = 4_u32
            );
        }
        return Step::Transient;
    }
    let mut best: Option<(u32, String)> = None;
    for item in parsed.data {
        let (Some(cand_title), Some(cand_artist), Some(album)) = (
            item.title.as_deref(),
            item.artist.as_ref().and_then(|a| a.name.as_deref()),
            item.album.as_ref(),
        ) else {
            continue;
        };
        let Some(url) = pick_cover_url(album.cover_xl.as_deref(), album.cover_big.as_deref())
        else {
            continue;
        };
        let mut score = score_candidate(want_artist, want_title, cand_artist, cand_title);
        if let Some(alb_title) = album.title.as_deref() {
            score = score.max(score_candidate(
                want_artist,
                want_title,
                cand_artist,
                alb_title,
            ));
        }
        if score >= MIN_SCORE && best.as_ref().is_none_or(|(prev, _)| score > *prev) {
            best = Some((score, url));
        }
    }
    match best {
        Some((_, url)) => Step::Candidate(url),
        None => Step::NotFound,
    }
}

async fn fetch_json(
    ctx: &Ctx,
    fetcher: &Fetcher,
    limiter: &RateLimiter,
    base_url: &str,
    user_agent: &str,
    endpoint: &str,
    term: &str,
) -> Option<Vec<u8>> {
    if term.trim().is_empty() || !limiter.acquire().await {
        return None;
    }
    let encoded = utf8_percent_encode(term, NON_ALPHANUMERIC).to_string();
    let url = format!(
        "{}/search/{endpoint}?q={encoded}&limit=8",
        base_url.trim_end_matches('/')
    );
    let req = FetchRequest::get(url)
        .with_header("User-Agent", user_agent)
        .with_header("Accept", "application/json");
    let resp = match fetcher.fetch_bytes(ctx, req).await {
        Ok(resp) => resp,
        Err(err) => {
            log!(
                ctx,
                debug,
                UPSTREAM_FAILED,
                provider = "deezer",
                code = err.code().as_str()
            );
            return None;
        }
    };
    if matches!(resp.status, 429 | 503) {
        limiter
            .note_rate_limited(parse_retry_after(&resp.headers))
            .await;
        log!(
            ctx,
            warn,
            RATE_LIMITED,
            provider = "deezer",
            status = resp.status
        );
        return None;
    }
    if resp.status != 200 {
        log!(
            ctx,
            debug,
            UPSTREAM_FAILED,
            provider = "deezer",
            status = resp.status
        );
        return None;
    }
    Some(resp.bytes)
}

async fn download_cover(
    ctx: &Ctx,
    fetcher: &Fetcher,
    user_agent: &str,
    raw_url: &str,
) -> Option<UpstreamResult> {
    let policy = fetcher.policy();
    let url = validate_image_url(raw_url, &policy.fetch_hosts, policy.allow_http).ok()?;
    let req = FetchRequest::get(url.clone())
        .with_header("User-Agent", user_agent)
        .with_header("Accept", "image/jpeg,image/png,image/webp,*/*;q=0.5");
    let resp = fetcher.fetch_bytes(ctx, req).await.ok()?;
    if resp.status != 200 {
        return None;
    }
    let image =
        validate_and_encode_image(ctx, "deezer", resp.content_type.as_deref(), &resp.bytes).ok()?;
    Some(UpstreamResult::Found {
        image,
        source_url: url,
    })
}

/// Select `cover_xl` (1000x1000) or `cover_big` (500x500), rejecting empty
/// placeholder URLs emitted by Deezer for unillustrated releases.
#[must_use]
pub fn pick_cover_url(cover_xl: Option<&str>, cover_big: Option<&str>) -> Option<String> {
    for candidate in [cover_xl, cover_big].into_iter().flatten() {
        let trimmed = candidate.trim();
        if trimmed.is_empty() || trimmed.contains(EMPTY_COVER_HASH) || trimmed.contains("/cover//")
        {
            continue;
        }
        return Some(trimmed.to_owned());
    }
    None
}
