//! Log events emitted by the `api` module.

use timbre_kernel::LogEvent;

/// Startup summary of native `/api/v1` configuration.
pub const STARTED: LogEvent = LogEvent::new("api.started");
/// A port or blocking call produced an unexpected server failure (`5xx`).
pub const REQUEST_FAILED: LogEvent = LogEvent::new("api.request_failed");
/// The caller's device stream profile could not be read; server defaults were used.
pub const DEVICE_PROFILE_UNREADABLE: LogEvent = LogEvent::new("api.device_profile_unreadable");
/// A sanitized client crash or playback-error report was accepted and stored.
pub const DIAGNOSTIC_REPORT_RECEIVED: LogEvent = LogEvent::new("api.diagnostic_report_received");
/// Storing a validated diagnostic report to disk failed.
pub const DIAGNOSTIC_REPORT_FAILED: LogEvent = LogEvent::new("api.diagnostic_report_failed");
