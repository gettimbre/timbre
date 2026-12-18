//! Typed log events emitted by the stream module.

use timbre_kernel::LogEvent;

/// Emitted once per direct or transcoded audio request when the stream finishes,
/// errors, or drops.
pub const AUDIO_SERVED: LogEvent = LogEvent::new("stream.audio_served");

/// Emitted when an input container header disagreed with its decoded sample count
/// and the exact-length transcode backstop padded or closed cleanly at the budget.
pub const LENGTH_MISMATCH: LogEvent = LogEvent::new("stream.length_mismatch");

/// Emitted when a global or per-user concurrency permit cap refuses a stream or
/// transcode request (`503 stream.overloaded`).
pub const OVERLOADED: LogEvent = LogEvent::new("stream.overloaded");

/// Emitted when a remote track id is served from the local file linked onto it
/// (`track` is the requested id, `local` the catalog track that plays).
pub const SOURCE_SUBSTITUTED: LogEvent = LogEvent::new("stream.source_substituted");

/// Emitted when looking up a local link for a remote track failed; the remote
/// source is used instead.
pub const LOCAL_LINK_FAILED: LogEvent = LogEvent::new("stream.local_link_failed");
/// A remote track that its own source could not play is served from a
/// fallback (`source_provider`, `resolved_source`, `match_method`, `elapsed_ms`).
pub const FALLBACK_RESOLVED: LogEvent = LogEvent::new("stream.fallback_resolved");
/// A remote track failed to open or probe and could not be recovered by fallback.
pub const SOURCE_FAILED: LogEvent = LogEvent::new("stream.source_failed");
/// A remote track request was served straight from the bounded disk stream cache.
pub const CACHE_HIT: LogEvent = LogEvent::new("stream.cache_hit");
/// A complete remote audio stream was atomically persisted into the disk LRU cache.
pub const CACHE_STORED: LogEvent = LogEvent::new("stream.cache_stored");
/// Oldest stream cache entries were evicted to enforce `[stream_cache].max_bytes`.
pub const CACHE_EVICTED: LogEvent = LogEvent::new("stream.cache_evicted");
/// Persisting a streamed track into the disk cache failed; playback continued unaffected.
pub const CACHE_WRITE_FAILED: LogEvent = LogEvent::new("stream.cache_write_failed");
