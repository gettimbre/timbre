//! The on-disk record of the last update check, so a restart does not ask
//! GitHub again within the check interval and an unchanged answer costs a
//! `304` against the anonymous rate limit.
//!
//! The background check and the CLI write the same file. Each writer holds
//! `<file>.lock`, reads the file again and changes only the fields it owns,
//! so a dismissal made while a check was waiting on the network survives.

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
    /// Truncated markdown release notes from the latest release.
    pub release_notes: Option<String>,
    /// RFC 3339 publish timestamp of `latest_version`.
    pub published_at: Option<String>,
    /// A version the operator chose not to be reminded of.
    pub dismissed_version: Option<String>,
    /// The release last installed by an update command, without the `v`.
    pub installed_version: Option<String>,
}

impl RepoState {
    /// The cached latest version, if it parses.
    #[must_use]
    pub fn latest(&self) -> Option<Version> {
        self.latest_version.as_deref().and_then(Version::parse)
    }

    /// The recorded installed version, if it parses.
    #[must_use]
    pub fn installed(&self) -> Option<Version> {
        self.installed_version.as_deref().and_then(Version::parse)
    }

    /// Record a finished check that found `latest`.
    pub fn record(&mut self, repo: Repo, now: u64, latest: &Version, etag: Option<String>) {
        self.record_with_notes(repo, now, latest, etag, None, None);
    }

    /// Record a finished check that found `latest` along with optional release notes.
    pub fn record_with_notes(
        &mut self,
        repo: Repo,
        now: u64,
        latest: &Version,
        etag: Option<String>,
        release_notes: Option<String>,
        published_at: Option<String>,
    ) {
        let changed = self.latest_version.as_deref() != Some(latest.to_string().as_str());
        self.checked_at = Some(now);
        self.release_url = Some(repo.release_url(latest));
        self.latest_version = Some(latest.to_string());
        if etag.is_some() {
            self.etag = etag;
        }
        if release_notes.is_some() || changed {
            self.release_notes = release_notes;
        }
        if published_at.is_some() || changed {
            self.published_at = published_at;
        }
    }

    /// Take the outcome of a check from `checked`, keeping every field a
    /// check does not own.
    pub fn take_check(&mut self, checked: &Self) {
        self.checked_at = checked.checked_at;
        self.etag.clone_from(&checked.etag);
        self.latest_version.clone_from(&checked.latest_version);
        self.release_url.clone_from(&checked.release_url);
        self.release_notes.clone_from(&checked.release_notes);
        self.published_at.clone_from(&checked.published_at);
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

    /// Read the file again under its lock, apply `change` and write the
    /// result in one rename. Returns what was written.
    ///
    /// # Errors
    /// `release.install_failed` when the lock cannot be taken or the file
    /// cannot be written.
    pub fn modify(path: &Path, change: impl FnOnce(&mut Self)) -> Fallible<Self> {
        let lock_path = crate::swap::sibling(path, ".lock")?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .and_then(|file| file.lock().map(|()| file))
            .map_err(|error| {
                ReleaseFailure::Install(format!("{}: {error}", lock_path.display())).boxed()
            })?;
        let mut cache = Self::load(path);
        change(&mut cache);
        cache.save(path)?;
        drop(lock);
        Ok(cache)
    }

    /// Record the checks of `repos` from `checked`, a copy read before the
    /// network answered, into the file as it is now.
    ///
    /// # Errors
    /// See [`Self::modify`].
    pub fn record_checks(path: &Path, checked: &Self, repos: &[Repo]) -> Fallible<Self> {
        Self::modify(path, |fresh| {
            for repo in repos {
                fresh.repo_mut(*repo).take_check(checked.repo(*repo));
            }
        })
    }

    fn save(&self, path: &Path) -> Fallible {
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

#[cfg(test)]
mod tests {
    use super::{RepoState, UpdateCache};
    use crate::repo::Repo;
    use crate::version::Version;

    #[test]
    fn a_check_that_finishes_after_a_dismissal_keeps_the_dismissal() {
        let dir = std::env::temp_dir().join(format!("timbre-release-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("updates.json");
        UpdateCache::modify(&path, |cache| {
            cache.providers.installed_version = Some("0.1.2".to_owned());
        })
        .expect("seeded");

        // The job reads the file and goes to the network ...
        let mut checked = UpdateCache::load(&path);
        let latest = Version::parse("0.1.5").expect("version");
        checked
            .server
            .record(Repo::Server, 100, &latest, Some("\"e1\"".to_owned()));
        // ... while the operator dismisses that version.
        UpdateCache::modify(&path, |cache| {
            cache.server.dismissed_version = Some("0.1.5".to_owned());
        })
        .expect("dismissed");
        let written =
            UpdateCache::record_checks(&path, &checked, &[Repo::Server]).expect("recorded");

        let expected = RepoState {
            checked_at: Some(100),
            etag: Some("\"e1\"".to_owned()),
            latest_version: Some("0.1.5".to_owned()),
            release_url: Some(Repo::Server.release_url(&latest)),
            release_notes: None,
            published_at: None,
            dismissed_version: Some("0.1.5".to_owned()),
            installed_version: None,
        };
        assert_eq!(written.server, expected);
        assert_eq!(UpdateCache::load(&path), written);
        assert_eq!(
            written.providers.installed_version.as_deref(),
            Some("0.1.2")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
