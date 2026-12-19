//! RPC error text inspection helpers for classifying provider bot checks,
//! IP blocks, and expired sessions without leaking raw upstream details.

/// Statuses whose plugin message tells the listener what to do next (link an
/// account, wait, pick another track).
const SHAREABLE_STATUSES: [u16; 7] = [401, 403, 404, 409, 410, 429, 451];
const MAX_SHARED_MESSAGE_CHARS: usize = 240;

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
    "authentication required",
    "account expired",
];

/// Device flow pending codes, in the SDK's spelling and the OAuth one.
pub(crate) fn is_pending(code: &str) -> bool {
    matches!(
        code,
        "auth_pending" | "auth.pending" | "authorization_pending"
    )
}

/// Device flow slow-down codes, in the SDK's spelling and the OAuth one.
pub(crate) fn is_slow_down(code: &str) -> bool {
    matches!(code, "auth_slow_down" | "auth.slow_down" | "slow_down")
}

/// Whether `text` matches a known rate-limit, bot-check, challenge, or IP block
/// indicator (checked before auth-expired so messages like "Sign in to confirm
/// you're not a bot" classify as IP/bot blocks).
pub(crate) fn matches_ip_blocked(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    IP_BLOCKED_MARKERS.iter().any(|m| lower.contains(m))
}

/// Whether `text` matches a known expired-cookie or login-required indicator.
pub(crate) fn matches_auth_expired(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    AUTH_EXPIRED_MARKERS.iter().any(|m| lower.contains(m))
}

/// Whether an RPC error's `remote_code` or `message` indicates an IP block or
/// bot check.
pub(crate) fn is_ip_blocked_rpc(remote_code: &str, message: &str) -> bool {
    matches_ip_blocked(remote_code) || matches_ip_blocked(message)
}

/// Whether an RPC error's `remote_code` or `message` indicates expired auth or
/// login required (and not an IP/bot check).
pub(crate) fn is_auth_expired_rpc(remote_code: &str, message: &str) -> bool {
    !is_ip_blocked_rpc(remote_code, message)
        && (matches_auth_expired(remote_code) || matches_auth_expired(message))
}

use crate::failures::PluginFailure;

/// Safe diagnostic summary of a [`PluginFailure`] for logs and admin
/// `last_error` fields (never includes secrets).
pub(crate) fn diagnostic_detail(failure: &PluginFailure) -> Option<String> {
    match failure {
        PluginFailure::ChecksumMismatch {
            expected, actual, ..
        } => Some(format!("expected={expected} actual={actual}")),
        PluginFailure::ProtocolError { detail, .. } => Some(detail.clone()),
        PluginFailure::InvalidConfig { reason }
        | PluginFailure::SpawnFailed { reason }
        | PluginFailure::HandshakeFailed { reason }
        | PluginFailure::Unavailable { reason }
        | PluginFailure::Failed { reason }
        | PluginFailure::IoError { reason } => Some(reason.clone()),
        PluginFailure::Timeout { op, deadline_ms } => {
            Some(format!("op={op} deadline_ms={deadline_ms}"))
        }
        PluginFailure::Busy { active, max } => Some(format!("active={active} max={max}")),
        PluginFailure::RpcError {
            remote_code,
            status,
            ..
        } => Some(format!("remote_code={remote_code} status={status}")),
        PluginFailure::Cancelled { .. } => None,
    }
}

/// Whether a plugin's own error message may reach the client: an actionable
/// status and one short line of plain text with no link, since signed CDN
/// URLs and stack traces must never leave the server.
pub(crate) fn shareable(status: u16, message: &str) -> bool {
    let trimmed = message.trim();
    SHAREABLE_STATUSES.contains(&status)
        && !trimmed.is_empty()
        && trimmed.chars().count() <= MAX_SHARED_MESSAGE_CHARS
        && !trimmed.chars().any(char::is_control)
        && !trimmed.contains("://")
        && !trimmed.contains('{')
}
