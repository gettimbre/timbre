//! The radio module's log events.

use timbre_kernel::LogEvent;

/// A station was created; fields `station`, `user`.
pub const STATION_CREATED: LogEvent = LogEvent::new("radio.station_created");
/// A station changed; fields `station`, `user`, `url_changed`.
pub const STATION_UPDATED: LogEvent = LogEvent::new("radio.station_updated");
/// A station was deleted; fields `station`, `user`.
pub const STATION_DELETED: LogEvent = LogEvent::new("radio.station_deleted");
/// A listener attached to a station; fields `station`, `user`, `listeners`.
pub const LISTENER_JOINED: LogEvent = LogEvent::new("radio.listener_joined");
/// A listener detached; fields `station`, `user`, `reason`, `bytes`, `listeners`.
pub const LISTENER_LEFT: LogEvent = LogEvent::new("radio.listener_left");
/// A listener was refused by a capacity limit; fields `station`, `scope`, `limit`.
pub const OVERLOADED: LogEvent = LogEvent::new("radio.overloaded");
/// The shared upstream of a station started; field `station`.
pub const UPSTREAM_STARTED: LogEvent = LogEvent::new("radio.upstream_started");
/// The upstream answered with audio; fields `station`, `content_type`, `metaint`.
pub const UPSTREAM_CONNECTED: LogEvent = LogEvent::new("radio.upstream_connected");
/// One upstream attempt failed or the stream broke; fields `station`, `code`,
/// `cause` (the underlying fetch code or status), `attempt`.
pub const UPSTREAM_FAILED: LogEvent = LogEvent::new("radio.upstream_failed");
/// The upstream is reconnecting after a break; fields `station`, `attempt`, `delay_ms`.
pub const UPSTREAM_RECONNECTING: LogEvent = LogEvent::new("radio.upstream_reconnecting");
/// The shared upstream of a station ended; fields `station`, `reason`, `bytes`.
pub const UPSTREAM_STOPPED: LogEvent = LogEvent::new("radio.upstream_stopped");
/// The upstream announced a new title; fields `station`, `title`.
pub const TITLE_CHANGED: LogEvent = LogEvent::new("radio.title_changed");
/// An Auto-Radio session started; fields `user`, `session`, `source`, `items`.
pub const AUTO_STARTED: LogEvent = LogEvent::new("radio.auto_started");
/// An Auto-Radio session produced a follow-up batch; fields `user`, `session`, `source`, `items`.
pub const AUTO_BATCH: LogEvent = LogEvent::new("radio.auto_batch");
/// An Auto-Radio session received listener feedback; fields `user`, `session`, `event`.
pub const AUTO_FEEDBACK: LogEvent = LogEvent::new("radio.auto_feedback");
