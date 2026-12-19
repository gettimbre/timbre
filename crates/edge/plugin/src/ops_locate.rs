//! Wire JSON deserialization for `timbre-provider-v1` `locate` responses
//! (`proxied`, `timed`, `http`, `hls`, `client_drm`) and closed unavailability
//! classifications.

use crate::ops_parse::malformed;
use serde::Deserialize;
use std::collections::BTreeMap;
use timbre_kernel::providers::ClientDrmTicket;
use timbre_kernel::{Fallible, Secret};

/// Closed set of track unavailability reasons a plugin may report from `locate`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UnavailableReason {
    /// Track is protected by unsupported DRM or encrypted media segments.
    Drm,
    /// Upstream only offers a truncated preview (for example subscriber-gated).
    PreviewOnly,
    /// Track is geo-restricted in the current egress region.
    Geo,
    /// Track was removed or made private upstream.
    Removed,
    /// Upstream refused to issue an audio decryption/stream key for this track.
    KeyUnavailable,
}

impl UnavailableReason {
    /// Parse a closed `unavailable.*` plugin error code.
    pub fn from_remote_code(code: &str) -> Option<Self> {
        match code {
            "unavailable.drm" => Some(Self::Drm),
            "unavailable.preview_only" => Some(Self::PreviewOnly),
            "unavailable.geo" => Some(Self::Geo),
            "unavailable.removed" => Some(Self::Removed),
            "unavailable.key" => Some(Self::KeyUnavailable),
            _ => None,
        }
    }

    /// Canonical lowercase reason label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Drm => "drm",
            Self::PreviewOnly => "preview_only",
            Self::Geo => "geo",
            Self::Removed => "removed",
            Self::KeyUnavailable => "key_unavailable",
        }
    }

    /// HTTP status code mapped by the server (`451` for geo, `409` otherwise).
    pub const fn http_status(self) -> u16 {
        match self {
            Self::Geo => 451,
            Self::Drm | Self::PreviewOnly | Self::Removed | Self::KeyUnavailable => 409,
        }
    }
}

/// Resolved remote audio stream location returned by the plugin `locate` RPC.
#[derive(Clone, Debug)]
pub enum LocateOutcome {
    /// Plugin-proxied random-access byte stream (`read` RPC).
    Proxied(LocateProxied),
    /// Plugin-proxied time-seekable stream (`timed` RPC).
    Timed(LocateTimed),
    /// Direct SSRF-guarded HTTP/HTTPS random-access progressive stream.
    Http(LocateHttp),
    /// Direct SSRF-guarded HLS media-playlist stream (`Timed`).
    Hls(LocateHls),
    /// Client-side DRM playback ticket (`409 stream.client_drm` on byte endpoints).
    ClientDrm(ClientDrmTicket),
    /// Structured closed unavailability classification from `locate`.
    Unavailable(UnavailableReason),
}

/// Metadata for a plugin-proxied random-access byte stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocateProxied {
    /// Exact byte size of the audio stream.
    pub size: u64,
    /// Format identifier pinned across refreshes.
    pub format: String,
    /// Wire MIME type (for example `"audio/ogg"`).
    pub mime: String,
    /// Canonical container identifier.
    pub container: String,
    /// Canonical codec identifier.
    pub codec: String,
    /// Bitrate in kbps when known.
    pub bitrate_kbps: Option<u32>,
    /// Sample rate in Hz when known.
    pub sample_rate: Option<u32>,
    /// Channel count when known.
    pub channels: Option<u8>,
    /// Bits per sample when meaningful.
    pub bit_depth: Option<u8>,
    /// Track duration in milliseconds when known.
    pub duration_ms: Option<u64>,
}

/// Metadata for a plugin-proxied time-seekable stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocateTimed {
    /// Wire MIME type.
    pub mime: String,
    /// Canonical container identifier.
    pub container: String,
    /// Canonical codec identifier.
    pub codec: String,
    /// Optional total duration in milliseconds.
    pub duration_ms: Option<u64>,
    /// Whether seeking via `offset_ms` is supported.
    pub seekable: bool,
}

/// Metadata for a direct SSRF-guarded progressive HTTP/HTTPS byte stream.
#[derive(Clone, Debug)]
pub struct LocateHttp {
    /// Upstream signed audio URL (never logged).
    pub url: Secret<String>,
    /// Optional plugin-supplied request headers (never logged).
    pub headers: Secret<Vec<(String, String)>>,
    /// Exact byte length when already known; probed via `Range: bytes=0-0` if `None`.
    pub size: Option<u64>,
    /// Format identifier pinned across refreshes.
    pub format: String,
    /// Opaque variant pin echoed back on mid-stream re-locate.
    pub variant: Option<String>,
    /// Wire MIME type.
    pub mime: String,
    /// Canonical container identifier.
    pub container: String,
    /// Canonical codec identifier.
    pub codec: String,
    /// Bitrate in kbps when known.
    pub bitrate_kbps: Option<u32>,
    /// Sample rate in Hz when known.
    pub sample_rate: Option<u32>,
    /// Channel count when known.
    pub channels: Option<u8>,
    /// Bits per sample when meaningful.
    pub bit_depth: Option<u8>,
    /// Track duration in milliseconds when known.
    pub duration_ms: Option<u64>,
    /// Optional URL expiry timestamp in Unix milliseconds.
    pub expires_at_ms: Option<u64>,
}

/// Metadata for a direct SSRF-guarded HLS media-playlist stream.
#[derive(Clone, Debug)]
pub struct LocateHls {
    /// Upstream signed HLS media playlist URL (never logged).
    pub manifest_url: Secret<String>,
    /// Optional plugin-supplied request headers (never logged).
    pub headers: Secret<Vec<(String, String)>>,
    /// Format identifier pinned across refreshes.
    pub format: String,
    /// Opaque variant pin echoed back on mid-stream re-locate.
    pub variant: Option<String>,
    /// Wire MIME type.
    pub mime: String,
    /// Canonical container identifier (`"fmp4"`, `"adts"`, `"mp3"`).
    pub container: String,
    /// Canonical codec identifier.
    pub codec: String,
    /// Bitrate in kbps when known.
    pub bitrate_kbps: Option<u32>,
    /// Track duration in milliseconds when known.
    pub duration_ms: Option<u64>,
    /// Whether seeking via `offset_ms` is supported.
    pub seekable: bool,
    /// Optional URL expiry timestamp in Unix milliseconds.
    pub expires_at_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum WireHeaders {
    Map(BTreeMap<String, String>),
    Pairs(Vec<(String, String)>),
}

impl Default for WireHeaders {
    fn default() -> Self {
        Self::Pairs(Vec::new())
    }
}

impl WireHeaders {
    fn into_pairs(self) -> Vec<(String, String)> {
        match self {
            Self::Map(map) => map.into_iter().collect(),
            Self::Pairs(pairs) => pairs,
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct WireLocateResp {
    #[serde(default)]
    proxied: Option<WireLocateProxied>,
    #[serde(default)]
    timed: Option<WireLocateTimed>,
    #[serde(default)]
    http: Option<WireLocateHttp>,
    #[serde(default)]
    hls: Option<WireLocateHls>,
    #[serde(default)]
    client_drm: Option<WireClientDrm>,
}

#[derive(Deserialize)]
struct WireLocateProxied {
    size: u64,
    format: String,
    mime: String,
    container: String,
    codec: String,
    #[serde(default)]
    bitrate_kbps: Option<u32>,
    #[serde(default)]
    sample_rate: Option<u32>,
    #[serde(default)]
    channels: Option<u8>,
    #[serde(default)]
    bit_depth: Option<u8>,
    #[serde(default)]
    duration_ms: Option<u64>,
}

#[derive(Deserialize)]
struct WireLocateTimed {
    mime: String,
    container: String,
    codec: String,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    seekable: bool,
}

#[derive(Deserialize)]
struct WireLocateHttp {
    url: String,
    #[serde(default)]
    headers: WireHeaders,
    #[serde(default)]
    size: Option<u64>,
    format: String,
    #[serde(default)]
    variant: Option<String>,
    mime: String,
    container: String,
    codec: String,
    #[serde(default)]
    bitrate_kbps: Option<u32>,
    #[serde(default)]
    sample_rate: Option<u32>,
    #[serde(default)]
    channels: Option<u8>,
    #[serde(default)]
    bit_depth: Option<u8>,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    expires_at_ms: Option<u64>,
}

const fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
struct WireLocateHls {
    manifest_url: String,
    #[serde(default)]
    headers: WireHeaders,
    format: String,
    #[serde(default)]
    variant: Option<String>,
    mime: String,
    container: String,
    codec: String,
    #[serde(default)]
    bitrate_kbps: Option<u32>,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default = "default_true")]
    seekable: bool,
    #[serde(default)]
    expires_at_ms: Option<u64>,
}

#[derive(Deserialize)]
struct WireClientDrm {
    scheme: String,
    storefront: String,
    catalog_id: String,
}

pub(crate) fn parse_locate(raw: WireLocateResp) -> Fallible<LocateOutcome> {
    let count = usize::from(raw.proxied.is_some())
        + usize::from(raw.timed.is_some())
        + usize::from(raw.http.is_some())
        + usize::from(raw.hls.is_some())
        + usize::from(raw.client_drm.is_some());
    if count != 1 {
        return Err(malformed());
    }
    if let Some(p) = raw.proxied {
        return Ok(LocateOutcome::Proxied(LocateProxied {
            size: p.size,
            format: p.format,
            mime: p.mime,
            container: p.container,
            codec: p.codec,
            bitrate_kbps: p.bitrate_kbps,
            sample_rate: p.sample_rate,
            channels: p.channels,
            bit_depth: p.bit_depth,
            duration_ms: p.duration_ms,
        }));
    }
    if let Some(t) = raw.timed {
        return Ok(LocateOutcome::Timed(LocateTimed {
            mime: t.mime,
            container: t.container,
            codec: t.codec,
            duration_ms: t.duration_ms,
            seekable: t.seekable,
        }));
    }
    if let Some(h) = raw.http {
        if h.url.is_empty() || h.format.is_empty() {
            return Err(malformed());
        }
        return Ok(LocateOutcome::Http(LocateHttp {
            url: Secret::new(h.url),
            headers: Secret::new(h.headers.into_pairs()),
            size: h.size,
            format: h.format,
            variant: h.variant.filter(|v| !v.is_empty()),
            mime: h.mime,
            container: h.container,
            codec: h.codec,
            bitrate_kbps: h.bitrate_kbps,
            sample_rate: h.sample_rate,
            channels: h.channels,
            bit_depth: h.bit_depth,
            duration_ms: h.duration_ms,
            expires_at_ms: h.expires_at_ms,
        }));
    }
    if let Some(hls) = raw.hls {
        if hls.manifest_url.is_empty() || hls.format.is_empty() {
            return Err(malformed());
        }
        return Ok(LocateOutcome::Hls(LocateHls {
            manifest_url: Secret::new(hls.manifest_url),
            headers: Secret::new(hls.headers.into_pairs()),
            format: hls.format,
            variant: hls.variant.filter(|v| !v.is_empty()),
            mime: hls.mime,
            container: hls.container,
            codec: hls.codec,
            bitrate_kbps: hls.bitrate_kbps,
            duration_ms: hls.duration_ms,
            seekable: hls.seekable,
            expires_at_ms: hls.expires_at_ms,
        }));
    }
    if let Some(d) = raw.client_drm {
        return Ok(LocateOutcome::ClientDrm(ClientDrmTicket {
            scheme: d.scheme,
            storefront: d.storefront,
            catalog_id: d.catalog_id,
        }));
    }
    Err(malformed())
}
