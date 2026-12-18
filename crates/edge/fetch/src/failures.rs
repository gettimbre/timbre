//! Failure codes and typed failures for `timbre-edge-fetch`.

use std::net::IpAddr;
use timbre_kernel::{Failure, FailureCode};

/// Target or redirect URL could not be parsed safely.
pub const INVALID_URL: FailureCode = FailureCode::new("fetch.invalid_url");
/// URL scheme is not allowed by the active fetch policy.
pub const SCHEME_FORBIDDEN: FailureCode = FailureCode::new("fetch.scheme_forbidden");
/// Destination port is not allowed by the active fetch policy.
pub const PORT_FORBIDDEN: FailureCode = FailureCode::new("fetch.port_forbidden");
/// Destination host is not matched by the active `fetch_hosts` allowlist.
pub const HOST_FORBIDDEN: FailureCode = FailureCode::new("fetch.host_forbidden");
/// Destination or resolved IP address falls in a blocked non-public range.
pub const ADDRESS_FORBIDDEN: FailureCode = FailureCode::new("fetch.address_forbidden");
/// DNS resolution failed or returned no addresses.
pub const DNS_FAILED: FailureCode = FailureCode::new("fetch.dns_failed");
/// Caller supplied a forbidden, malformed or oversized plugin header.
pub const INVALID_HEADER: FailureCode = FailureCode::new("fetch.invalid_header");
/// Redirect chain exceeded the configured hop limit.
pub const TOO_MANY_REDIRECTS: FailureCode = FailureCode::new("fetch.too_many_redirects");
/// TCP connection to the pinned upstream socket address failed.
pub const CONNECT_FAILED: FailureCode = FailureCode::new("fetch.connect_failed");
/// TLS configuration or handshake failed.
pub const TLS_FAILED: FailureCode = FailureCode::new("fetch.tls_failed");
/// Outbound request exceeded its end-to-end timeout budget.
pub const TIMEOUT: FailureCode = FailureCode::new("fetch.timeout");
/// Upstream response exceeded the configured byte limit.
pub const RESPONSE_TOO_LARGE: FailureCode = FailureCode::new("fetch.response_too_large");
/// Upstream returned a protocol error or unexpected failure status.
pub const UPSTREAM_ERROR: FailureCode = FailureCode::new("fetch.upstream_error");
/// HLS media playlist text was malformed or empty.
pub const PLAYLIST_INVALID: FailureCode = FailureCode::new("fetch.playlist_invalid");
/// HLS playlist is a multivariant/master playlist rather than a media playlist.
pub const MASTER_PLAYLIST_UNSUPPORTED: FailureCode =
    FailureCode::new("fetch.master_playlist_unsupported");
/// HLS media playlist omits `#EXT-X-ENDLIST` and live playlists are disallowed.
pub const LIVE_PLAYLIST_UNSUPPORTED: FailureCode =
    FailureCode::new("fetch.live_playlist_unsupported");
/// HLS media playlist declares encryption (`#EXT-X-KEY` with `METHOD != NONE`).
pub const DRM_ENCRYPTED: FailureCode = FailureCode::new("fetch.drm_encrypted");
/// Outbound proxy rejected authentication credentials (`HTTP 407` or SOCKS5 auth).
pub const PROXY_AUTH_FAILED: FailureCode = FailureCode::new("fetch.proxy_auth_failed");
/// Outbound proxy tunnel could not be established or proxy URL is invalid.
pub const PROXY_FAILED: FailureCode = FailureCode::new("fetch.proxy_failed");
/// HLS container cannot be raw-copied directly.
pub const UNSUPPORTED_CONTAINER: FailureCode = FailureCode::new("fetch.unsupported_container");
/// HLS audio codec profile is not supported by downstream decoders (for example HE-AAC).
pub const UNSUPPORTED_CODEC: FailureCode = FailureCode::new("fetch.unsupported_codec");
/// Refreshed HLS playlist no longer matches the original stream structure.
pub const FORMAT_CHANGED: FailureCode = FailureCode::new("fetch.format_changed");

/// Failures raised while validating, executing or parsing outbound fetches.
#[derive(Debug)]
pub enum FetchFailure {
    /// Target or redirect URL is malformed or contains disallowed syntax.
    InvalidUrl {
        /// Human-readable reason (never includes secret query strings).
        reason: String,
    },
    /// URL scheme is forbidden by policy.
    SchemeForbidden {
        /// Lowercased scheme name.
        scheme: String,
    },
    /// Destination port is forbidden by policy.
    PortForbidden {
        /// Rejected TCP port.
        port: u16,
    },
    /// Destination hostname is outside the configured allowlist.
    HostForbidden {
        /// Normalized hostname.
        host: String,
    },
    /// Literal or DNS-resolved IP address is in a blocked range.
    AddressForbidden {
        /// Normalized hostname or literal.
        host: String,
        /// Blocked IP address.
        ip: IpAddr,
    },
    /// DNS lookup failed or yielded zero records.
    DnsFailed {
        /// Target hostname.
        host: String,
        /// Underlying OS resolver reason.
        reason: String,
    },
    /// Plugin-supplied request header failed validation or size cap.
    InvalidHeader {
        /// Reason for rejection (never includes secret header values).
        reason: String,
    },
    /// Upstream redirected more times than permitted.
    TooManyRedirects {
        /// Effective redirect hop ceiling.
        max_hops: usize,
    },
    /// TCP connection to the pinned address failed.
    ConnectFailed {
        /// Target host.
        host: String,
        /// Underlying I/O error message.
        reason: String,
    },
    /// TLS handshake or certificate verification failed.
    TlsFailed {
        /// Target host.
        host: String,
        /// Underlying TLS error message.
        reason: String,
    },
    /// Request exceeded the configured total timeout.
    Timeout {
        /// Target host.
        host: String,
    },
    /// Response body exceeded `FetchPolicy::max_bytes`.
    ResponseTooLarge {
        /// Enforced maximum byte limit.
        max_bytes: u64,
    },
    /// Upstream HTTP framing error or unexpected non-success status.
    UpstreamError {
        /// Error summary.
        reason: String,
    },
    /// HLS playlist syntax is invalid or missing required directives.
    PlaylistInvalid {
        /// Parse failure summary.
        reason: String,
    },
    /// HLS playlist is a master playlist (`#EXT-X-STREAM-INF`).
    MasterPlaylistUnsupported,
    /// HLS playlist is live (missing `#EXT-X-ENDLIST`) when `allow_live` is false.
    LivePlaylistUnsupported,
    /// HLS playlist declares encryption via `#EXT-X-KEY` (`METHOD != NONE`).
    DrmEncrypted {
        /// Encryption method string declared by the playlist.
        method: String,
    },
    /// Outbound proxy rejected credentials (`HTTP 407` or SOCKS5 auth failure).
    ProxyAuthFailed,
    /// Outbound proxy configuration or tunnel establishment failed.
    ProxyFailed {
        /// Safe summary (never includes proxy URL or credentials).
        reason: String,
    },
    /// HLS container cannot be raw-copied without transcoding.
    UnsupportedContainer {
        /// Detected container label.
        container: String,
    },
    /// HLS stream codec profile is unsupported (for example HE-AAC SBR/PS).
    UnsupportedCodec {
        /// Detected codec label.
        codec: String,
    },
    /// Re-resolved HLS playlist changed container, segment count or durations.
    FormatChanged {
        /// Mismatch summary.
        reason: String,
    },
}

impl FetchFailure {
    /// Wrap this failure into a boxed kernel [`Failure`].
    pub(crate) fn boxed(self) -> Box<dyn Failure> {
        Box::new(self)
    }
}

impl Failure for FetchFailure {
    fn code(&self) -> FailureCode {
        match self {
            Self::InvalidUrl { .. } => INVALID_URL,
            Self::SchemeForbidden { .. } => SCHEME_FORBIDDEN,
            Self::PortForbidden { .. } => PORT_FORBIDDEN,
            Self::HostForbidden { .. } => HOST_FORBIDDEN,
            Self::AddressForbidden { .. } => ADDRESS_FORBIDDEN,
            Self::DnsFailed { .. } => DNS_FAILED,
            Self::InvalidHeader { .. } => INVALID_HEADER,
            Self::TooManyRedirects { .. } => TOO_MANY_REDIRECTS,
            Self::ConnectFailed { .. } => CONNECT_FAILED,
            Self::TlsFailed { .. } => TLS_FAILED,
            Self::Timeout { .. } => TIMEOUT,
            Self::ResponseTooLarge { .. } => RESPONSE_TOO_LARGE,
            Self::UpstreamError { .. } => UPSTREAM_ERROR,
            Self::PlaylistInvalid { .. } => PLAYLIST_INVALID,
            Self::MasterPlaylistUnsupported => MASTER_PLAYLIST_UNSUPPORTED,
            Self::LivePlaylistUnsupported => LIVE_PLAYLIST_UNSUPPORTED,
            Self::DrmEncrypted { .. } => DRM_ENCRYPTED,
            Self::ProxyAuthFailed => PROXY_AUTH_FAILED,
            Self::ProxyFailed { .. } => PROXY_FAILED,
            Self::UnsupportedContainer { .. } => UNSUPPORTED_CONTAINER,
            Self::UnsupportedCodec { .. } => UNSUPPORTED_CODEC,
            Self::FormatChanged { .. } => FORMAT_CHANGED,
        }
    }

    fn status(&self) -> u16 {
        match self {
            Self::InvalidUrl { .. } | Self::InvalidHeader { .. } => 400,
            Self::SchemeForbidden { .. }
            | Self::PortForbidden { .. }
            | Self::HostForbidden { .. }
            | Self::AddressForbidden { .. } => 403,
            Self::DrmEncrypted { .. } | Self::FormatChanged { .. } => 409,
            Self::UnsupportedContainer { .. } | Self::UnsupportedCodec { .. } => 415,
            Self::MasterPlaylistUnsupported | Self::LivePlaylistUnsupported => 422,
            Self::DnsFailed { .. }
            | Self::TooManyRedirects { .. }
            | Self::ConnectFailed { .. }
            | Self::TlsFailed { .. }
            | Self::ProxyAuthFailed
            | Self::ProxyFailed { .. }
            | Self::ResponseTooLarge { .. }
            | Self::UpstreamError { .. }
            | Self::PlaylistInvalid { .. } => 502,
            Self::Timeout { .. } => 504,
        }
    }

    fn public_message(&self) -> &str {
        match self {
            Self::InvalidUrl { .. } => "The upstream URL is invalid.",
            Self::SchemeForbidden { .. }
            | Self::PortForbidden { .. }
            | Self::HostForbidden { .. }
            | Self::AddressForbidden { .. } => "The upstream destination is not permitted.",
            Self::DnsFailed { .. } | Self::ConnectFailed { .. } | Self::TlsFailed { .. } => {
                "Could not establish a secure connection to the upstream server."
            }
            Self::InvalidHeader { .. } => "The outbound request headers are invalid.",
            Self::TooManyRedirects { .. } => "The upstream server redirected too many times.",
            Self::Timeout { .. } => "The upstream server timed out.",
            Self::ResponseTooLarge { .. } => "The upstream response exceeded the allowed size.",
            Self::UpstreamError { .. } => "The upstream server returned an error.",
            Self::PlaylistInvalid { .. } => "The upstream media playlist is invalid.",
            Self::MasterPlaylistUnsupported => "Master HLS playlists are not supported directly.",
            Self::LivePlaylistUnsupported => "Live HLS playlists are not supported here.",
            Self::DrmEncrypted { .. } => "Encrypted or DRM-protected streams are not supported.",
            Self::ProxyAuthFailed => "The configured outbound proxy rejected authentication.",
            Self::ProxyFailed { .. } => "Could not establish an outbound proxy tunnel.",
            Self::UnsupportedContainer { .. } => "The upstream media container is not supported.",
            Self::UnsupportedCodec { .. } => "The upstream media codec profile is not supported.",
            Self::FormatChanged { .. } => "The upstream stream format changed unexpectedly.",
        }
    }

    fn reason(&self) -> Option<&str> {
        match self {
            Self::InvalidUrl { .. } | Self::InvalidHeader { .. } => {
                Some("invalid_upstream_request")
            }
            Self::SchemeForbidden { .. }
            | Self::PortForbidden { .. }
            | Self::HostForbidden { .. }
            | Self::AddressForbidden { .. } => Some("destination_forbidden"),
            Self::DnsFailed { .. } => Some("dns_failed"),
            Self::ConnectFailed { .. } => Some("connect_failed"),
            Self::TlsFailed { .. } => Some("tls_failed"),
            Self::Timeout { .. } => Some("timeout"),
            Self::TooManyRedirects { .. }
            | Self::ResponseTooLarge { .. }
            | Self::UpstreamError { .. } => Some("upstream_error"),
            Self::PlaylistInvalid { .. }
            | Self::MasterPlaylistUnsupported
            | Self::LivePlaylistUnsupported => Some("playlist_unsupported"),
            Self::DrmEncrypted { .. } => Some("drm"),
            Self::ProxyAuthFailed | Self::ProxyFailed { .. } => Some("proxy_failed"),
            Self::UnsupportedContainer { .. } => Some("unsupported_container"),
            Self::UnsupportedCodec { .. } => Some("unsupported_codec"),
            Self::FormatChanged { .. } => Some("format_changed"),
        }
    }
}
