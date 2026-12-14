//! The updates module's log events.

use timbre_kernel::LogEvent;

/// The background check job runs one pass.
pub const CHECK: LogEvent = LogEvent::new("updates.check");
/// A check pass failed; the next one tries again.
pub const CHECK_FAILED: LogEvent = LogEvent::new("updates.check_failed");
/// The background check is turned off by config or environment.
pub const CHECK_DISABLED: LogEvent = LogEvent::new("updates.check_disabled");
/// A check found the latest release of a repository.
pub const CHECKED: LogEvent = LogEvent::new("updates.checked");
/// A newer server release than the running one is out.
pub const AVAILABLE: LogEvent = LogEvent::new("updates.available");
/// The update cache could not be written.
pub const CACHE_FAILED: LogEvent = LogEvent::new("updates.cache_failed");
/// `timbre update` replaced the server binary.
pub const SERVER_UPDATED: LogEvent = LogEvent::new("updates.server_updated");
/// `timbre providers update` replaced plugin binaries and their pins.
pub const PLUGINS_UPDATED: LogEvent = LogEvent::new("updates.plugins_updated");
