//! Streaming and transcode negotiation wire DTOs for `/api/v1`.

use crate::envelope::deserialize_codec_list;
use serde::{Deserialize, Serialize};

/// Request body for `POST /api/v1/stream/{id}/decision`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamDecisionRequest {
    /// Audio codecs the client can decode directly without transcoding
    /// (for example `["flac", "opus", "mp3", "aac", "alac", "vorbis", "pcm"]`).
    #[serde(default, deserialize_with = "deserialize_codec_list")]
    pub direct_play_codecs: Option<Vec<String>>,
    /// Preferred transcode target codecs in priority order (`"opus"`, `"aac"`, `"mp3"`).
    #[serde(default, deserialize_with = "deserialize_codec_list")]
    pub transcode_targets: Option<Vec<String>>,
    /// Maximum bitrate ceiling in kbps.
    #[serde(default)]
    pub max_bitrate_kbps: Option<u32>,
    /// Maximum audio channel count ceiling.
    #[serde(default)]
    pub max_channels: Option<u8>,
    /// Maximum sample rate ceiling in Hz.
    #[serde(default)]
    pub max_sample_rate: Option<u32>,
}

/// Source stream properties inspected during playback negotiation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StreamSourceWire {
    /// Canonical container identifier.
    pub container: String,
    /// Canonical audio codec identifier.
    pub codec: String,
    /// Source bitrate in kbps, when known.
    pub bitrate_kbps: Option<u32>,
    /// Source sample rate in Hz, when known.
    pub sample_rate: Option<u32>,
    /// Source channel count, when known.
    pub channels: Option<u8>,
    /// Bits per sample, when applicable.
    pub bit_depth: Option<u8>,
    /// Duration in milliseconds.
    pub duration_ms: u64,
    /// Encoded file size in bytes.
    pub size: u64,
}

/// Selected transcode output parameters when `mode == "transcode"`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TranscodeTargetWire {
    /// Output codec (`"opus"`, `"mp3"`, `"aac"`).
    pub codec: &'static str,
    /// Output container (`"ogg"`, `"mp3"`, `"aac"`).
    pub container: &'static str,
    /// Effective output bitrate in kbps.
    pub bitrate_kbps: u32,
    /// Output sample rate in Hz.
    pub sample_rate: u32,
    /// Output channel count.
    pub channels: u8,
}

/// Response payload for `POST /api/v1/stream/{id}/decision`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StreamDecisionWire {
    /// Either `"direct"` or `"transcode"`.
    pub mode: &'static str,
    /// Selected transcode target parameters when `mode == "transcode"`.
    pub target: Option<TranscodeTargetWire>,
    /// Primary reason direct play was not selected, when `mode == "transcode"`.
    pub reason: Option<&'static str>,
    /// Source track stream properties.
    pub source: StreamSourceWire,
    /// Whether the resolved playable stream is a truncated preview rather than
    /// the full recording. Always `false` once Smart Source Resolver or
    /// fallback substitutes a full local or cross-provider stream.
    pub is_preview: bool,
    /// Label of the source serving the track when substituted (`"library"` or
    /// the fallback provider id).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_source: Option<String>,
    /// Wire identifier of the resolved track when substituted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_id: Option<String>,
}

impl StreamDecisionWire {
    /// Attach preview status and optional Smart Source Resolver substitution
    /// metadata to a playback decision wire payload.
    #[must_use]
    pub fn with_resolution(
        mut self,
        is_preview: bool,
        resolved_source: Option<String>,
        resolved_id: Option<String>,
    ) -> Self {
        self.is_preview = is_preview;
        self.resolved_source = resolved_source;
        self.resolved_id = resolved_id;
        self
    }
}
