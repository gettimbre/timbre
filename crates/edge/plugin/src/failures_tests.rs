use crate::failures::{AUTH_PENDING, AUTH_SLOW_DOWN, PluginFailure, RELINK_REQUIRED, RPC_ERROR};
use timbre_kernel::Failure;

fn rpc(code: &str, status: u16) -> PluginFailure {
    PluginFailure::RpcError {
        remote_code: code.to_owned(),
        status,
        message: "waiting".to_owned(),
        retryable: true,
    }
}

#[test]
fn device_flow_codes_become_409_whatever_status_the_plugin_sent() {
    for (code, expected) in [
        ("auth_pending", AUTH_PENDING),
        ("authorization_pending", AUTH_PENDING),
        ("auth.slow_down", AUTH_SLOW_DOWN),
        ("slow_down", AUTH_SLOW_DOWN),
    ] {
        let failure = rpc(code, 400);
        assert_eq!(failure.code(), expected, "{code}");
        assert_eq!(failure.status(), 409, "{code}");
    }
    let other = rpc("denied", 403);
    assert_eq!(other.code(), RPC_ERROR);
    assert_eq!(other.status(), 403);
    assert_eq!(other.reason(), Some("access_denied"));
}

#[test]
fn an_upstream_auth_rejection_asks_for_a_relink_without_answering_401() {
    let failure = rpc("unauthorized", 401);
    assert_eq!(failure.code(), RELINK_REQUIRED);
    assert_eq!(failure.status(), 409);
    assert_eq!(failure.public_message(), "waiting");
    assert_eq!(failure.reason(), Some("relink_required"));
}

#[test]
fn plugin_failures_expose_structured_reasons() {
    assert_eq!(rpc("upstream_err", 502).reason(), Some("upstream_error"));
    assert_eq!(rpc("upstream.bot_check", 503).reason(), Some("bot_check"));
    assert_eq!(
        rpc("upstream.cipher", 502).reason(),
        Some("stream_ciphered")
    );
    assert_eq!(rpc("rate_limit", 429).reason(), Some("rate_limited"));
    assert_eq!(
        PluginFailure::Timeout {
            op: "locate".to_owned(),
            deadline_ms: 10_000,
        }
        .reason(),
        Some("timeout")
    );
    assert_eq!(
        PluginFailure::Unavailable {
            reason: "restarting".to_owned(),
        }
        .reason(),
        Some("provider_unavailable")
    );
}
