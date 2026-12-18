//! Rate-limited, SSRF-safe public cover art resolver trying legal 600x600+
//! APIs in order: `iTunes` Search API -> `Deezer` Public API -> MusicBrainz /
//! Cover Art Archive.

#![warn(missing_docs)]

mod deezer;
pub mod failures;
mod itunes;
pub mod log_events;
mod musicbrainz;
mod normalize;
mod rate_limit;
mod validate;

pub use deezer::pick_cover_url as pick_deezer_cover_url;
pub use itunes::upgrade_artwork_url as upgrade_itunes_artwork_url;
pub use musicbrainz::is_valid_mbid;
pub use normalize::{
    clean_phrase, is_generic_album, normalize_lookup_key, primary_artist, primary_artist_norm,
    score_candidate, strip_edition_noise, text_similarity,
};
pub use rate_limit::RateLimitConfig;
pub use validate::{
    MAX_IMAGE_BYTES, MAX_SOURCE_DIM, MAX_STORED_DIM, MIN_IMAGE_BYTES, MIN_IMAGE_DIM,
    ValidatedImage, validate_and_encode_image, validate_content_type, validate_image_url,
};

use failures::CoverArtFailure;
use itunes::UpstreamResult;
use log_events::{MISSED, RESOLVED};
use rate_limit::RateLimiter;
use std::future::Future;
use std::time::Duration;
use timbre_edge_fetch::{FetchPolicy, Fetcher};
use timbre_kernel::{Ctx, Fallible, log};

/// Descriptive User-Agent sent to public metadata APIs (required by MusicBrainz).
const USER_AGENT: &str = concat!(
    "timbre/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/gettimbre/timbre)"
);

/// Metadata query describing an album or single needing cover art.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoverQuery {
    /// Display artist or album artist name.
    pub artist: String,
    /// Optional album name (`None` or generic buckets fall back to track lookup).
    pub album: Option<String>,
    /// Optional track title (used for generic albums and secondary fallback).
    pub title: Option<String>,
    /// Optional MusicBrainz release MBID from local tags.
    pub mb_release_id: Option<String>,
    /// Optional MusicBrainz release-group MBID from local tags.
    pub mb_release_group_id: Option<String>,
}

impl CoverQuery {
    /// Compute the canonical deduplication key for this query.
    #[must_use]
    pub fn lookup_key(&self) -> Option<String> {
        normalize_lookup_key(&self.artist, self.album.as_deref(), self.title.as_deref())
    }
}

/// Which public upstream supplied the resolved cover art.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CoverSource {
    /// `iTunes` Search API (`itunes.apple.com` / `*.mzstatic.com`).
    Itunes,
    /// `Deezer` Public API (`api.deezer.com` / `*.dzcdn.net`).
    Deezer,
    /// MusicBrainz Web Service + Cover Art Archive.
    MusicBrainz,
}

impl CoverSource {
    /// Stable lowercase identifier stored in SQLite and logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Itunes => "itunes",
            Self::Deezer => "deezer",
            Self::MusicBrainz => "musicbrainz",
        }
    }
}

/// Validated, re-encoded cover art produced by [`CoverArtResolver::resolve`].
#[derive(Clone, Debug)]
pub struct ResolvedCover {
    /// Public upstream that matched the query.
    pub source: CoverSource,
    /// Upstream image URL that was fetched and validated.
    pub source_url: String,
    /// Sanitized RGB8 JPEG bytes, content hash, and pixel dimensions.
    pub image: ValidatedImage,
}

/// Result of one full resolution pass across all configured upstreams.
#[derive(Clone, Debug)]
pub enum ResolveOutcome {
    /// A confident, validated 600x600+ (or >= 200px) cover was found.
    Found(ResolvedCover),
    /// Upstreams answered cleanly and none had a confident match (safe for
    /// long negative cache TTL).
    NotFound,
    /// At least one upstream failed transiently or was rate-limited and no
    /// fallback succeeded (use short retry TTL instead of long negative cache).
    TransientFailure,
}

/// Endpoint and rate-limit configuration for [`CoverArtResolver`].
#[derive(Clone, Debug)]
pub struct ResolverConfig {
    /// `iTunes` Search API base URL.
    pub itunes_base_url: String,
    /// `Deezer` Public API base URL.
    pub deezer_base_url: String,
    /// MusicBrainz Web Service base URL.
    pub musicbrainz_base_url: String,
    /// Cover Art Archive base URL.
    pub coverartarchive_base_url: String,
    /// Per-upstream rate limiter configuration for `iTunes`.
    pub itunes_rate: RateLimitConfig,
    /// Per-upstream rate limiter configuration for `Deezer`.
    pub deezer_rate: RateLimitConfig,
    /// Per-upstream rate limiter configuration for MusicBrainz.
    pub musicbrainz_rate: RateLimitConfig,
    /// HTTP timeout per upstream request.
    pub timeout: Duration,
    /// Extra allowed hosts (for loopback mock testing).
    pub extra_hosts: Vec<String>,
    /// Extra allowed destination ports (for loopback mock testing).
    pub allowed_ports: Vec<u16>,
    /// Allow plain `http://` (loopback test servers only).
    pub allow_http: bool,
    /// Allow loopback IP addresses (loopback test servers only).
    pub allow_loopback_for_tests: bool,
}

impl Default for ResolverConfig {
    fn default() -> Self {
        Self {
            itunes_base_url: itunes::DEFAULT_BASE_URL.to_owned(),
            deezer_base_url: deezer::DEFAULT_BASE_URL.to_owned(),
            musicbrainz_base_url: musicbrainz::DEFAULT_MB_BASE_URL.to_owned(),
            coverartarchive_base_url: musicbrainz::DEFAULT_CAA_BASE_URL.to_owned(),
            // iTunes enforces ~20 requests/minute per IP; burst 5 then pace at 3.1s.
            itunes_rate: RateLimitConfig {
                burst: 5,
                interval: Duration::from_millis(3_100),
                cooldown: Duration::from_secs(60),
            },
            // Deezer allows 50 requests per 5 seconds; pace conservatively at 250ms.
            deezer_rate: RateLimitConfig {
                burst: 8,
                interval: Duration::from_millis(250),
                cooldown: Duration::from_secs(30),
            },
            // MusicBrainz enforces <= 1 request/second strictly.
            musicbrainz_rate: RateLimitConfig {
                burst: 1,
                interval: Duration::from_millis(1_100),
                cooldown: Duration::from_secs(60),
            },
            timeout: Duration::from_secs(12),
            extra_hosts: Vec::new(),
            allowed_ports: Vec::new(),
            allow_http: false,
            allow_loopback_for_tests: false,
        }
    }
}

impl ResolverConfig {
    /// Build a loopback-enabled configuration targeting a local mock HTTP
    /// server on `127.0.0.1:<port>` with zero rate-limit sleeps.
    #[must_use]
    pub fn loopback(port: u16) -> Self {
        let base = format!("http://127.0.0.1:{port}");
        Self {
            itunes_base_url: format!("{base}/itunes"),
            deezer_base_url: format!("{base}/deezer"),
            musicbrainz_base_url: format!("{base}/mb"),
            coverartarchive_base_url: format!("{base}/caa"),
            itunes_rate: RateLimitConfig::unlimited(),
            deezer_rate: RateLimitConfig::unlimited(),
            musicbrainz_rate: RateLimitConfig::unlimited(),
            timeout: Duration::from_secs(5),
            extra_hosts: vec!["127.0.0.1".to_owned()],
            allowed_ports: vec![port],
            allow_http: true,
            allow_loopback_for_tests: true,
        }
    }
}

/// Shared, rate-limited cover art resolver across `iTunes`, `Deezer`, and
/// MusicBrainz / Cover Art Archive.
pub struct CoverArtResolver {
    cfg: ResolverConfig,
    itunes_fetcher: Fetcher,
    deezer_fetcher: Fetcher,
    mb_fetcher: Fetcher,
    itunes_limiter: RateLimiter,
    deezer_limiter: RateLimiter,
    mb_limiter: RateLimiter,
}

impl CoverArtResolver {
    /// Construct a new resolver with isolated per-upstream SSRF-guarded
    /// fetchers and rate limiters.
    ///
    /// # Errors
    /// Returns a `fetch.*` failure if TLS initialization fails.
    pub fn new(cfg: ResolverConfig) -> Fallible<Self> {
        let itunes_fetcher = Fetcher::new(policy_for(&cfg, itunes::ALLOWED_HOSTS))?;
        let deezer_fetcher = Fetcher::new(policy_for(&cfg, deezer::ALLOWED_HOSTS))?;
        let mb_fetcher = Fetcher::new(policy_for(&cfg, musicbrainz::ALLOWED_HOSTS))?;
        let itunes_limiter = RateLimiter::new(cfg.itunes_rate);
        let deezer_limiter = RateLimiter::new(cfg.deezer_rate);
        let mb_limiter = RateLimiter::new(cfg.musicbrainz_rate);
        Ok(Self {
            cfg,
            itunes_fetcher,
            deezer_fetcher,
            mb_fetcher,
            itunes_limiter,
            deezer_limiter,
            mb_limiter,
        })
    }

    /// Resolve cover art by trying `iTunes` -> `Deezer` -> MusicBrainz / Cover
    /// Art Archive in strict order.
    pub async fn resolve(&self, ctx: &Ctx, query: &CoverQuery) -> ResolveOutcome {
        let mut had_transient = false;
        let key_label = query.lookup_key().unwrap_or_default();

        match itunes::resolve(
            ctx,
            &self.itunes_fetcher,
            &self.itunes_limiter,
            &self.cfg.itunes_base_url,
            USER_AGENT,
            query,
        )
        .await
        {
            UpstreamResult::Found { image, source_url } => {
                log_resolved(ctx, CoverSource::Itunes, &key_label, &image);
                return ResolveOutcome::Found(ResolvedCover {
                    source: CoverSource::Itunes,
                    source_url,
                    image,
                });
            }
            UpstreamResult::NotFound => {}
            UpstreamResult::TransientError => had_transient = true,
        }

        match deezer::resolve(
            ctx,
            &self.deezer_fetcher,
            &self.deezer_limiter,
            &self.cfg.deezer_base_url,
            USER_AGENT,
            query,
        )
        .await
        {
            UpstreamResult::Found { image, source_url } => {
                log_resolved(ctx, CoverSource::Deezer, &key_label, &image);
                return ResolveOutcome::Found(ResolvedCover {
                    source: CoverSource::Deezer,
                    source_url,
                    image,
                });
            }
            UpstreamResult::NotFound => {}
            UpstreamResult::TransientError => had_transient = true,
        }

        match musicbrainz::resolve(
            ctx,
            &self.mb_fetcher,
            &self.mb_limiter,
            &self.cfg.musicbrainz_base_url,
            &self.cfg.coverartarchive_base_url,
            USER_AGENT,
            query,
        )
        .await
        {
            UpstreamResult::Found { image, source_url } => {
                log_resolved(ctx, CoverSource::MusicBrainz, &key_label, &image);
                return ResolveOutcome::Found(ResolvedCover {
                    source: CoverSource::MusicBrainz,
                    source_url,
                    image,
                });
            }
            UpstreamResult::NotFound => {}
            UpstreamResult::TransientError => had_transient = true,
        }

        log!(
            ctx,
            debug,
            MISSED,
            lookup_key = key_label.as_str(),
            transient = had_transient
        );
        if had_transient {
            ResolveOutcome::TransientFailure
        } else {
            ResolveOutcome::NotFound
        }
    }
}

/// Drive an async cover art task on a lightweight current-thread Tokio runtime
/// when called from a synchronous CLI thread (`ThreadRuntime`).
///
/// # Errors
/// Returns `coverart.runtime_failed` if the Tokio runtime cannot be constructed.
pub fn block_on_current_thread<F, T>(future: F) -> Fallible<T>
where
    F: Future<Output = T>,
{
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| CoverArtFailure::RuntimeFailed(err.to_string()).boxed())?;
    Ok(runtime.block_on(future))
}

/// Run an async cover art future using the active Tokio runtime when already
/// inside `timbre serve`, or a fresh current-thread runtime when called on a
/// `ThreadRuntime` thread (CLI or non-Tokio tests).
///
/// # Errors
/// Returns `coverart.runtime_failed` when outside Tokio and runtime startup fails.
pub async fn run_in_tokio<F, T>(future: F) -> Fallible<T>
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        return Ok(future.await);
    }
    let handle = std::thread::Builder::new()
        .name("timbre-coverart-rt".to_owned())
        .spawn(move || block_on_current_thread(future))
        .map_err(|err| CoverArtFailure::RuntimeFailed(err.to_string()).boxed())?;
    handle
        .join()
        .map_err(|_| CoverArtFailure::RuntimeFailed("worker thread panicked".to_owned()).boxed())?
}

fn policy_for(cfg: &ResolverConfig, base_hosts: &[&str]) -> FetchPolicy {
    let mut fetch_hosts: Vec<String> = base_hosts.iter().map(|&h| h.to_owned()).collect();
    fetch_hosts.extend(cfg.extra_hosts.iter().cloned());
    FetchPolicy {
        allow_http: cfg.allow_http,
        fetch_hosts,
        any_public_host: false,
        proxy_url: None,
        max_redirects: 5,
        max_bytes: u64::try_from(MAX_IMAGE_BYTES).unwrap_or(u64::MAX),
        max_stream_bytes: None,
        timeout: cfg.timeout,
        idle_timeout: cfg.timeout,
        allowed_ports: cfg.allowed_ports.clone(),
        allow_loopback_for_tests: cfg.allow_loopback_for_tests,
    }
}

fn log_resolved(ctx: &Ctx, source: CoverSource, lookup_key: &str, image: &ValidatedImage) {
    log!(
        ctx,
        info,
        RESOLVED,
        provider = source.as_str(),
        lookup_key = lookup_key,
        hash = image.hash.as_str(),
        width = image.width,
        height = image.height,
        bytes = u64::try_from(image.bytes.len()).unwrap_or(u64::MAX)
    );
}
