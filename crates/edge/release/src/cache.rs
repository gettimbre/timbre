//! The on-disk record of the last update check, so a restart does not ask
//! GitHub again within the check interval and an unchanged answer costs a
//! `304` against the anonymous rate limit.

use crate::failures::ReleaseFailure;
use crate::pins::write_atomic;
use crate::repo::Repo;
use crate::version::Version;
use std::path::Path;
use timbre_kernel::Fallible;

/// What was last learned about one repository.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct RepoState {
    /// When the last check finished, Unix seconds.
    pub checked_at: Option<u64>,
    /// The `ETag` of the last API answer, sent back as `If-None-Match`.
    pub etag: Option<String>,
    /// The latest release version, without the `v`.
    pub latest_version: Option<String>,
    /// The release page of `latest_version`.
    pub release_url: Option<String>,
    /// A version the operator chose not to be reminded of.
    pub dismissed_version: Option<String>,
}

impl RepoState {
    /// The cached latest version, if it parses.
    #[must_use]
    pub fn latest(&self) -> Option<Version> {
        self.latest_version.as_deref().and_then(Version::parse)
    }

    /// Record a finished check that found `latest`.
    pub fn record(&mut self, repo: Repo, now: u64, latest: &Version, etag: Option<String>) {
        self.checked_at = Some(now);
        self.release_url = Some(repo.release_url(latest));
        self.latest_version = Some(latest.to_string());
        if etag.is_some() {
            self.etag = etag;
        }
    }

    /// Whether a check is due at `now` with checks `interval` seconds apart.
    #[must_use]
    pub fn due(&self, now: u64, interval: u64) -> bool {
        self.checked_at
            .is_none_or(|checked| now < checked || now - checked >= interval)
    }
}

/// The whole cache file.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct UpdateCache {
    /// The server repository.
    pub server: RepoState,
    /// The plugin repository.
    pub providers: RepoState,
}

impl UpdateCache {
    /// Read the cache; a missing or unreadable file is an empty cache, so the
    /// next check simply asks again.
    #[must_use]
    pub fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Write the cache in one rename.
    ///
    /// # Errors
    /// `release.install_failed` when it cannot be written.
    pub fn save(&self, path: &Path) -> Fallible {
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|error| ReleaseFailure::Install(format!("cache: {error}")).boxed())?;
        if std::fs::symlink_metadata(path).is_err() {
            std::fs::write(path, &bytes).map_err(|error| {
                ReleaseFailure::Install(format!("{}: {error}", path.display())).boxed()
            })
        } else {
            write_atomic(path, &bytes)
        }
    }

    /// The state of `repo`.
    #[must_use]
    pub fn repo(&self, repo: Repo) -> &RepoState {
        match repo {
            Repo::Server => &self.server,
            Repo::Providers => &self.providers,
        }
    }

    /// The state of `repo`, to update.
    pub fn repo_mut(&mut self, repo: Repo) -> &mut RepoState {
        match repo {
            Repo::Server => &mut self.server,
            Repo::Providers => &mut self.providers,
        }
    }
}
