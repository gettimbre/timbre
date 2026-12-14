//! The repositories this build installs releases from.

use crate::version::Version;

/// A repository whose releases this build can install. The slugs are fixed
/// at compile time: no config value or response picks the host, the
/// repository or a download URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Repo {
    /// `gettimbre/timbre`, the server.
    Server,
    /// `gettimbre/timbre-providers`, the source plugins.
    Providers,
}

impl Repo {
    /// `owner/name` on GitHub.
    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Server => "gettimbre/timbre",
            Self::Providers => "gettimbre/timbre-providers",
        }
    }

    /// The first part of every archive name the release workflow publishes.
    #[must_use]
    pub const fn archive_prefix(self) -> &'static str {
        match self {
            Self::Server => "timbre",
            Self::Providers => "timbre-providers",
        }
    }

    /// The release page of `version`.
    #[must_use]
    pub fn release_url(self, version: &Version) -> String {
        format!(
            "https://github.com/{}/releases/tag/{}",
            self.slug(),
            version.tag()
        )
    }
}
