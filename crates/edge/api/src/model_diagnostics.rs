//! Wire DTOs for server diagnostic bundles (`GET /api/v1/diagnostics/bundle`)
//! and client crash/playback-error report ingestion
//! (`POST /api/v1/diagnostics/reports`).

use crate::failures::{SERIALIZATION_FAILED, WireError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Hard maximum raw JSON body size accepted by `POST /api/v1/diagnostics/reports`.
pub const MAX_REPORT_BODY_BYTES: usize = 64 * 1024;
/// Maximum number of entries allowed in `DiagnosticReportRequest::context`.
pub const MAX_REPORT_CONTEXT_ENTRIES: usize = 32;
/// Maximum number of log lines allowed in `DiagnosticReportRequest::recent_logs`.
pub const MAX_REPORT_LOG_LINES: usize = 100;

/// Server runtime identity and uptime included in a diagnostic bundle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DiagnosticServerWire {
    /// Server package version.
    pub version: &'static str,
    /// Native API protocol version (`"v1"`).
    pub protocol: &'static str,
    /// Host operating system (`std::env::consts::OS`).
    pub os: &'static str,
    /// Host CPU architecture (`std::env::consts::ARCH`).
    pub arch: &'static str,
    /// Elapsed server uptime in seconds since module registration.
    pub uptime_secs: u64,
}

/// Sanitized provider status summary included in a diagnostic bundle (no
/// account handles, tokens, or personal identifiers).
#[expect(
    clippy::struct_excessive_bools,
    reason = "wire DTO exposes independent provider capability and status flags"
)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DiagnosticProviderWire {
    /// Provider identifier (for example `"soundcloud"`).
    pub id: String,
    /// Human-readable display name.
    pub display_name: String,
    /// Real plugin version announced on `HELLO` or cached from disk.
    pub version: String,
    /// Supervisor lifecycle health (`"starting"`, `"ready"`, `"degraded"`, `"failed"`, `"disabled"`).
    pub health: &'static str,
    /// Setup readiness state (`"starting"`, `"ready"`, `"linked"`, `"needs_config"`, `"disabled"`, `"error"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setup_state: Option<&'static str>,
    /// Whether the provider is enabled.
    pub enabled: bool,
    /// Whether browsing and playback work without a linked account.
    pub account_optional: bool,
    /// Whether the calling user has a linked account.
    pub account_linked: bool,
    /// Whether the provider supports search.
    pub supports_search: bool,
    /// Whether the provider supports user collections.
    pub supports_collections: bool,
    /// Last sanitized startup/runtime error message, if any.
    pub last_error: Option<String>,
}

/// One redacted structured log line from the server's in-memory diagnostic ring.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DiagnosticLogWire {
    /// UTC ISO-8601 timestamp.
    pub ts: String,
    /// Severity (`"error"`, `"warn"`, or `"info"`).
    pub level: &'static str,
    /// Typed event name.
    pub event: &'static str,
    /// Request correlation identifier, when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request: Option<String>,
    /// Sanitized structured fields.
    pub fields: BTreeMap<String, String>,
}

/// Response body for `GET /api/v1/diagnostics/bundle`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DiagnosticBundleWire {
    /// Server generation timestamp in Unix milliseconds.
    pub generated_at_ms: u64,
    /// Server version, platform, and uptime summary.
    pub server: DiagnosticServerWire,
    /// Sanitized status of every configured provider plugin.
    pub providers: Vec<DiagnosticProviderWire>,
    /// Maximum capacity of the server's in-memory diagnostic ring buffer.
    pub log_buffer_capacity: usize,
    /// Recent redacted warn, error, and stream-failure log entries (oldest first).
    pub logs: Vec<DiagnosticLogWire>,
}

/// Inbound JSON body for `POST /api/v1/diagnostics/reports`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticReportRequest {
    /// Report category (`"crash"`, `"playback_error"`, `"search_error"`, `"provider_error"`, `"client_error"`, `"other"`).
    pub kind: String,
    /// Client application identifier (defaults to `"timbre-client"` when omitted).
    #[serde(default)]
    pub app: Option<String>,
    /// Client application version string (for example `"0.1.7"`).
    pub app_version: String,
    /// Server version observed by the client, if known.
    #[serde(default)]
    pub server_version: Option<String>,
    /// Client operating system (`"windows"`, `"macos"`, `"linux"`, `"android"`, `"ios"`, `"web"`).
    pub os: String,
    /// Client OS version, if known.
    #[serde(default)]
    pub os_version: Option<String>,
    /// Client CPU architecture, if known.
    #[serde(default)]
    pub arch: Option<String>,
    /// Client deployment mode (`"standalone"`, `"remote"`, `"web"`), if known.
    #[serde(default)]
    pub mode: Option<String>,
    /// Structured Timbre failure code observed by the client, if any.
    #[serde(default)]
    pub error_code: Option<String>,
    /// Structured Timbre failure sub-reason observed by the client, if any.
    #[serde(default)]
    pub error_reason: Option<String>,
    /// Provider identifier associated with the failure, if any.
    #[serde(default)]
    pub provider: Option<String>,
    /// Short human-readable error message (sanitized server-side before storage).
    #[serde(default)]
    pub message: Option<String>,
    /// Optional stack trace or diagnostic summary (sanitized server-side before storage).
    #[serde(default)]
    pub stack: Option<String>,
    /// Optional flat key-value context map (at most 32 entries, sanitized server-side).
    #[serde(default)]
    pub context: Option<BTreeMap<String, String>>,
    /// Optional recent client log lines (at most 100 lines, sanitized server-side).
    #[serde(default)]
    pub recent_logs: Option<Vec<String>>,
    /// Client-side Unix timestamp in milliseconds, if supplied.
    #[serde(default)]
    pub client_timestamp_ms: Option<u64>,
}

/// Sanitized diagnostic report envelope persisted to `data_dir/crash_reports/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StoredDiagnosticReport {
    /// Server-assigned report identifier (`"rpt-<ms>-<seq>"`).
    pub report_id: String,
    /// Server receive timestamp in Unix milliseconds.
    pub received_at_ms: u64,
    /// Receiving server version.
    pub server_version: &'static str,
    /// Validated and redacted client report payload.
    pub report: DiagnosticReportRequest,
}

/// Response body for `POST /api/v1/diagnostics/reports` (`201 Created`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DiagnosticReportAcceptedWire {
    /// Always `true` when accepted and stored.
    pub accepted: bool,
    /// Server-assigned report identifier.
    pub report_id: String,
}

/// Serialize a sanitized [`StoredDiagnosticReport`] to pretty JSON bytes for disk storage.
///
/// # Errors
/// Returns `500 api.serialization_failed` if JSON encoding fails.
pub fn encode_stored_report(stored: &StoredDiagnosticReport) -> Result<Vec<u8>, WireError> {
    serde_json::to_vec_pretty(stored).map_err(|_| {
        WireError::new(
            500,
            SERIALIZATION_FAILED,
            "Failed to encode diagnostic report.",
        )
    })
}
