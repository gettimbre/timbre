//! Structured log events emitted by `timbre-edge-release`.

use timbre_kernel::LogEvent;

/// The latest release of a repository was looked up.
pub const LOOKED_UP: LogEvent = LogEvent::new("release.looked_up");
/// The API answer was unusable or rate limited; the release page redirect was asked instead.
pub const LOOKUP_FALLBACK: LogEvent = LogEvent::new("release.lookup_fallback");
/// A release asset was downloaded.
pub const DOWNLOADED: LogEvent = LogEvent::new("release.downloaded");
/// A release asset hashed to the value its `SHA256SUMS.txt` lists.
pub const VERIFIED: LogEvent = LogEvent::new("release.verified");
/// A release asset did not hash to the value its `SHA256SUMS.txt` lists.
pub const VERIFY_FAILED: LogEvent = LogEvent::new("release.verify_failed");
/// A file was replaced, the previous one kept beside it as `.old`.
pub const REPLACED: LogEvent = LogEvent::new("release.replaced");
/// A target an interrupted swap left missing was put back from its `.old` copy.
pub const RESTORED: LogEvent = LogEvent::new("release.restored");
/// A leftover `.old` or `.new` file from an earlier update was removed.
pub const STALE_REMOVED: LogEvent = LogEvent::new("release.stale_removed");
