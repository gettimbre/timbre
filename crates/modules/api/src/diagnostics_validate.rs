//! Strict validation and secret redaction for inbound client diagnostic reports
//! (`POST /api/v1/diagnostics/reports`).

use crate::support::ApiError;
use std::collections::BTreeMap;
use timbre_edge_api::model_diagnostics::{
    DiagnosticReportRequest, MAX_REPORT_CONTEXT_ENTRIES, MAX_REPORT_LOG_LINES,
};
use timbre_kernel::{REDACTED, is_secret_field_key, sanitize_single_line, sanitize_text};

const ALLOWED_KINDS: &[&str] = &[
    "crash",
    "playback_error",
    "search_error",
    "provider_error",
    "client_error",
    "other",
];

const MAX_SHORT_LABEL_BYTES: usize = 64;
const MAX_OS_BYTES: usize = 32;
const MAX_MESSAGE_BYTES: usize = 2_048;
const MAX_STACK_BYTES: usize = 16_384;
const MAX_CONTEXT_KEY_BYTES: usize = 64;
const MAX_CONTEXT_VAL_BYTES: usize = 512;
const MAX_LOG_LINE_BYTES: usize = 1_024;

pub(crate) fn validate_and_sanitize_report(
    req: DiagnosticReportRequest,
) -> Result<DiagnosticReportRequest, ApiError> {
    let kind = req.kind.trim().to_ascii_lowercase();
    if !ALLOWED_KINDS.contains(&kind.as_str()) {
        return Err(ApiError::invalid_param(
            "Field `kind` must be one of crash, playback_error, search_error, provider_error, client_error, or other.",
        ));
    }
    let app_version = require_short_label(&req.app_version, MAX_SHORT_LABEL_BYTES, "app_version")?;
    let os = require_short_label(&req.os, MAX_OS_BYTES, "os")?;
    let app = opt_short_label(req.app.as_deref(), MAX_SHORT_LABEL_BYTES)?
        .or_else(|| Some("timbre-client".to_owned()));
    let server_version = opt_short_label(req.server_version.as_deref(), MAX_SHORT_LABEL_BYTES)?;
    let os_version = opt_short_label(req.os_version.as_deref(), MAX_SHORT_LABEL_BYTES)?;
    let arch = opt_short_label(req.arch.as_deref(), MAX_SHORT_LABEL_BYTES)?;
    let mode = opt_short_label(req.mode.as_deref(), MAX_SHORT_LABEL_BYTES)?;
    let error_code = opt_short_label(req.error_code.as_deref(), MAX_SHORT_LABEL_BYTES)?;
    let error_reason = opt_short_label(req.error_reason.as_deref(), MAX_SHORT_LABEL_BYTES)?;
    let provider = opt_short_label(req.provider.as_deref(), MAX_SHORT_LABEL_BYTES)?;

    let message = match req.message {
        Some(raw) if raw.len() > MAX_MESSAGE_BYTES => {
            return Err(ApiError::invalid_param(
                "Field `message` exceeds maximum length of 2048 bytes.",
            ));
        }
        Some(raw) => Some(sanitize_text(&raw)),
        None => None,
    };
    let stack = match req.stack {
        Some(raw) if raw.len() > MAX_STACK_BYTES => {
            return Err(ApiError::invalid_param(
                "Field `stack` exceeds maximum length of 16384 bytes.",
            ));
        }
        Some(raw) => Some(sanitize_text(&raw)),
        None => None,
    };

    let context = sanitize_context(req.context)?;
    let recent_logs = sanitize_logs(req.recent_logs)?;

    Ok(DiagnosticReportRequest {
        kind,
        app,
        app_version,
        server_version,
        os,
        os_version,
        arch,
        mode,
        error_code,
        error_reason,
        provider,
        message,
        stack,
        context,
        recent_logs,
        client_timestamp_ms: req.client_timestamp_ms,
    })
}

fn sanitize_context(
    raw: Option<BTreeMap<String, String>>,
) -> Result<Option<BTreeMap<String, String>>, ApiError> {
    let Some(map) = raw else {
        return Ok(None);
    };
    if map.len() > MAX_REPORT_CONTEXT_ENTRIES {
        return Err(ApiError::invalid_param(
            "Field `context` exceeds maximum of 32 entries.",
        ));
    }
    let mut clean = BTreeMap::new();
    for (k, v) in map {
        let key = k.trim();
        if key.is_empty() || key.len() > MAX_CONTEXT_KEY_BYTES {
            return Err(ApiError::invalid_param(
                "Each `context` key must be 1 to 64 bytes.",
            ));
        }
        if v.len() > MAX_CONTEXT_VAL_BYTES {
            return Err(ApiError::invalid_param(
                "Each `context` value must be at most 512 bytes.",
            ));
        }
        let val = if is_secret_field_key(key) {
            REDACTED.to_owned()
        } else {
            sanitize_single_line(&v)
        };
        clean.insert(sanitize_single_line(key), val);
    }
    Ok(Some(clean))
}

fn sanitize_logs(raw: Option<Vec<String>>) -> Result<Option<Vec<String>>, ApiError> {
    let Some(lines) = raw else {
        return Ok(None);
    };
    if lines.len() > MAX_REPORT_LOG_LINES {
        return Err(ApiError::invalid_param(
            "Field `recent_logs` exceeds maximum of 100 entries.",
        ));
    }
    let mut clean = Vec::with_capacity(lines.len());
    for line in lines {
        if line.len() > MAX_LOG_LINE_BYTES {
            return Err(ApiError::invalid_param(
                "Each `recent_logs` entry must be at most 1024 bytes.",
            ));
        }
        clean.push(sanitize_single_line(&line));
    }
    Ok(Some(clean))
}

fn require_short_label(
    raw: &str,
    max_bytes: usize,
    field: &'static str,
) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > max_bytes || trimmed.chars().any(char::is_control) {
        return Err(ApiError::invalid_param(match field {
            "app_version" => "Field `app_version` must be a non-empty string up to 64 bytes.",
            "os" => "Field `os` must be a non-empty string up to 32 bytes.",
            _ => "Required diagnostic string field is invalid.",
        }));
    }
    Ok(sanitize_single_line(trimmed))
}

fn opt_short_label(raw: Option<&str>, max_bytes: usize) -> Result<Option<String>, ApiError> {
    let Some(text) = raw else {
        return Ok(None);
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > max_bytes || trimmed.chars().any(char::is_control) {
        return Err(ApiError::invalid_param(
            "Optional diagnostic metadata field exceeds 64 bytes or contains control characters.",
        ));
    }
    Ok(Some(sanitize_single_line(trimmed)))
}
