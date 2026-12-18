//! Policy deciding which pre-audio source failures qualify for automatic
//! Smart Source Fallback onto the local library or another ready provider.

use crate::failures::{
    BUSY, FORMAT_CHANGED, RELINK_REQUIRED, TRACK_UNAVAILABLE, UNAVAILABLE, UPSTREAM_ERROR,
};
use timbre_edge_fetch::failures as fetch;
use timbre_edge_plugin::failures as plugin;
use timbre_kernel::{Failure, FailureCode};

/// Failures of a track's own source, raised before audio is sent, that a
/// copy from elsewhere can answer.
const FALLBACK_CODES: &[FailureCode] = &[
    TRACK_UNAVAILABLE,
    UNAVAILABLE,
    UPSTREAM_ERROR,
    FORMAT_CHANGED,
    BUSY,
    RELINK_REQUIRED,
    plugin::UNAVAILABLE,
    plugin::FAILED,
    plugin::TIMEOUT,
    plugin::IO_ERROR,
    plugin::PROTOCOL_ERROR,
    plugin::BUSY,
    plugin::NOT_FOUND,
    plugin::RELINK_REQUIRED,
    fetch::CONNECT_FAILED,
    fetch::DNS_FAILED,
    fetch::TLS_FAILED,
    fetch::TIMEOUT,
    fetch::UPSTREAM_ERROR,
    fetch::DRM_ENCRYPTED,
    fetch::UNSUPPORTED_CONTAINER,
    fetch::UNSUPPORTED_CODEC,
    fetch::PLAYLIST_INVALID,
    fetch::MASTER_PLAYLIST_UNSUPPORTED,
    fetch::LIVE_PLAYLIST_UNSUPPORTED,
    fetch::PROXY_FAILED,
    fetch::TOO_MANY_REDIRECTS,
    fetch::RESPONSE_TOO_LARGE,
    fetch::FORMAT_CHANGED,
];

/// Returns `true` when `failure` means the track's own provider could not
/// deliver playable audio and another source should be tried before answering
/// the client with an error.
pub(super) fn applies_to(failure: &dyn Failure) -> bool {
    let code = failure.code();
    if FALLBACK_CODES.contains(&code) || code.as_str() == "stream.client_drm" {
        return true;
    }
    code == plugin::RPC_ERROR && matches!(failure.status(), 403 | 404 | 410 | 429 | 451 | 500..=599)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::failures::ProvidersFailure;
    use timbre_edge_fetch::failures::FetchFailure;
    use timbre_edge_plugin::{PluginFailure, UnavailableReason};

    #[test]
    fn transient_and_source_errors_trigger_fallback_while_bad_requests_do_not() {
        assert!(applies_to(&PluginFailure::RpcError {
            remote_code: "upstream".to_owned(),
            status: 502,
            message: "bad gateway".to_owned(),
            retryable: true,
        }));
        assert!(applies_to(&PluginFailure::RpcError {
            remote_code: "rate_limited".to_owned(),
            status: 429,
            message: "slow down".to_owned(),
            retryable: true,
        }));
        assert!(applies_to(&PluginFailure::RpcError {
            remote_code: "not_found".to_owned(),
            status: 404,
            message: "missing".to_owned(),
            retryable: false,
        }));
        assert!(applies_to(&ProvidersFailure::TrackUnavailable {
            reason: UnavailableReason::Geo,
        }));
        assert!(applies_to(&ProvidersFailure::RelinkRequired(
            "yandex".to_owned()
        )));
        assert!(applies_to(&FetchFailure::PlaylistInvalid {
            reason: "empty".to_owned(),
        }));
        assert!(!applies_to(&PluginFailure::RpcError {
            remote_code: "invalid_request".to_owned(),
            status: 400,
            message: "bad arg".to_owned(),
            retryable: false,
        }));
        assert!(!applies_to(&ProvidersFailure::BadRequest("bad")));
    }
}
