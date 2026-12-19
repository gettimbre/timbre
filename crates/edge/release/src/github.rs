//! Asking GitHub for the latest release and downloading its assets.
//!
//! Requests carry nothing but a fixed `User-Agent`, an `Accept` header and,
//! for the API, the cached `ETag`: no token, no install id, no telemetry.

use crate::failures::ReleaseFailure;
use crate::log_events::{DOWNLOADED, LOOKED_UP, LOOKUP_FALLBACK};
use crate::repo::Repo;
use crate::sums::is_asset_name;
use crate::version::Version;
use std::time::Duration;
use timbre_edge_fetch::{FetchPolicy, FetchRequest, Fetcher, collect_chunks};
use timbre_kernel::{Ctx, Fallible, log};

/// The hosts a release lookup or download may reach, on every redirect hop.
pub(crate) const RELEASE_HOSTS: [&str; 4] = [
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];
const MAX_API_BYTES: u64 = 1024 * 1024;
const MAX_ASSET_BYTES: u64 = 256 * 1024 * 1024;
const USER_AGENT: &str = concat!("timbre/", env!("CARGO_PKG_VERSION"));

/// Where releases come from: GitHub, or with the `testing` feature a
/// loopback server.
#[derive(Clone, Debug)]
pub struct Source {
    api: String,
    web: String,
    policy: FetchPolicy,
}

impl Source {
    /// GitHub over HTTPS, the four release hosts and nothing else, at most
    /// five redirects.
    #[must_use]
    pub fn github() -> Self {
        Self {
            api: "https://api.github.com".to_owned(),
            web: "https://github.com".to_owned(),
            policy: FetchPolicy {
                allow_http: false,
                fetch_hosts: RELEASE_HOSTS.iter().map(|&host| host.to_owned()).collect(),
                any_public_host: false,
                proxy_url: None,
                max_redirects: 5,
                max_bytes: MAX_API_BYTES,
                max_stream_bytes: Some(MAX_ASSET_BYTES),
                timeout: Duration::from_secs(30),
                idle_timeout: Duration::from_secs(60),
                allowed_ports: Vec::new(),
                allow_loopback_for_tests: false,
            },
        }
    }

    /// A plain-HTTP server on `127.0.0.1:<port>` standing in for both the
    /// API and the web host; the release hosts stay allowed so a test can
    /// redirect to them.
    #[cfg(feature = "testing")]
    #[must_use]
    pub fn loopback(port: u16) -> Self {
        let mut source = Self::github();
        source.api = format!("http://127.0.0.1:{port}/api");
        source.web = format!("http://127.0.0.1:{port}/web");
        source.policy.allow_http = true;
        source.policy.allow_loopback_for_tests = true;
        source.policy.allowed_ports = vec![port];
        source.policy.fetch_hosts.push("127.0.0.1".to_owned());
        source
    }

    /// The policy every request of this source runs under.
    #[must_use]
    pub fn policy(&self) -> &FetchPolicy {
        &self.policy
    }
}

/// What a lookup found.
#[derive(Debug, PartialEq, Eq)]
pub enum Latest {
    /// The cached `ETag` still holds: the cached version is current.
    NotModified,
    /// The latest release, its `ETag`, and optional release notes/timestamp.
    Found {
        /// The release version.
        version: Version,
        /// The answer's `ETag`, when the API gave one.
        etag: Option<String>,
        /// Markdown release notes body (truncated to 8 KiB), when available.
        release_notes: Option<String>,
        /// RFC 3339 publish timestamp from GitHub, when available.
        published_at: Option<String>,
    },
}

/// A blocking client for release lookups and downloads. It owns a small
/// current-thread runtime, so it is used from a CLI thread or a blocking
/// worker, never from inside async code.
pub struct ReleaseClient {
    source: Source,
    fetcher: Fetcher,
    runtime: tokio::runtime::Runtime,
}

fn lookup_error(reason: impl Into<String>) -> Box<dyn timbre_kernel::Failure> {
    ReleaseFailure::Lookup(reason.into()).boxed()
}

impl ReleaseClient {
    /// A client for `source`.
    ///
    /// # Errors
    /// `release.lookup_failed` when the runtime or the TLS setup fails.
    pub fn new(source: Source) -> Fallible<Self> {
        let fetcher = Fetcher::new(source.policy.clone())?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| lookup_error(format!("runtime: {error}")))?;
        Ok(Self {
            source,
            fetcher,
            runtime,
        })
    }

    fn base_headers(request: FetchRequest) -> FetchRequest {
        request
            .with_header("User-Agent", USER_AGENT)
            .with_header("Accept", "application/vnd.github+json")
    }

    /// The latest release of `repo`. With `etag`, an unchanged answer is
    /// [`Latest::NotModified`]. When the API refuses (rate limit) or answers
    /// something unusable, the redirect of the release page names the tag.
    ///
    /// # Errors
    /// `release.lookup_failed`, or the fetch failure of a refused host,
    /// scheme or redirect.
    pub fn latest(&self, ctx: &Ctx, repo: Repo, etag: Option<&str>) -> Fallible<Latest> {
        let url = format!("{}/repos/{}/releases/latest", self.source.api, repo.slug());
        let mut request = Self::base_headers(FetchRequest::get(url));
        if let Some(etag) = etag.filter(|tag| tag.is_ascii() && !tag.contains(['\r', '\n'])) {
            request = request.with_header("If-None-Match", etag);
        }
        let response = self
            .runtime
            .block_on(self.fetcher.fetch_bytes(ctx, request))?;
        if response.status == 304 {
            log!(
                ctx,
                info,
                LOOKED_UP,
                repo = repo.slug(),
                not_modified = true
            );
            return Ok(Latest::NotModified);
        }
        let parsed = (response.status == 200)
            .then(|| serde_json::from_slice::<serde_json::Value>(&response.bytes).ok())
            .flatten()
            .and_then(|json| {
                let version = json
                    .get("tag_name")
                    .and_then(serde_json::Value::as_str)
                    .and_then(Version::from_tag)?;
                let release_notes = json
                    .get("body")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| timbre_kernel::truncate_utf8(s, 8 * 1024));
                let published_at = json
                    .get("published_at")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| s.len() <= 64)
                    .map(str::to_owned);
                Some((version, release_notes, published_at))
            });
        if let Some((version, release_notes, published_at)) = parsed {
            let etag = response
                .header("etag")
                .filter(|value| value.len() <= 256)
                .map(str::to_owned);
            log!(
                ctx,
                info,
                LOOKED_UP,
                repo = repo.slug(),
                version = version.to_string()
            );
            return Ok(Latest::Found {
                version,
                etag,
                release_notes,
                published_at,
            });
        }
        log!(
            ctx,
            info,
            LOOKUP_FALLBACK,
            repo = repo.slug(),
            status = response.status
        );
        let version = self.latest_from_page(ctx, repo)?;
        Ok(Latest::Found {
            version,
            etag: None,
            release_notes: None,
            published_at: None,
        })
    }

    /// `HEAD <web>/<slug>/releases/latest` redirects to `.../releases/tag/<tag>`.
    fn latest_from_page(&self, ctx: &Ctx, repo: Repo) -> Fallible<Version> {
        let url = format!("{}/{}/releases/latest", self.source.web, repo.slug());
        let request = FetchRequest::head(url).with_header("User-Agent", USER_AGENT);
        let response = self.runtime.block_on(self.fetcher.fetch(ctx, request))?;
        let prefix = format!("{}/{}/releases/tag/", self.source.web, repo.slug());
        let version = response
            .final_url
            .expose()
            .strip_prefix(&prefix)
            .and_then(Version::from_tag)
            .ok_or_else(|| {
                lookup_error(format!(
                    "no release tag in the latest release page of {}",
                    repo.slug()
                ))
            })?;
        log!(
            ctx,
            info,
            LOOKED_UP,
            repo = repo.slug(),
            version = version.to_string()
        );
        Ok(version)
    }

    /// Download the asset `name` of release `version` of `repo`.
    ///
    /// # Errors
    /// `release.lookup_failed` for an unsafe name or a non-200 answer, the
    /// fetch failure of a refused hop or an oversized body.
    pub fn download(
        &self,
        ctx: &Ctx,
        repo: Repo,
        version: &Version,
        name: &str,
    ) -> Fallible<Vec<u8>> {
        if !is_asset_name(name) {
            return Err(lookup_error(format!("{name:?} is not an asset name")));
        }
        let url = format!(
            "{}/{}/releases/download/{}/{name}",
            self.source.web,
            repo.slug(),
            version.tag()
        );
        let request = FetchRequest::get(url)
            .with_header("User-Agent", USER_AGENT)
            .with_header("Accept", "application/octet-stream");
        let bytes = self.runtime.block_on(async {
            let response = self.fetcher.fetch(ctx, request).await?;
            if response.status != 200 {
                return Err(lookup_error(format!(
                    "{name} of {} {} answered {}",
                    repo.slug(),
                    version.tag(),
                    response.status
                )));
            }
            collect_chunks(response.body).await
        })?;
        log!(
            ctx,
            info,
            DOWNLOADED,
            repo = repo.slug(),
            asset = name,
            bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX)
        );
        Ok(bytes)
    }
}
