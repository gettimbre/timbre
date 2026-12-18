//! Structured log events for cover art enrichment.

use timbre_kernel::LogEvent;

/// Cover art was resolved, validated, and re-encoded from a public upstream.
pub const RESOLVED: LogEvent = LogEvent::new("coverart.resolved");
/// Every enabled upstream returned no confident match for a lookup key.
pub const MISSED: LogEvent = LogEvent::new("coverart.missed");
/// One upstream query or download failed transiently; fallback continues.
pub const UPSTREAM_FAILED: LogEvent = LogEvent::new("coverart.upstream_failed");
/// An upstream responded with HTTP 429/503 or quota exhaustion; cooldown armed.
pub const RATE_LIMITED: LogEvent = LogEvent::new("coverart.rate_limited");
/// A candidate image failed URL, MIME, size, dimension, or decode checks.
pub const IMAGE_REJECTED: LogEvent = LogEvent::new("coverart.image_rejected");
