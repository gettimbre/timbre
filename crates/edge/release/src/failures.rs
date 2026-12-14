//! Failures of release lookups, downloads, verification and installation.

use timbre_kernel::{Failure, FailureCode};

/// The release answer or an asset could not be fetched or read.
pub const LOOKUP_FAILED: FailureCode = FailureCode::new("release.lookup_failed");
/// `SHA256SUMS.txt` is malformed or does not list the asset.
pub const SUMS_INVALID: FailureCode = FailureCode::new("release.sums_invalid");
/// A downloaded asset does not hash to the value `SHA256SUMS.txt` lists.
pub const CHECKSUM_MISMATCH: FailureCode = FailureCode::new("release.checksum_mismatch");
/// An archive is malformed or holds an entry that may not be unpacked.
pub const ARCHIVE_REFUSED: FailureCode = FailureCode::new("release.archive_refused");
/// A file could not be staged, swapped or written.
pub const INSTALL_FAILED: FailureCode = FailureCode::new("release.install_failed");
/// The config file could not be rewritten with the new pins.
pub const PINS_FAILED: FailureCode = FailureCode::new("release.pins_failed");
/// The latest release is older than the one installed last.
pub const DOWNGRADE_REFUSED: FailureCode = FailureCode::new("release.downgrade_refused");
/// This build has no release archive for its platform.
pub const UNSUPPORTED_PLATFORM: FailureCode = FailureCode::new("release.unsupported_platform");

/// What went wrong; `reason` is for the operator's terminal and the log.
#[derive(Debug)]
pub enum ReleaseFailure {
    /// See [`LOOKUP_FAILED`].
    Lookup(String),
    /// See [`SUMS_INVALID`].
    Sums(String),
    /// See [`CHECKSUM_MISMATCH`]; holds the asset name.
    Mismatch(String),
    /// See [`ARCHIVE_REFUSED`].
    Archive(String),
    /// See [`INSTALL_FAILED`].
    Install(String),
    /// See [`PINS_FAILED`].
    Pins(String),
    /// See [`DOWNGRADE_REFUSED`].
    Downgrade(String),
    /// See [`UNSUPPORTED_PLATFORM`].
    Platform,
}

impl ReleaseFailure {
    /// Box this failure for `Fallible`.
    #[must_use]
    pub fn boxed(self) -> Box<dyn Failure> {
        Box::new(self)
    }

    /// The operator-facing explanation.
    #[must_use]
    pub fn reason(&self) -> String {
        match self {
            Self::Lookup(reason)
            | Self::Sums(reason)
            | Self::Archive(reason)
            | Self::Install(reason)
            | Self::Pins(reason)
            | Self::Downgrade(reason) => reason.clone(),
            Self::Mismatch(name) => {
                format!("{name} does not match its SHA-256 in {}", crate::SUMS_FILE)
            }
            Self::Platform => "no release archive is published for this platform".to_owned(),
        }
    }
}

impl Failure for ReleaseFailure {
    fn code(&self) -> FailureCode {
        match self {
            Self::Lookup(_) => LOOKUP_FAILED,
            Self::Sums(_) => SUMS_INVALID,
            Self::Mismatch(_) => CHECKSUM_MISMATCH,
            Self::Archive(_) => ARCHIVE_REFUSED,
            Self::Install(_) => INSTALL_FAILED,
            Self::Pins(_) => PINS_FAILED,
            Self::Downgrade(_) => DOWNGRADE_REFUSED,
            Self::Platform => UNSUPPORTED_PLATFORM,
        }
    }

    fn status(&self) -> u16 {
        match self {
            Self::Lookup(_) => 502,
            _ => 500,
        }
    }

    fn public_message(&self) -> &'static str {
        match self {
            Self::Lookup(_) => "The release could not be looked up.",
            Self::Sums(_) | Self::Mismatch(_) | Self::Archive(_) => {
                "The release did not pass verification."
            }
            Self::Install(_) | Self::Pins(_) => "The update could not be installed.",
            Self::Downgrade(_) => "The latest release is older than the installed one.",
            Self::Platform => "No release is published for this platform.",
        }
    }
}
