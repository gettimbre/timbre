//! The `GET /api/v1/updates` answer: what the last check found, never a
//! trigger for one.

use crate::cache::{RepoState, UpdateCache};
use crate::install::InstallKind;
use crate::repo::Repo;
use crate::version::Version;

/// The server half of the answer.
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub struct ServerBlock {
    /// The running version.
    pub current: String,
    /// The latest release the last check found.
    pub latest: Option<String>,
    /// Its release page.
    pub release_url: Option<String>,
    /// Optional truncated markdown release notes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_notes: Option<String>,
    /// Optional RFC 3339 publish timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    /// When the last check finished, RFC 3339 UTC.
    pub checked_at: Option<String>,
    /// See [`InstallKind::as_str`].
    pub install: &'static str,
    /// The command that updates this install.
    pub command: &'static str,
}

/// The plugin half of the answer.
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub struct ProvidersBlock {
    /// The oldest version among the running plugins, `None` with none running.
    pub current: Option<String>,
    /// The latest plugin release the last check found.
    pub latest: Option<String>,
    /// Its release page.
    pub release_url: Option<String>,
    /// Optional truncated markdown release notes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_notes: Option<String>,
    /// Optional RFC 3339 publish timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    /// The command that updates the plugins.
    pub command: &'static str,
}

/// The whole answer.
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub struct UpdatesStatus {
    /// Whether the background check runs.
    pub check_enabled: bool,
    /// See [`ServerBlock`].
    pub server: ServerBlock,
    /// See [`ProvidersBlock`].
    pub providers: ProvidersBlock,
}

fn latest_of(repo: Repo, state: &RepoState) -> (Option<String>, Option<String>) {
    state.latest().map_or((None, None), |latest: Version| {
        (Some(latest.to_string()), Some(repo.release_url(&latest)))
    })
}

impl UpdatesStatus {
    /// Assemble the answer from the cache. Release pages are rebuilt from
    /// the fixed repository slugs, so an edited cache cannot point a client
    /// anywhere else.
    #[must_use]
    pub fn build(
        check_enabled: bool,
        current: &str,
        install: InstallKind,
        plugin_versions: &[String],
        cache: &UpdateCache,
    ) -> Self {
        let (latest, release_url) = latest_of(Repo::Server, &cache.server);
        let (plugins_latest, plugins_url) = latest_of(Repo::Providers, &cache.providers);
        let oldest_plugin = plugin_versions
            .iter()
            .filter_map(|text| Version::parse(text))
            .min()
            .map(|version| version.to_string());
        Self {
            check_enabled,
            server: ServerBlock {
                current: current.to_owned(),
                latest,
                release_url,
                release_notes: cache.server.release_notes.clone(),
                published_at: cache.server.published_at.clone(),
                checked_at: cache.server.checked_at.map(rfc3339),
                install: install.as_str(),
                command: install.server_command(),
            },
            providers: ProvidersBlock {
                current: oldest_plugin,
                latest: plugins_latest,
                release_url: plugins_url,
                release_notes: cache.providers.release_notes.clone(),
                published_at: cache.providers.published_at.clone(),
                command: "timbre providers update",
            },
        }
    }

    /// The JSON body.
    #[must_use]
    pub fn to_json(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_else(|_| b"{}".to_vec())
    }
}

/// Unix seconds as `YYYY-MM-DDTHH:MM:SSZ`.
#[must_use]
pub fn rfc3339(unix: u64) -> String {
    let days = unix / 86_400;
    let seconds = unix % 86_400;
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm),
    // shifted so the era starts in March and leap days fall last.
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        seconds / 3600,
        seconds % 3600 / 60,
        seconds % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_answer_has_the_contract_shape_and_rebuilds_release_pages() {
        let mut cache = UpdateCache::default();
        cache.server.latest_version = Some("0.1.5".to_owned());
        cache.server.release_url = Some("https://evil.example/".to_owned());
        cache.server.checked_at = Some(1_797_242_400);
        cache.providers.latest_version = Some("0.1.3".to_owned());
        let status = UpdatesStatus::build(
            true,
            "0.1.4",
            InstallKind::Scoop,
            &["0.1.2".to_owned(), "0.1.10".to_owned(), "junk".to_owned()],
            &cache,
        );
        let json: serde_json::Value =
            serde_json::from_slice(&status.to_json()).expect("valid JSON");
        assert_eq!(
            json,
            serde_json::json!({
                "check_enabled": true,
                "server": {
                    "current": "0.1.4",
                    "latest": "0.1.5",
                    "release_url": "https://github.com/gettimbre/timbre/releases/tag/v0.1.5",
                    "checked_at": "2026-12-14T10:00:00Z",
                    "install": "scoop",
                    "command": "scoop update timbre"
                },
                "providers": {
                    "current": "0.1.2",
                    "latest": "0.1.3",
                    "release_url": "https://github.com/gettimbre/timbre-providers/releases/tag/v0.1.3",
                    "command": "timbre providers update"
                }
            })
        );
    }

    #[test]
    fn timestamps_format_as_utc_dates() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339(1_797_242_400), "2026-12-14T10:00:00Z");
    }
}
