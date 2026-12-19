//! Failure codes and typed failures for the `providers` module.

use std::fmt;
use timbre_edge_plugin::UnavailableReason;
use timbre_kernel::providers::ProviderHealthState;
use timbre_kernel::{Failure, FailureCode};

/// Module was invoked before configuration or database wiring completed.
pub const NOT_CONFIGURED: FailureCode = FailureCode::new("providers.not_configured");
/// Invalid `[providers]` configuration entry.
pub const INVALID_CONFIG: FailureCode = FailureCode::new("providers.invalid_config");
/// Requested provider identifier is not configured on this server.
pub const UNKNOWN_PROVIDER: FailureCode = FailureCode::new("providers.unknown_provider");
/// Provider plugin is starting, degraded, or failed and cannot serve requests.
pub const UNAVAILABLE: FailureCode = FailureCode::new("providers.unavailable");
/// User must link or re-link an account for the requested provider.
pub const RELINK_REQUIRED: FailureCode = FailureCode::new("providers.relink_required");
/// Credential vault key is unavailable (for example missing on disk).
pub const VAULT_UNAVAILABLE: FailureCode = FailureCode::new("providers.vault_unavailable");
/// Local vault I/O failure.
pub const VAULT_IO: FailureCode = FailureCode::new("providers.vault_io");
/// Requested remote item, collection, or artwork was not found.
pub const NOT_FOUND: FailureCode = FailureCode::new("providers.not_found");
/// Operation is not supported by this provider or server version.
pub const NOT_SUPPORTED: FailureCode = FailureCode::new("providers.not_supported");
/// Per-user concurrent stream limit reached.
pub const BUSY: FailureCode = FailureCode::new("providers.busy");
/// Malformed client request parameter or entity reference.
pub const BAD_REQUEST: FailureCode = FailureCode::new("providers.bad_request");
/// The caller lacks `providers.manage`.
pub const FORBIDDEN: FailureCode = FailureCode::new("providers.forbidden");
/// Remote artwork download or re-encoding failed.
pub const ART_FETCH_FAILED: FailureCode = FailureCode::new("providers.art_fetch_failed");
/// Requested remote track is unavailable (DRM, preview-only, geo, or removed).
pub const TRACK_UNAVAILABLE: FailureCode = FailureCode::new("providers.track_unavailable");
/// Remote audio stream changed format, length, or validator mid-playback.
pub const FORMAT_CHANGED: FailureCode = FailureCode::new("providers.format_changed");
/// Upstream media origin returned an unexpected HTTP response.
pub const UPSTREAM_ERROR: FailureCode = FailureCode::new("providers.upstream_error");
/// Internal failure inside the providers module.
pub const INTERNAL: FailureCode = FailureCode::new("providers.internal");

/// Typed failures raised by `timbre-providers`.
#[derive(Debug)]
pub enum ProvidersFailure {
    /// Required resource (`SharedDatabase` or module state) is missing.
    NotConfigured,
    /// Invalid `[providers]` configuration.
    InvalidConfig(String),
    /// Provider id is not configured.
    UnknownProvider(String),
    /// Provider plugin is not ready to serve traffic.
    Unavailable(String),
    /// Provider circuit breaker is open; request was fast-failed without contacting the plugin.
    CircuitOpen {
        /// Provider identifier.
        provider: String,
        /// Current degraded/blocked/expired circuit state.
        state: ProviderHealthState,
        /// Seconds remaining until the next half-open probe.
        retry_after_secs: u64,
    },
    /// User has no usable linked account for this provider.
    RelinkRequired(String),
    /// Vault key file is missing or corrupt while accounts exist.
    VaultUnavailable(&'static str),
    /// Filesystem I/O failure reading or writing vault or artwork cache files.
    VaultIo(String),
    /// Target remote entity or artwork was not found.
    NotFound(&'static str),
    /// Requested capability or endpoint is not supported.
    NotSupported(&'static str),
    /// Concurrency cap reached for this user and provider.
    Busy,
    /// Invalid request parameter.
    BadRequest(&'static str),
    /// The caller lacks `providers.manage`.
    Forbidden,
    /// Remote artwork upstream fetch or image decode failed.
    ArtFetchFailed(String),
    /// Remote track cannot be streamed for a closed structured reason.
    TrackUnavailable {
        /// Closed unavailability classification (`drm`, `preview_only`, `geo`, `removed`).
        reason: UnavailableReason,
    },
    /// Upstream audio stream changed format, byte size, or validator mid-playback.
    FormatChanged(String),
    /// Upstream media server returned an unexpected HTTP status or framing error.
    UpstreamError(String),
    /// Unexpected internal error.
    Internal(String),
}

impl ProvidersFailure {
    /// Box this failure into a trait object for `Fallible<T>`.
    pub fn boxed(self) -> Box<dyn Failure> {
        Box::new(self)
    }
}

impl fmt::Display for ProvidersFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConfigured => f.write_str("providers module is not configured"),
            Self::InvalidConfig(reason) => write!(f, "invalid providers configuration: {reason}"),
            Self::UnknownProvider(id) => write!(f, "unknown provider `{id}`"),
            Self::Unavailable(reason) => write!(f, "provider unavailable: {reason}"),
            Self::CircuitOpen {
                provider,
                state,
                retry_after_secs,
            } => write!(
                f,
                "provider `{provider}` circuit open ({}, retry after {retry_after_secs}s)",
                state.as_str()
            ),
            Self::RelinkRequired(id) => write!(f, "account link required for provider `{id}`"),
            Self::VaultUnavailable(reason) => write!(f, "provider vault unavailable: {reason}"),
            Self::VaultIo(reason) => write!(f, "provider storage I/O error: {reason}"),
            Self::NotFound(msg) | Self::NotSupported(msg) | Self::BadRequest(msg) => {
                f.write_str(msg)
            }
            Self::Busy => f.write_str("too many concurrent streams for this provider"),
            Self::Forbidden => f.write_str("providers.manage is required"),
            Self::ArtFetchFailed(reason) => write!(f, "remote artwork fetch failed: {reason}"),
            Self::TrackUnavailable { reason } => {
                write!(f, "remote track unavailable ({})", reason.as_str())
            }
            Self::FormatChanged(reason) => write!(f, "remote stream format changed: {reason}"),
            Self::UpstreamError(reason) => write!(f, "upstream media error: {reason}"),
            Self::Internal(reason) => write!(f, "providers internal error: {reason}"),
        }
    }
}

impl Failure for ProvidersFailure {
    fn code(&self) -> FailureCode {
        match self {
            Self::NotConfigured => NOT_CONFIGURED,
            Self::InvalidConfig(_) => INVALID_CONFIG,
            Self::UnknownProvider(_) => UNKNOWN_PROVIDER,
            Self::CircuitOpen {
                state: ProviderHealthState::AuthExpired,
                ..
            }
            | Self::RelinkRequired(_) => RELINK_REQUIRED,
            Self::Unavailable(_) | Self::CircuitOpen { .. } => UNAVAILABLE,
            Self::VaultUnavailable(_) => VAULT_UNAVAILABLE,
            Self::VaultIo(_) => VAULT_IO,
            Self::NotFound(_) => NOT_FOUND,
            Self::NotSupported(_) => NOT_SUPPORTED,
            Self::Busy => BUSY,
            Self::BadRequest(_) => BAD_REQUEST,
            Self::Forbidden => FORBIDDEN,
            Self::ArtFetchFailed(_) => ART_FETCH_FAILED,
            Self::TrackUnavailable { .. } => TRACK_UNAVAILABLE,
            Self::FormatChanged(_) => FORMAT_CHANGED,
            Self::UpstreamError(_) => UPSTREAM_ERROR,
            Self::Internal(_) => INTERNAL,
        }
    }

    fn status(&self) -> u16 {
        match self {
            Self::NotConfigured | Self::VaultIo(_) | Self::Internal(_) => 500,
            Self::InvalidConfig(_) | Self::BadRequest(_) => 400,
            Self::UnknownProvider(_) | Self::NotFound(_) => 404,
            // `401` belongs to Timbre's own auth; a client would sign out.
            Self::CircuitOpen {
                state: ProviderHealthState::AuthExpired,
                ..
            }
            | Self::RelinkRequired(_)
            | Self::FormatChanged(_) => 409,
            Self::Unavailable(_)
            | Self::VaultUnavailable(_)
            | Self::Busy
            | Self::CircuitOpen { .. } => 503,
            Self::Forbidden => 403,
            Self::NotSupported(_) => 501,
            Self::ArtFetchFailed(_) | Self::UpstreamError(_) => 502,
            Self::TrackUnavailable { reason } => reason.http_status(),
        }
    }

    fn public_message(&self) -> &str {
        match self {
            Self::NotConfigured => "Provider service is not configured.",
            Self::InvalidConfig(_) => "Provider configuration is invalid.",
            Self::UnknownProvider(_) => "Provider was not found.",
            Self::Unavailable(_) => "Provider is temporarily unavailable.",
            Self::CircuitOpen { state, .. } => match state {
                ProviderHealthState::AuthExpired => {
                    "This provider's session expired; please sign in again in Sources."
                }
                ProviderHealthState::IpBlocked => {
                    "This provider is temporarily rate-limited or blocking requests from this server."
                }
                ProviderHealthState::Degraded | ProviderHealthState::Healthy => {
                    "This provider is temporarily degraded and cooling down."
                }
            },
            Self::RelinkRequired(_) => "Please link or re-link your provider account.",
            Self::VaultUnavailable(_) => "Provider credential vault is temporarily unavailable.",
            Self::VaultIo(_) => "Provider storage failed.",
            Self::NotFound(msg) | Self::NotSupported(msg) | Self::BadRequest(msg) => msg,
            Self::Busy => "Too many concurrent streams are open for this provider.",
            Self::Forbidden => "Managing providers needs the providers.manage permission.",
            Self::ArtFetchFailed(_) => "Remote artwork could not be loaded.",
            Self::TrackUnavailable { reason } => match reason {
                UnavailableReason::Drm => {
                    "This track is protected by unsupported DRM and cannot be streamed."
                }
                UnavailableReason::KeyUnavailable => {
                    "This track's audio stream key could not be obtained from the provider."
                }
                UnavailableReason::PreviewOnly => {
                    "Only a truncated preview is available for this track with the current account."
                }
                UnavailableReason::Geo => "This track is unavailable in the server's region.",
                UnavailableReason::Removed => {
                    "This track is no longer available from its provider."
                }
            },
            Self::FormatChanged(_) => {
                "The upstream audio stream changed while playing; please retry playback."
            }
            Self::UpstreamError(_) => "The upstream audio server returned an error.",
            Self::Internal(_) => "Provider request failed unexpectedly.",
        }
    }

    fn reason(&self) -> Option<&str> {
        match self {
            Self::TrackUnavailable { reason } => Some(reason.as_str()),
            Self::UnknownProvider(_) => Some("unknown_provider"),
            Self::Unavailable(_) => Some("provider_unavailable"),
            Self::CircuitOpen { state, .. } => match state {
                ProviderHealthState::AuthExpired => Some("auth_expired"),
                ProviderHealthState::IpBlocked => Some("ip_blocked"),
                ProviderHealthState::Degraded | ProviderHealthState::Healthy => {
                    Some("provider_degraded")
                }
            },
            Self::RelinkRequired(_) => Some("relink_required"),
            Self::VaultUnavailable(_) => Some("vault_unavailable"),
            Self::NotFound(_) => Some("not_found"),
            Self::NotSupported(_) => Some("not_supported"),
            Self::Busy => Some("provider_busy"),
            Self::ArtFetchFailed(_) => Some("art_fetch_failed"),
            Self::FormatChanged(_) => Some("format_changed"),
            Self::UpstreamError(_) => Some("upstream_error"),
            Self::NotConfigured
            | Self::InvalidConfig(_)
            | Self::VaultIo(_)
            | Self::BadRequest(_)
            | Self::Forbidden
            | Self::Internal(_) => None,
        }
    }

    fn retry_after_secs(&self) -> Option<u64> {
        match self {
            Self::CircuitOpen {
                retry_after_secs, ..
            } => Some((*retry_after_secs).max(1)),
            _ => None,
        }
    }

    fn diagnostic_detail(&self) -> Option<String> {
        match self {
            Self::InvalidConfig(_)
            | Self::UnknownProvider(_)
            | Self::Unavailable(_)
            | Self::VaultIo(_)
            | Self::FormatChanged(_)
            | Self::UpstreamError(_)
            | Self::Internal(_) => Some(self.to_string()),
            _ => None,
        }
    }
}
