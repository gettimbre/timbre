//! Structured log events for external lyrics enrichment.

use timbre_kernel::LogEvent;

/// Lyrics were resolved and validated from a public lyrics upstream.
pub const RESOLVED: LogEvent = LogEvent::new("lyrics.resolved");
/// Every enabled public lyrics upstream returned no confident match.
pub const MISSED: LogEvent = LogEvent::new("lyrics.missed");
/// One upstream lyrics query failed transiently; fallback continues.
pub const UPSTREAM_FAILED: LogEvent = LogEvent::new("lyrics.upstream_failed");
/// An upstream responded with HTTP 429/503 or throttling; cooldown armed.
pub const RATE_LIMITED: LogEvent = LogEvent::new("lyrics.rate_limited");
/// A candidate LRC payload failed structural or timestamp validation.
pub const REJECTED: LogEvent = LogEvent::new("lyrics.rejected");
