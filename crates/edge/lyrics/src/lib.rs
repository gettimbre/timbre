//! Rate-limited, SSRF-safe public synced-first lyrics resolver trying
//! LRCLIB (`/api/get` -> `/api/search`) and optional `NetEase` Cloud Music
//! (`music.163.com`) fallback with strict duration matching and validation.

#![warn(missing_docs)]

mod clean;
pub mod failures;
pub mod log_events;
mod lrc;
mod lrclib;
mod matching;
mod netease;
mod normalize;
mod rate_limit;

pub use clean::{filter_netease_lines, is_netease_metadata_text, strip_netease_json_lines};
pub use lrc::{
    MAX_TIMESTAMP_OVERFLOW_MS, MIN_VALID_LINES, build_plain_lyrics, build_synced_lyrics,
    lrc_language, parse_plain_lyrics, parse_synced_lrc, validate_plain_lines,
    validate_synced_lines,
};
pub use matching::{CandidateMeta, MAX_DURATION_DIFF_MS, MIN_MATCH_SCORE, score_track_candidate};
pub use normalize::{
    clean_phrase, is_generic_album, normalize_lyrics_key, primary_artist, primary_artist_norm,
    strip_edition_noise, text_similarity,
};
pub use rate_limit::RateLimitConfig;

use failures::LyricsFailure;
use log_events::{MISSED, RESOLVED};
use lrclib::UpstreamResult;
use rate_limit::RateLimiter;
use std::future::Future;
use std::time::Duration;
use timbre_edge_fetch::{FetchPolicy, Fetcher};
use timbre_kernel::catalog::Lyrics;
use timbre_kernel::{Ctx, Fallible, log};

/// Descriptive User-Agent sent to public lyrics APIs.
const USER_AGENT: &str = concat!(
    "Timbre v",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/gettimbre/timbre)"
);
/// Maximum response body size accepted from lyrics JSON APIs (2 MiB).
const MAX_RESPONSE_BYTES: u64 = 2 * 1024 * 1024;

/// Track metadata query for external lyrics resolution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LyricsQuery {
    /// Display artist or primary artist name.
    pub artist: String,
    /// Track title.
    pub title: String,
    /// Optional album name (`None` or generic buckets are ignored for scoring).
    pub album: Option<String>,
    /// Track duration in milliseconds, used for strict +/-2.5s matching and
    /// LRC timestamp validation.
    pub duration_ms: Option<u64>,
}

impl LyricsQuery {
    /// Compute the canonical SQLite and single-flight cache key for this query.
    #[must_use]
    pub fn lookup_key(&self) -> Option<String> {
        normalize_lyrics_key(&self.artist, &self.title, self.duration_ms)
    }
}

/// Which public upstream supplied the resolved lyrics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LyricsSource {
    /// LRCLIB public lyrics API (`lrclib.net`).
    Lrclib,
    /// `NetEase` Cloud Music (`music.163.com`).
    Netease,
}

impl LyricsSource {
    /// Stable lowercase identifier stored in SQLite and structured logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lrclib => "lrclib",
            Self::Netease => "netease",
        }
    }
}

/// Validated lyrics produced by [`LyricsResolver::resolve`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedLyrics {
    /// Public upstream that supplied the lyrics.
    pub source: LyricsSource,
    /// Parsed and validated lyrics (`synced` preferred over plain).
    pub lyrics: Lyrics,
}

/// Result of one full resolution pass across all enabled public upstreams.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResolveOutcome {
    /// Validated lyrics were resolved (`synced` whenever available).
    Found {
        /// Resolved lyrics payload and source label.
        resolved: ResolvedLyrics,
        /// `true` when another upstream failed transiently (e.g. `NetEase` timed
        /// out while LRCLIB only had plain lyrics).
        had_transient: bool,
    },
    /// Every enabled upstream answered cleanly with no valid match (safe for
    /// negative cache TTL).
    NotFound,
    /// At least one upstream failed transiently (429/5xx/timeout) and no
    /// fallback succeeded (must not poison the negative cache).
    TransientFailure,
}

/// Endpoint, toggle, timeout, and rate-limit configuration for [`LyricsResolver`].
#[derive(Clone, Debug)]
pub struct ResolverConfig {
    /// LRCLIB API base URL.
    pub lrclib_base_url: String,
    /// `NetEase` Cloud Music API base URL.
    pub netease_base_url: String,
    /// Whether the `NetEase` Cloud Music fallback is enabled.
    pub netease_enabled: bool,
    /// Per-upstream rate limiter configuration for LRCLIB.
    pub lrclib_rate: RateLimitConfig,
    /// Per-upstream rate limiter configuration for `NetEase`.
    pub netease_rate: RateLimitConfig,
    /// HTTP timeout for LRCLIB requests.
    pub timeout: Duration,
    /// HTTP timeout for `NetEase` requests.
    pub netease_timeout: Duration,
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
            lrclib_base_url: lrclib::DEFAULT_BASE_URL.to_owned(),
            netease_base_url: netease::DEFAULT_BASE_URL.to_owned(),
            netease_enabled: true,
            lrclib_rate: RateLimitConfig {
                burst: 5,
                interval: Duration::from_millis(500),
                cooldown: Duration::from_secs(60),
            },
            netease_rate: RateLimitConfig {
                burst: 3,
                interval: Duration::from_millis(1_000),
                cooldown: Duration::from_secs(90),
            },
            timeout: Duration::from_secs(8),
            netease_timeout: Duration::from_secs(6),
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
            lrclib_base_url: format!("{base}/lrclib"),
            netease_base_url: format!("{base}/netease"),
            netease_enabled: true,
            lrclib_rate: RateLimitConfig::unlimited(),
            netease_rate: RateLimitConfig::unlimited(),
            timeout: Duration::from_secs(5),
            netease_timeout: Duration::from_secs(5),
            extra_hosts: vec!["127.0.0.1".to_owned()],
            allowed_ports: vec![port],
            allow_http: true,
            allow_loopback_for_tests: true,
        }
    }
}

/// Shared, rate-limited synced-first lyrics resolver across LRCLIB and
/// optional `NetEase` Cloud Music.
pub struct LyricsResolver {
    cfg: ResolverConfig,
    lrclib_fetcher: Fetcher,
    netease_fetcher: Fetcher,
    lrclib_limiter: RateLimiter,
    netease_limiter: RateLimiter,
}

impl LyricsResolver {
    /// Construct a new resolver with isolated per-upstream SSRF-guarded
    /// fetchers and rate limiters.
    ///
    /// # Errors
    /// Returns a `fetch.*` failure if TLS initialization fails.
    pub fn new(cfg: ResolverConfig) -> Fallible<Self> {
        let lrclib_fetcher = Fetcher::new(policy_for(&cfg, lrclib::ALLOWED_HOSTS, cfg.timeout))?;
        let netease_fetcher = Fetcher::new(policy_for(
            &cfg,
            netease::ALLOWED_HOSTS,
            cfg.netease_timeout,
        ))?;
        let lrclib_limiter = RateLimiter::new(cfg.lrclib_rate);
        let netease_limiter = RateLimiter::new(cfg.netease_rate);
        Ok(Self {
            cfg,
            lrclib_fetcher,
            netease_fetcher,
            lrclib_limiter,
            netease_limiter,
        })
    }

    /// Resolve lyrics in synced-first order: LRCLIB (`synced` preferred) ->
    /// `NetEase` Cloud Music (when enabled and LRCLIB did not yield synced).
    pub async fn resolve(&self, ctx: &Ctx, query: &LyricsQuery) -> ResolveOutcome {
        let mut had_transient = false;
        let mut plain_fallback: Option<ResolvedLyrics> = None;
        let key_label = query.lookup_key().unwrap_or_default();

        match lrclib::resolve(
            ctx,
            &self.lrclib_fetcher,
            &self.lrclib_limiter,
            &self.cfg.lrclib_base_url,
            USER_AGENT,
            query,
        )
        .await
        {
            UpstreamResult::Found {
                lyrics,
                had_transient: lrclib_transient,
            } => {
                had_transient |= lrclib_transient;
                if lyrics.synced {
                    let resolved = ResolvedLyrics {
                        source: LyricsSource::Lrclib,
                        lyrics,
                    };
                    log_resolved(ctx, &resolved, &key_label);
                    return ResolveOutcome::Found {
                        resolved,
                        had_transient: false,
                    };
                }
                plain_fallback = Some(ResolvedLyrics {
                    source: LyricsSource::Lrclib,
                    lyrics,
                });
            }
            UpstreamResult::NotFound => {}
            UpstreamResult::TransientError => had_transient = true,
        }

        if self.cfg.netease_enabled {
            match netease::resolve(
                ctx,
                &self.netease_fetcher,
                &self.netease_limiter,
                &self.cfg.netease_base_url,
                USER_AGENT,
                query,
            )
            .await
            {
                UpstreamResult::Found {
                    lyrics,
                    had_transient: ne_transient,
                } => {
                    had_transient |= ne_transient;
                    if lyrics.synced {
                        let resolved = ResolvedLyrics {
                            source: LyricsSource::Netease,
                            lyrics,
                        };
                        log_resolved(ctx, &resolved, &key_label);
                        return ResolveOutcome::Found {
                            resolved,
                            had_transient: false,
                        };
                    }
                    if plain_fallback.is_none() {
                        plain_fallback = Some(ResolvedLyrics {
                            source: LyricsSource::Netease,
                            lyrics,
                        });
                    }
                }
                UpstreamResult::NotFound => {}
                UpstreamResult::TransientError => had_transient = true,
            }
        }

        if let Some(resolved) = plain_fallback {
            log_resolved(ctx, &resolved, &key_label);
            return ResolveOutcome::Found {
                resolved,
                had_transient,
            };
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

/// Drive an async lyrics task on a lightweight current-thread Tokio runtime
/// when called from a synchronous thread (`ThreadRuntime`).
///
/// # Errors
/// Returns `lyrics.runtime_failed` if the Tokio runtime cannot be constructed.
pub fn block_on_current_thread<F, T>(future: F) -> Fallible<T>
where
    F: Future<Output = T>,
{
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| LyricsFailure::RuntimeFailed(err.to_string()).boxed())?;
    Ok(runtime.block_on(future))
}

/// Run an async lyrics future using the active Tokio runtime when already
/// inside `timbre serve`, or a fresh current-thread runtime when called on a
/// `ThreadRuntime` thread (CLI or non-Tokio tests).
///
/// # Errors
/// Returns `lyrics.runtime_failed` when outside Tokio and runtime startup fails.
pub async fn run_in_tokio<F, T>(future: F) -> Fallible<T>
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        return Ok(future.await);
    }
    let handle = std::thread::Builder::new()
        .name("timbre-lyrics-rt".to_owned())
        .spawn(move || block_on_current_thread(future))
        .map_err(|err| LyricsFailure::RuntimeFailed(err.to_string()).boxed())?;
    handle
        .join()
        .map_err(|_| LyricsFailure::RuntimeFailed("worker thread panicked".to_owned()).boxed())?
}

fn policy_for(cfg: &ResolverConfig, base_hosts: &[&str], timeout: Duration) -> FetchPolicy {
    let mut fetch_hosts: Vec<String> = base_hosts.iter().map(|&h| h.to_owned()).collect();
    fetch_hosts.extend(cfg.extra_hosts.iter().cloned());
    FetchPolicy {
        allow_http: cfg.allow_http,
        fetch_hosts,
        any_public_host: false,
        proxy_url: None,
        max_redirects: 4,
        max_bytes: MAX_RESPONSE_BYTES,
        max_stream_bytes: None,
        timeout,
        idle_timeout: timeout,
        allowed_ports: cfg.allowed_ports.clone(),
        allow_loopback_for_tests: cfg.allow_loopback_for_tests,
    }
}

fn log_resolved(ctx: &Ctx, resolved: &ResolvedLyrics, lookup_key: &str) {
    log!(
        ctx,
        info,
        RESOLVED,
        provider = resolved.source.as_str(),
        lookup_key = lookup_key,
        synced = resolved.lyrics.synced,
        lines = u64::try_from(resolved.lyrics.lines.len()).unwrap_or(u64::MAX)
    );
}
