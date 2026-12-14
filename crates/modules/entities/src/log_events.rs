//! Structured log events emitted by the `entities` module.

use timbre_kernel::LogEvent;

/// Periodic transient entity sweep job lifecycle event.
pub const SWEEP: LogEvent = LogEvent::new("entities.sweep");
/// One sweep pass completed across users.
pub const SWEEP_COMPLETED: LogEvent = LogEvent::new("entities.sweep_completed");
/// One sweep pass failed; the next pass runs on schedule.
pub const SWEEP_FAILED: LogEvent = LogEvent::new("entities.sweep_failed");
/// Per-user provider snapshots purged after `ProviderUnlinked`.
pub const PROVIDER_PURGED: LogEvent = LogEvent::new("entities.provider_purged");
/// All entity rows for a removed user purged after `UserRemoved`.
pub const USER_PURGED: LogEvent = LogEvent::new("entities.user_purged");
/// A strong-key pass changed automatic local links or suggestions.
pub const LINKS_RECONCILED: LogEvent = LogEvent::new("entities.links_reconciled");
/// A strong-key pass failed; the entity write that triggered it still committed.
pub const LINK_RECONCILE_FAILED: LogEvent = LogEvent::new("entities.link_reconcile_failed");
/// A user pinned, rejected or reset a local source link.
pub const LINK_OVERRIDDEN: LogEvent = LogEvent::new("entities.link_overridden");
/// A source link was attached through `Entities::upsert_source_link`.
pub const SOURCE_LINKED: LogEvent = LogEvent::new("entities.source_linked");
/// A canonical alias was recorded or removed.
pub const ALIAS_CHANGED: LogEvent = LogEvent::new("entities.alias_changed");
/// A remote track's original bytes were archived into the library and linked.
pub const ARCHIVED: LogEvent = LogEvent::new("entities.archived");
/// An archive request was refused or failed.
pub const ARCHIVE_REFUSED: LogEvent = LogEvent::new("entities.archive_refused");
