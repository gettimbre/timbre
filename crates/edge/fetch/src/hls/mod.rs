//! Pure HLS (RFC 8216) media-playlist model, parser, `O(segments)` seeker
//! and SSRF-guarded segment streamer.

mod parse;
mod refresh;
mod sniff;
mod stream;
mod tags;

use crate::failures::FetchFailure;
use crate::url::Origin;
use std::time::Duration;
use timbre_kernel::Fallible;
use timbre_kernel::media::ByteSpan;

pub use parse::{parse_media_playlist, parse_media_playlist_with_options};
pub use stream::{
    HlsRefreshFn, HlsRefreshTarget, HlsRefresher, HlsStream, HlsStreamRequest, stream_hls_segments,
};

/// Maximum cumulative start-time drift tolerated across a refreshed manifest.
const CUMULATIVE_DRIFT_TOLERANCE: Duration = Duration::from_millis(2);

/// Hard upper bound on segments accepted in a single HLS media playlist.
pub const MAX_HLS_SEGMENTS: usize = 100_000;

/// Audio container family detected for an HLS media playlist.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HlsContainer {
    /// MPEG Layer III frames (`.mp3`), safe for raw concatenation.
    Mp3,
    /// AAC in ADTS framing (`.aac`, `.adts`), safe for raw concatenation.
    Adts,
    /// Fragmented MP4 (`.m4s`, `.mp4`, `.m4a`, `.cmfa`), safe for raw
    /// concatenation when an `#EXT-X-MAP` initialization segment is prepended.
    Fmp4,
    /// MPEG Transport Stream (`.ts`, `.m2ts`); requires demux or transcode.
    MpegTs,
    /// Unrecognized or mixed container; cannot be raw-copied safely.
    Unknown,
}

impl HlsContainer {
    /// Whether this container family supports raw segment concatenation.
    pub const fn allows_raw_copy(self) -> bool {
        matches!(self, Self::Mp3 | Self::Adts | Self::Fmp4)
    }

    /// Whether this container requires demuxing/transcoding instead of raw copy.
    pub const fn needs_transcode(self) -> bool {
        !self.allows_raw_copy()
    }

    /// Canonical lowercase label for diagnostics and errors.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::Adts => "adts",
            Self::Fmp4 => "fmp4",
            Self::MpegTs => "mpegts",
            Self::Unknown => "unknown",
        }
    }

    /// Parse a canonical container hint (for example from a provider locator).
    pub fn parse_hint(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "mp3" | "mpeg" => Some(Self::Mp3),
            "adts" | "aac" => Some(Self::Adts),
            "fmp4" | "mp4" | "m4a" | "isomp4" => Some(Self::Fmp4),
            "mpegts" | "ts" | "m2ts" => Some(Self::MpegTs),
            _ => None,
        }
    }
}

/// Options governing HLS media-playlist parsing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HlsParseOptions {
    /// Accept live playlists that omit `#EXT-X-ENDLIST` (default: `false`).
    pub allow_live: bool,
}

/// One media segment entry in a parsed HLS media playlist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HlsSegment {
    /// Resolved absolute segment URI.
    pub uri: String,
    /// Segment duration parsed from `#EXTINF`.
    pub duration: Duration,
    /// Optional inclusive byte span from `#EXT-X-BYTERANGE`.
    pub byte_range: Option<ByteSpan>,
    /// Active resolved `#EXT-X-MAP` initialization segment URI, if any.
    pub init_map_uri: Option<String>,
    /// Optional inclusive byte span for `init_map_uri`.
    pub init_map_byte_range: Option<ByteSpan>,
}

/// Parsed HLS media playlist ready for seeking and segment streaming.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HlsPlaylist {
    /// Value of `#EXT-X-MEDIA-SEQUENCE` (defaults to `0`).
    pub media_sequence: u64,
    /// Value of `#EXT-X-TARGETDURATION`, when declared.
    pub target_duration: Option<Duration>,
    /// First declared `#EXT-X-MAP` initialization segment URI, if any.
    pub init_map_uri: Option<String>,
    /// Optional byte span for `init_map_uri`.
    pub init_map_byte_range: Option<ByteSpan>,
    /// Ordered resolved media segments.
    pub segments: Vec<HlsSegment>,
    /// Detected audio container classification.
    pub container: HlsContainer,
    /// Sum of `#EXTINF` durations across all segments.
    pub total_duration: Duration,
    /// Whether `#EXT-X-ENDLIST` was present (complete/VOD playlist).
    pub is_vod: bool,
    /// Origin of the manifest URL; plugin headers go only to segments here.
    pub(crate) origin: Origin,
}

impl HlsPlaylist {
    /// Whether this playlist can be raw-copied directly by concatenating
    /// segments (with `#EXT-X-MAP` prepended for `Fmp4`).
    pub fn can_raw_copy(&self) -> bool {
        match self.container {
            HlsContainer::Mp3 | HlsContainer::Adts => true,
            HlsContainer::Fmp4 => self.init_map_uri.is_some(),
            HlsContainer::MpegTs | HlsContainer::Unknown => false,
        }
    }

    /// Whether this playlist requires demuxing/transcoding rather than raw copy.
    pub fn needs_transcode(&self) -> bool {
        !self.can_raw_copy()
    }

    /// Resolve the effective raw-copy container from the playlist extensions
    /// and an optional plugin-declared container hint.
    ///
    /// Rejects `MpegTs`, `Unknown` without a valid declared container, `Fmp4`
    /// without `#EXT-X-MAP`, and any disagreement between detected and
    /// declared containers.
    ///
    /// # Errors
    /// Returns `fetch.unsupported_container` or `fetch.format_changed`.
    pub fn effective_container(&self, declared: Option<HlsContainer>) -> Fallible<HlsContainer> {
        let resolved = match (self.container, declared) {
            (HlsContainer::MpegTs, _) | (_, Some(HlsContainer::MpegTs)) => {
                return Err(FetchFailure::UnsupportedContainer {
                    container: HlsContainer::MpegTs.as_str().to_owned(),
                }
                .boxed());
            }
            (HlsContainer::Unknown, Some(hint)) if hint.allows_raw_copy() => hint,
            (HlsContainer::Unknown, _) => {
                return Err(FetchFailure::UnsupportedContainer {
                    container: HlsContainer::Unknown.as_str().to_owned(),
                }
                .boxed());
            }
            (detected, Some(hint)) if hint != HlsContainer::Unknown && detected != hint => {
                return Err(FetchFailure::FormatChanged {
                    reason: format!(
                        "HLS playlist container {} disagrees with declared {}",
                        detected.as_str(),
                        hint.as_str()
                    ),
                }
                .boxed());
            }
            (detected, _) => detected,
        };
        if resolved == HlsContainer::Fmp4 && self.init_map_uri.is_none() {
            return Err(FetchFailure::UnsupportedContainer {
                container: resolved.as_str().to_owned(),
            }
            .boxed());
        }
        Ok(resolved)
    }
}

/// Locate the segment covering `offset` in `O(segments)` time, returning
/// `(segment_index, actual_start_duration)` with `actual_start_duration <= offset`.
///
/// Offsets at or beyond `playlist.total_duration` clamp to the final segment.
pub fn seek_segment(playlist: &HlsPlaylist, offset: Duration) -> (usize, Duration) {
    if playlist.segments.is_empty() || offset.is_zero() {
        return (0, Duration::ZERO);
    }
    let last_idx = playlist.segments.len() - 1;
    let mut elapsed = Duration::ZERO;
    for (index, segment) in playlist.segments.iter().enumerate() {
        let next = elapsed.saturating_add(segment.duration);
        if offset < next || index == last_idx {
            return (index, elapsed);
        }
        elapsed = next;
    }
    (0, Duration::ZERO)
}

/// Verify that a re-resolved HLS playlist still matches the original stream's
/// detected container, init-map presence, segment count, and cumulative segment
/// start times (within 2 ms to tolerate `#EXTINF` decimal rounding).
///
/// # Errors
/// Returns `fetch.format_changed` if any structural property differs.
pub fn verify_playlist_compatible(expected: &HlsPlaylist, refreshed: &HlsPlaylist) -> Fallible {
    verify_playlist_compatible_with_container(
        expected,
        refreshed,
        expected.container,
        refreshed.container,
    )
}

/// Verify playlist compatibility using explicit effective containers (used when
/// segment URLs omit file extensions and rely on a declared/sniffed container).
///
/// # Errors
/// Returns `fetch.format_changed` if containers, init-map presence, segment
/// count, or cumulative segment start timestamps diverge.
pub fn verify_playlist_compatible_with_container(
    expected: &HlsPlaylist,
    refreshed: &HlsPlaylist,
    expected_container: HlsContainer,
    refreshed_container: HlsContainer,
) -> Fallible {
    if expected_container == HlsContainer::Unknown
        || refreshed_container == HlsContainer::Unknown
        || expected_container != refreshed_container
    {
        return Err(FetchFailure::FormatChanged {
            reason: format!(
                "HLS container changed from {} to {}",
                expected_container.as_str(),
                refreshed_container.as_str()
            ),
        }
        .boxed());
    }
    if expected.init_map_uri.is_some() != refreshed.init_map_uri.is_some() {
        return Err(FetchFailure::FormatChanged {
            reason: "HLS `#EXT-X-MAP` initialization segment presence changed".to_owned(),
        }
        .boxed());
    }
    if expected.segments.len() != refreshed.segments.len() {
        return Err(FetchFailure::FormatChanged {
            reason: format!(
                "HLS segment count changed from {} to {}",
                expected.segments.len(),
                refreshed.segments.len()
            ),
        }
        .boxed());
    }
    let mut expected_cum = Duration::ZERO;
    let mut refreshed_cum = Duration::ZERO;
    for (idx, (orig, next)) in expected
        .segments
        .iter()
        .zip(&refreshed.segments)
        .enumerate()
    {
        expected_cum = expected_cum.saturating_add(orig.duration);
        refreshed_cum = refreshed_cum.saturating_add(next.duration);
        if expected_cum.abs_diff(refreshed_cum) > CUMULATIVE_DRIFT_TOLERANCE {
            return Err(FetchFailure::FormatChanged {
                reason: format!(
                    "HLS cumulative end time at segment {idx} changed from {}ms to {}ms",
                    expected_cum.as_millis(),
                    refreshed_cum.as_millis()
                ),
            }
            .boxed());
        }
    }
    Ok(())
}
