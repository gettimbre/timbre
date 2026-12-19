//! Classification of provider plugin and upstream media errors into
//! actionable reliability buckets for the per-provider circuit breaker.

use crate::failures::{
    BAD_REQUEST, BUSY, FORBIDDEN, INVALID_CONFIG, NOT_CONFIGURED, NOT_FOUND, NOT_SUPPORTED,
    RELINK_REQUIRED, TRACK_UNAVAILABLE, UNAVAILABLE, UNKNOWN_PROVIDER, UPSTREAM_ERROR, VAULT_IO,
    VAULT_UNAVAILABLE,
};
use timbre_edge_fetch::failures as fetch;
use timbre_edge_plugin::failures as plugin;
use timbre_kernel::Failure;
use timbre_kernel::providers::ProviderHealthState;

/// Normalized reliability class of a failure raised by a provider plugin or
/// its upstream media host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ProviderErrorClass {
    /// Expired session/cookies, revoked token, or login required (`401`/`403`).
    AuthExpired,
    /// Rate limit, bot check, challenge, CAPTCHA, or datacenter IP block (`429`).
    IpBlocked,
    /// Item-level absence or content restriction (`404`/`410`, DRM, geo, preview).
    /// Must never trip a provider-wide circuit breaker.
    NotFound,
    /// Transient transport, timeout, network, proxy, or `5xx` upstream failure.
    Transient,
}

impl ProviderErrorClass {
    /// Map a tripping error class to its exposed [`ProviderHealthState`].
    pub(crate) const fn health_state(self) -> ProviderHealthState {
        match self {
            Self::AuthExpired => ProviderHealthState::AuthExpired,
            Self::IpBlocked => ProviderHealthState::IpBlocked,
            Self::Transient => ProviderHealthState::Degraded,
            Self::NotFound => ProviderHealthState::Healthy,
        }
    }
}

const IP_BLOCKED_MARKERS: &[&str] = &[
    "not a bot",
    "bot check",
    "bot-check",
    "bot_check",
    "captcha",
    "challenge",
    "cloudflare",
    "datacenter",
    "data center",
    "ip blocked",
    "ip_blocked",
    "ip-blocked",
    "rate limit",
    "rate_limit",
    "rate-limit",
    "too many requests",
    "po_token",
    "po token",
];

const AUTH_EXPIRED_MARKERS: &[&str] = &[
    "cookies expired",
    "cookie expired",
    "login required",
    "login_required",
    "sign in required",
    "signin required",
    "session expired",
    "token expired",
    "auth expired",
    "auth_expired",
    "relink required",
    "relink_required",
    "invalid credentials",
    "invalid_grant",
    "unauthorized",
    "authentication required",
    "account expired",
];

/// Classify a failure returned from a provider plugin RPC or upstream media
/// fetch. Returns `None` for local validation, vault, or caller-cancelled
/// errors that say nothing about the external provider's health.
pub(crate) fn classify_provider_failure(failure: &dyn Failure) -> Option<ProviderErrorClass> {
    let code = failure.code();
    let status = failure.status();
    let reason = failure.reason().unwrap_or("");

    // Local / caller / device-flow errors must never count against provider health.
    if matches!(
        code,
        NOT_CONFIGURED
            | INVALID_CONFIG
            | UNKNOWN_PROVIDER
            | BAD_REQUEST
            | NOT_SUPPORTED
            | FORBIDDEN
            | VAULT_UNAVAILABLE
            | VAULT_IO
            | plugin::CANCELLED
            | plugin::AUTH_PENDING
            | plugin::AUTH_SLOW_DOWN
            | plugin::INVALID_CONFIG
            | plugin::CHECKSUM_MISMATCH
    ) {
        return None;
    }

    // Item-level absence or content restriction: provider is reachable.
    if matches!(code, NOT_FOUND | TRACK_UNAVAILABLE | plugin::NOT_FOUND)
        || matches!(status, 404 | 410)
        || matches!(
            reason,
            "not_found" | "removed" | "drm" | "key_unavailable" | "geo" | "preview_only"
        )
    {
        return Some(ProviderErrorClass::NotFound);
    }

    // Check IP block / bot check before generic 403/auth rules so messages like
    // "Sign in to confirm you're not a bot" or 403 Cloudflare challenges classify
    // accurately as IpBlocked.
    let hay = combined_hint_text(failure);
    if status == 429
        || matches!(reason, "rate_limited" | "ip_blocked" | "bot_check")
        || IP_BLOCKED_MARKERS.iter().any(|m| hay.contains(m))
    {
        return Some(ProviderErrorClass::IpBlocked);
    }

    // Auth / cookie expiry / login required.
    if matches!(code, RELINK_REQUIRED | plugin::RELINK_REQUIRED)
        || matches!(status, 401 | 403)
        || matches!(reason, "relink_required" | "auth_expired" | "access_denied")
        || AUTH_EXPIRED_MARKERS.iter().any(|m| hay.contains(m))
    {
        return Some(ProviderErrorClass::AuthExpired);
    }

    // Transient network, timeout, plugin crash/busy, or 5xx upstream failure.
    if matches!(
        code,
        UNAVAILABLE
            | UPSTREAM_ERROR
            | BUSY
            | plugin::TIMEOUT
            | plugin::UNAVAILABLE
            | plugin::FAILED
            | plugin::IO_ERROR
            | plugin::PROTOCOL_ERROR
            | plugin::BUSY
            | plugin::SPAWN_FAILED
            | plugin::HANDSHAKE_FAILED
            | fetch::CONNECT_FAILED
            | fetch::DNS_FAILED
            | fetch::TLS_FAILED
            | fetch::TIMEOUT
            | fetch::UPSTREAM_ERROR
            | fetch::PROXY_FAILED
            | fetch::PROXY_AUTH_FAILED
            | fetch::TOO_MANY_REDIRECTS
            | fetch::RESPONSE_TOO_LARGE
    ) || status == 408
        || (500..=599).contains(&status)
        || code == plugin::RPC_ERROR
    {
        return Some(ProviderErrorClass::Transient);
    }

    None
}

/// Produce a short, user-safe degradation summary for status APIs and logs.
pub(crate) fn degraded_reason_for(class: ProviderErrorClass, failure: &dyn Failure) -> String {
    match class {
        ProviderErrorClass::AuthExpired => {
            "Authentication or cookies expired; please re-login.".to_owned()
        }
        ProviderErrorClass::IpBlocked => {
            if failure.status() == 429 || failure.reason() == Some("rate_limited") {
                "Rate-limited by provider (HTTP 429).".to_owned()
            } else {
                "Blocked by provider bot check or IP challenge.".to_owned()
            }
        }
        ProviderErrorClass::Transient => match failure.reason() {
            Some("timeout") => "Provider timed out repeatedly.".to_owned(),
            Some("provider_busy") => "Provider is overloaded or busy.".to_owned(),
            Some("plugin_transport_error" | "provider_unavailable" | "provider_failed") => {
                "Provider plugin is unavailable or restarting.".to_owned()
            }
            _ => "Repeated upstream or network failures.".to_owned(),
        },
        ProviderErrorClass::NotFound => String::new(),
    }
}

fn combined_hint_text(failure: &dyn Failure) -> String {
    let mut text = String::new();
    if let Some(reason) = failure.reason() {
        text.push_str(reason);
        text.push(' ');
    }
    text.push_str(failure.public_message());
    text.push(' ');
    // Inspect Debug text strictly in-memory for classification (e.g. non-shareable
    // 502 plugin RpcError messages); never expose it to callers or logs.
    let debug = format!("{failure:?}");
    text.push_str(&debug);
    text.to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::failures::ProvidersFailure;
    use timbre_edge_fetch::failures::FetchFailure;
    use timbre_edge_plugin::{PluginFailure, UnavailableReason};

    fn rpc(remote_code: &str, status: u16, message: &str) -> PluginFailure {
        PluginFailure::RpcError {
            remote_code: remote_code.to_owned(),
            status,
            message: message.to_owned(),
            retryable: false,
        }
    }

    #[test]
    fn classifies_auth_ip_not_found_and_transient_errors() {
        assert_eq!(
            classify_provider_failure(&rpc("unauthorized", 401, "login required")),
            Some(ProviderErrorClass::AuthExpired)
        );
        assert_eq!(
            classify_provider_failure(&rpc("forbidden", 403, "cookies expired")),
            Some(ProviderErrorClass::AuthExpired)
        );
        assert_eq!(
            classify_provider_failure(&rpc("upstream", 502, "Session cookies expired")),
            Some(ProviderErrorClass::AuthExpired)
        );
        assert_eq!(
            classify_provider_failure(&rpc("rate_limited", 429, "Too many requests")),
            Some(ProviderErrorClass::IpBlocked)
        );
        assert_eq!(
            classify_provider_failure(&rpc(
                "bot_check",
                403,
                "Sign in to confirm you're not a bot"
            )),
            Some(ProviderErrorClass::IpBlocked)
        );
        assert_eq!(
            classify_provider_failure(&rpc("upstream", 502, "Datacenter IP blocked challenge")),
            Some(ProviderErrorClass::IpBlocked)
        );
        assert_eq!(
            classify_provider_failure(&rpc("not_found", 404, "missing")),
            Some(ProviderErrorClass::NotFound)
        );
        assert_eq!(
            classify_provider_failure(&ProvidersFailure::TrackUnavailable {
                reason: UnavailableReason::Removed,
            }),
            Some(ProviderErrorClass::NotFound)
        );
        assert_eq!(
            classify_provider_failure(&PluginFailure::Timeout {
                op: "locate".to_owned(),
                deadline_ms: 10_000,
            }),
            Some(ProviderErrorClass::Transient)
        );
        assert_eq!(
            classify_provider_failure(&FetchFailure::ConnectFailed {
                host: "cdn.example".to_owned(),
                reason: "reset".to_owned(),
            }),
            Some(ProviderErrorClass::Transient)
        );
        assert_eq!(
            classify_provider_failure(&ProvidersFailure::BadRequest("bad")),
            None
        );
        assert_eq!(
            classify_provider_failure(&PluginFailure::Cancelled { stream_id: 1 }),
            None
        );
    }
}
