//! iTunes Search API (`itunes.apple.com/search`) cover art lookup with
//! 600x600+ artwork URL upgrading and match scoring.

use crate::CoverQuery;
use crate::log_events::{RATE_LIMITED, UPSTREAM_FAILED};
use crate::normalize::{is_generic_album, primary_artist, score_candidate, strip_edition_noise};
use crate::rate_limit::RateLimiter;
use crate::validate::{ValidatedImage, validate_and_encode_image, validate_image_url};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use std::time::Duration;
use timbre_edge_fetch::{FetchRequest, Fetcher};
use timbre_kernel::{Ctx, log};

/// Default iTunes Search API base URL.
pub(crate) const DEFAULT_BASE_URL: &str = "https://itunes.apple.com";
/// Allowed hosts for iTunes Search API queries and Apple CDN cover art.
pub(crate) const ALLOWED_HOSTS: &[&str] = &["itunes.apple.com", "*.mzstatic.com"];
/// Minimum similarity score required to accept an iTunes match.
const MIN_SCORE: u32 = 62;

#[derive(Deserialize)]
struct SearchResponse {
    #[serde(default)]
    results: Vec<SearchResult>,
}

#[derive(Deserialize)]
struct SearchResult {
    #[serde(rename = "artistName")]
    artist_name: Option<String>,
    #[serde(rename = "collectionName")]
    collection_name: Option<String>,
    #[serde(rename = "trackName")]
    track_name: Option<String>,
    #[serde(rename = "artworkUrl100")]
    artwork_url_100: Option<String>,
    #[serde(rename = "artworkUrl60")]
    artwork_url_60: Option<String>,
}

/// Outcome of querying one upstream provider.
pub(crate) enum UpstreamResult {
    /// Confident match found and validated.
    Found {
        /// Validated JPEG cover bytes and metadata.
        image: ValidatedImage,
        /// Final image URL fetched from upstream.
        source_url: String,
    },
    /// Upstream answered cleanly with no confident match.
    NotFound,
    /// Upstream failed transiently or was rate-limited.
    TransientError,
}

/// Query iTunes Search API for `query`, download the best 600x600+ artwork,
/// and validate the resulting image.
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
        match search_and_pick(
            ctx,
            fetcher,
            limiter,
            base_url,
            user_agent,
            &term,
            "album",
            &query.artist,
            album,
            false,
        )
        .await
        {
            SearchStep::Candidate(url) => {
                if let Some(found) = download_cover(ctx, fetcher, user_agent, &url).await {
                    return found;
                }
            }
            SearchStep::NotFound => {}
            SearchStep::Transient => return UpstreamResult::TransientError,
        }
    }

    if let Some(title) = query.title.as_deref().filter(|t| !t.trim().is_empty()) {
        let clean_title = strip_edition_noise(title);
        let term = build_term(&artist, &clean_title);
        match search_and_pick(
            ctx,
            fetcher,
            limiter,
            base_url,
            user_agent,
            &term,
            "song",
            &query.artist,
            title,
            true,
        )
        .await
        {
            SearchStep::Candidate(url) => {
                if let Some(found) = download_cover(ctx, fetcher, user_agent, &url).await {
                    return found;
                }
            }
            SearchStep::NotFound => {}
            SearchStep::Transient => return UpstreamResult::TransientError,
        }
    }

    UpstreamResult::NotFound
}

enum SearchStep {
    Candidate(String),
    NotFound,
    Transient,
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal search helper threading shared fetcher, limiter, and target metadata"
)]
async fn search_and_pick(
    ctx: &Ctx,
    fetcher: &Fetcher,
    limiter: &RateLimiter,
    base_url: &str,
    user_agent: &str,
    term: &str,
    entity: &str,
    want_artist: &str,
    want_name: &str,
    is_song: bool,
) -> SearchStep {
    if term.trim().is_empty() {
        return SearchStep::NotFound;
    }
    if !limiter.acquire().await {
        return SearchStep::Transient;
    }
    let encoded = utf8_percent_encode(term, NON_ALPHANUMERIC).to_string();
    let url = format!(
        "{}/search?term={encoded}&media=music&entity={entity}&limit=8",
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
                provider = "itunes",
                code = err.code().as_str()
            );
            return SearchStep::Transient;
        }
    };
    if matches!(resp.status, 403 | 429 | 503) {
        let retry = parse_retry_after(&resp.headers);
        limiter.note_rate_limited(retry).await;
        log!(
            ctx,
            warn,
            RATE_LIMITED,
            provider = "itunes",
            status = resp.status
        );
        return SearchStep::Transient;
    }
    if resp.status != 200 {
        log!(
            ctx,
            debug,
            UPSTREAM_FAILED,
            provider = "itunes",
            status = resp.status
        );
        return SearchStep::Transient;
    }
    let Ok(parsed) = serde_json::from_slice::<SearchResponse>(&resp.bytes) else {
        log!(
            ctx,
            debug,
            UPSTREAM_FAILED,
            provider = "itunes",
            reason = "invalid_json"
        );
        return SearchStep::Transient;
    };

    let mut best: Option<(u32, String)> = None;
    for item in parsed.results {
        let Some(cand_artist) = item.artist_name.as_deref() else {
            continue;
        };
        let cand_name = if is_song {
            item.track_name
                .as_deref()
                .or(item.collection_name.as_deref())
        } else {
            item.collection_name
                .as_deref()
                .or(item.track_name.as_deref())
        };
        let Some(cand_name) = cand_name else {
            continue;
        };
        let Some(raw_art) = item
            .artwork_url_100
            .as_deref()
            .or(item.artwork_url_60.as_deref())
        else {
            continue;
        };
        let score = score_candidate(want_artist, want_name, cand_artist, cand_name);
        if score < MIN_SCORE {
            continue;
        }
        let upgraded = upgrade_artwork_url(raw_art);
        if best.as_ref().is_none_or(|(prev, _)| score > *prev) {
            best = Some((score, upgraded));
        }
    }

    match best {
        Some((_, url)) => SearchStep::Candidate(url),
        None => SearchStep::NotFound,
    }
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
        validate_and_encode_image(ctx, "itunes", resp.content_type.as_deref(), &resp.bytes).ok()?;
    Some(UpstreamResult::Found {
        image,
        source_url: url,
    })
}

/// Upgrade an iTunes thumbnail URL (`100x100bb.jpg` / `60x60bb.jpg`) to
/// `600x600bb.jpg` for crisp cover art without exceeding bandwidth budgets.
#[must_use]
pub fn upgrade_artwork_url(raw: &str) -> String {
    for pattern in ["100x100bb", "60x60bb", "100x100", "60x60"] {
        if let Some(pos) = raw.rfind(pattern)
            && let (Some(head), Some(tail)) = (raw.get(..pos), raw.get(pos + pattern.len()..))
        {
            return format!("{head}600x600bb{tail}");
        }
    }
    raw.to_owned()
}

pub(crate) fn build_term(artist: &str, target: &str) -> String {
    let a = artist.trim();
    let t = target.trim();
    if a.is_empty() {
        t.to_owned()
    } else if t.is_empty() {
        a.to_owned()
    } else {
        format!("{a} {t}")
    }
}

pub(crate) fn parse_retry_after(headers: &[(String, String)]) -> Option<Duration> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
        .and_then(|(_, v)| v.trim().parse::<u64>().ok())
        .map(|secs| Duration::from_secs(secs.clamp(1, 300)))
}
