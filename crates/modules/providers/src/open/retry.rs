//! Transient-failure classification and retry logging for remote stream open
//! and locate operations.

use crate::failures::UPSTREAM_ERROR;
use crate::log_events;
use std::time::Duration;
use timbre_edge_fetch::failures as fetch;
use timbre_edge_plugin::failures as plugin;
use timbre_kernel::entity::EntityRef;
use timbre_kernel::{Ctx, Failure, log};

/// Short backoff before retrying a transient locate or upstream fetch error once.
pub(super) const TRANSIENT_RETRY_DELAY: Duration = Duration::from_millis(200);

/// Returns `true` when `failure` looks like a transient transport, timeout, or
/// upstream `429`/`5xx` glitch worth one short retry.
pub(super) fn is_transient_failure(failure: &dyn Failure) -> bool {
    let code = failure.code();
    matches!(
        code,
        plugin::TIMEOUT
            | plugin::UNAVAILABLE
            | plugin::IO_ERROR
            | plugin::BUSY
            | UPSTREAM_ERROR
            | fetch::CONNECT_FAILED
            | fetch::DNS_FAILED
            | fetch::TIMEOUT
            | fetch::UPSTREAM_ERROR
    ) || (code == plugin::RPC_ERROR && matches!(failure.status(), 429 | 500..=599))
}

pub(super) fn is_transient_http_status(status: u16) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504)
}

pub(super) fn note_locate_retry(ctx: &Ctx, provider: &str, track: &EntityRef, err: &dyn Failure) {
    log!(
        ctx,
        warn,
        log_events::LOCATE_RETRIED,
        provider = provider,
        track = track.encode_wire().as_str(),
        code = err.code().as_str(),
        reason = err.reason().unwrap_or("")
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::failures::ProvidersFailure;
    use timbre_edge_plugin::{PluginFailure, UnavailableReason};

    #[test]
    fn transient_classifier_retries_5xx_and_timeouts_but_not_permanent_errors() {
        assert!(is_transient_failure(&PluginFailure::Timeout {
            op: "locate".to_owned(),
            deadline_ms: 10_000,
        }));
        assert!(is_transient_failure(&PluginFailure::RpcError {
            remote_code: "upstream".to_owned(),
            status: 502,
            message: "bad gateway".to_owned(),
            retryable: true,
        }));
        assert!(is_transient_failure(&PluginFailure::RpcError {
            remote_code: "rate_limited".to_owned(),
            status: 429,
            message: "retry later".to_owned(),
            retryable: true,
        }));
        assert!(!is_transient_failure(&ProvidersFailure::TrackUnavailable {
            reason: UnavailableReason::PreviewOnly,
        }));
        assert!(!is_transient_failure(&PluginFailure::RpcError {
            remote_code: "not_found".to_owned(),
            status: 404,
            message: "missing".to_owned(),
            retryable: false,
        }));
    }
}
