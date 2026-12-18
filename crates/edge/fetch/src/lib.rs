//! Outbound DNS-pinned, SSRF-guarded HTTP/HTTPS fetcher and HLS media-playlist
//! parser/streamer for Timbre.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod body;
mod client;
mod guard;
mod headers;
mod hls;
mod transport;
mod url;

pub mod failures;
pub mod log_events;

#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzzing;

pub use body::collect_chunks;
pub use client::{FetchBytesResponse, FetchMethod, FetchRequest, FetchResponse, Fetcher};
pub use guard::{
    DEFAULT_IDLE_TIMEOUT, DEFAULT_MAX_BYTES, DEFAULT_MAX_REDIRECTS, DEFAULT_TIMEOUT, FetchPolicy,
    host_allowed, is_forbidden_ip, is_forbidden_ipv4, is_forbidden_ipv6, is_ip_allowed,
    is_valid_host_pattern, validate_resolved_addrs,
};
pub use headers::{MAX_PLUGIN_HEADER_BYTES, is_forbidden_header_name};
pub use hls::{
    HlsContainer, HlsParseOptions, HlsPlaylist, HlsRefreshFn, HlsRefreshTarget, HlsRefresher,
    HlsSegment, HlsStream, HlsStreamRequest, MAX_HLS_SEGMENTS, parse_media_playlist,
    parse_media_playlist_with_options, seek_segment, stream_hls_segments,
    verify_playlist_compatible, verify_playlist_compatible_with_container,
};
pub use transport::{redact_proxy_url, validate_proxy_url};
