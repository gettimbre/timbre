//! Bounded in-memory sanitized ring buffer capturing recent warnings, errors,
//! and stream-failure events for one-click diagnostic bundles.

use crate::ctx::RequestId;
use crate::log::redact::{sanitize_single_line, truncate_utf8};
use crate::log::redact_keys::is_secret_field_key;
use crate::log::{Level, LogEvent, LogValue, Value, time};
use crate::secret::REDACTED;
use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

/// Maximum number of sanitized diagnostic events retained in memory.
pub const DIAGNOSTIC_RING_CAPACITY: usize = 500;

/// Per-field string length cap stored inside the diagnostic ring buffer.
const MAX_FIELD_BYTES: usize = 512;

/// One sanitized structured log event stored in the diagnostic ring buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagnosticLogEntry {
    /// UTC ISO-8601 timestamp.
    pub ts: String,
    /// Lowercase severity (`"error"`, `"warn"`, or `"info"`).
    pub level: &'static str,
    /// Typed event name (`<module>.<snake_case>`).
    pub event: &'static str,
    /// Request identifier, when emitted during an HTTP request.
    pub request: Option<String>,
    /// Redacted `key = value` pairs.
    pub fields: Vec<(String, String)>,
}

pub(crate) struct DiagnosticRing {
    capacity: usize,
    entries: Mutex<VecDeque<DiagnosticLogEntry>>,
}

impl DiagnosticRing {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: Mutex::new(VecDeque::with_capacity(capacity.min(512))),
        }
    }

    pub(crate) fn record_if_relevant(
        &self,
        now: SystemTime,
        level: Level,
        event: &LogEvent,
        request: Option<RequestId>,
        fields: &[(&'static str, &dyn LogValue)],
    ) {
        if !should_capture(level, event, fields) {
            return;
        }
        let sanitized_fields = fields
            .iter()
            .map(|(k, v)| ((*k).to_owned(), sanitize_field_value(k, v.log_value())))
            .collect();
        let entry = DiagnosticLogEntry {
            ts: time::iso(now),
            level: level.as_str(),
            event: event.as_str(),
            request: request.map(|r| r.to_string()),
            fields: sanitized_fields,
        };
        let mut guard = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if self.capacity == 0 {
            return;
        }
        while guard.len() >= self.capacity {
            guard.pop_front();
        }
        guard.push_back(entry);
    }

    pub(crate) fn snapshot(&self) -> Vec<DiagnosticLogEntry> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .cloned()
            .collect()
    }
}

fn should_capture(
    level: Level,
    event: &LogEvent,
    fields: &[(&'static str, &dyn LogValue)],
) -> bool {
    if level <= Level::Warn {
        return true;
    }
    match event.as_str() {
        "providers.fallback_unresolved" | "stream.fallback_resolved" => true,
        "stream.audio_served" => fields.iter().any(|(key, val)| {
            *key == "outcome"
                && matches!(
                    val.log_value(),
                    Value::Str(outcome)
                        if !matches!(outcome, "full" | "partial" | "head_only" | "not_modified")
                )
        }),
        _ => false,
    }
}

pub(crate) fn sanitize_field_value(key: &str, value: Value<'_>) -> String {
    if is_secret_field_key(key) {
        return REDACTED.to_owned();
    }
    match value {
        Value::Bool(b) => {
            if b {
                "true".to_owned()
            } else {
                "false".to_owned()
            }
        }
        Value::Int(i) => i.to_string(),
        Value::Float(f) if f.is_finite() => f.to_string(),
        Value::Float(_) => "null".to_owned(),
        Value::Redacted => REDACTED.to_owned(),
        Value::Str(s) => truncate_utf8(&sanitize_single_line(s), MAX_FIELD_BYTES),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Secret;
    use std::time::UNIX_EPOCH;

    #[test]
    fn ring_caps_capacity_filters_info_and_redacts_secrets() {
        let ring = DiagnosticRing::new(3);
        let warn_ev = LogEvent::new("kernel.warn_sample");
        let info_ev = LogEvent::new("kernel.info_sample");
        let stream_ev = LogEvent::new("stream.audio_served");

        ring.record_if_relevant(UNIX_EPOCH, Level::Info, &info_ev, None, &[]);
        assert_eq!(ring.snapshot().len(), 0);

        let ok_outcome = "full";
        ring.record_if_relevant(
            UNIX_EPOCH,
            Level::Info,
            &stream_ev,
            None,
            &[("outcome", &ok_outcome as &dyn LogValue)],
        );
        assert_eq!(ring.snapshot().len(), 0);

        let err_outcome = "error";
        let secret = Secret::new("top-secret-token");
        let leaked_msg = "failed X-Timbre-Key: tk_abc123 https://cdn.test/a?token=xyz999";
        ring.record_if_relevant(
            UNIX_EPOCH,
            Level::Info,
            &stream_ev,
            Some(RequestId::new(7)),
            &[
                ("outcome", &err_outcome as &dyn LogValue),
                ("api_key", &"raw-key-value" as &dyn LogValue),
                ("wrapped", &secret as &dyn LogValue),
                ("detail", &leaked_msg as &dyn LogValue),
            ],
        );
        let snap = ring.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].event, "stream.audio_served");
        assert_eq!(snap[0].request.as_deref(), Some("0000000000000007"));
        for (_, v) in &snap[0].fields {
            assert!(!v.contains("raw-key-value"), "{v}");
            assert!(!v.contains("top-secret-token"), "{v}");
            assert!(!v.contains("tk_abc123"), "{v}");
            assert!(!v.contains("xyz999"), "{v}");
        }

        for n in 0_u64..5 {
            ring.record_if_relevant(
                UNIX_EPOCH,
                Level::Warn,
                &warn_ev,
                None,
                &[("seq", &n as &dyn LogValue)],
            );
        }
        let capped = ring.snapshot();
        assert_eq!(capped.len(), 3);
        assert_eq!(capped[0].fields, vec![("seq".to_owned(), "2".to_owned())]);
        assert_eq!(capped[2].fields, vec![("seq".to_owned(), "4".to_owned())]);
    }
}
