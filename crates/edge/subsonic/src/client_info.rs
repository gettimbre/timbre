//! Bounded JSON parser for OpenSubsonic `getTranscodeDecision` `ClientInfo`
//! request bodies and conversion into kernel [`ClientCapabilities`].

use serde::Deserialize;
use timbre_kernel::media::{ClientCapabilities, CodecProfile, TargetCodec};

/// Maximum JSON request body accepted by `getTranscodeDecision`.
pub const MAX_CLIENT_INFO_BYTES: usize = 64 * 1024;
/// Maximum number of entries in any top-level profile list.
pub const MAX_PROFILES: usize = 64;
/// Maximum number of containers or audio codecs in one direct-play profile.
pub const MAX_INNER_ITEMS: usize = 32;
/// Maximum number of transport protocols in one direct-play profile.
pub const MAX_PROTOCOLS: usize = 8;
/// Maximum number of limitations inside one codec profile.
pub const MAX_LIMITATIONS: usize = 32;
/// Maximum number of values inside one limitation.
pub const MAX_LIMITATION_VALUES: usize = 16;
/// Maximum byte length of any single label inside `ClientInfo`.
pub const MAX_LABEL_BYTES: usize = 64;
/// Maximum expanded direct-play profiles emitted into [`ClientCapabilities`].
pub const MAX_EXPANDED_PROFILES: usize = 128;

/// Deserialized OpenSubsonic `ClientInfo` request body.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ClientInfoWire {
    /// Client application name.
    pub name: Option<String>,
    /// Client platform label.
    pub platform: Option<String>,
    /// Global direct-play max audio bitrate in bits per second.
    pub max_audio_bitrate: Option<u64>,
    /// Global transcode max audio bitrate in bits per second.
    pub max_transcoding_audio_bitrate: Option<u64>,
    /// Direct-play profiles accepted without transcoding.
    pub direct_play_profiles: Vec<DirectPlayProfileWire>,
    /// Preferred transcoding target profiles in priority order.
    pub transcoding_profiles: Vec<TranscodingProfileWire>,
    /// Per-codec constraint overrides.
    pub codec_profiles: Vec<CodecProfileWire>,
}

/// One `directPlayProfiles` entry in `ClientInfo`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DirectPlayProfileWire {
    /// Accepted container names.
    pub containers: Vec<String>,
    /// Accepted audio codec names (empty means any codec in the container).
    pub audio_codecs: Vec<String>,
    /// Supported transport protocols (empty or containing `"http"`).
    pub protocols: Vec<String>,
    /// Maximum audio channel count for this profile.
    pub max_audio_channels: Option<u8>,
}

/// One `transcodingProfiles` entry in `ClientInfo`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TranscodingProfileWire {
    /// Output container name.
    pub container: String,
    /// Output audio codec name.
    pub audio_codec: String,
    /// Transport protocol (`"http"`).
    pub protocol: String,
    /// Maximum audio channel count.
    pub max_audio_channels: Option<u8>,
}

/// One `codecProfiles` entry in `ClientInfo`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CodecProfileWire {
    /// Target codec or profile type.
    pub name: String,
    /// Constraint list (for example `audioBitrate`, `audioSamplerate`, `audioChannels`).
    pub limitations: Vec<CodecLimitationWire>,
}

/// One constraint inside `CodecProfileWire.limitations`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CodecLimitationWire {
    /// Limitation name (`"audioBitrate"`, `"audioSamplerate"`, `"audioChannels"`).
    pub name: String,
    /// Comparison operator (`"LessThanEqual"`, `"Equals"`).
    pub comparison: String,
    /// Stringified value list.
    pub values: Vec<String>,
}

/// Parse a `ClientInfo` JSON body under strict byte, nesting and array caps.
///
/// # Errors
/// Returns a user-safe message if the body is oversized, malformed JSON, or
/// exceeds profile/array bounds.
pub fn parse_client_info(bytes: &[u8]) -> Result<ClientInfoWire, &'static str> {
    if bytes.is_empty() {
        return Err("Request body is required for getTranscodeDecision.");
    }
    if bytes.len() > MAX_CLIENT_INFO_BYTES {
        return Err("ClientInfo payload exceeds the maximum allowed size.");
    }
    let info: ClientInfoWire =
        serde_json::from_slice(bytes).map_err(|_| "Invalid ClientInfo JSON payload.")?;
    if info.direct_play_profiles.len() > MAX_PROFILES
        || info.transcoding_profiles.len() > MAX_PROFILES
        || info.codec_profiles.len() > MAX_PROFILES
    {
        return Err("ClientInfo contains too many profiles.");
    }
    let mut expanded = 0usize;
    for p in &info.direct_play_profiles {
        if p.containers.len() > MAX_INNER_ITEMS
            || p.audio_codecs.len() > MAX_INNER_ITEMS
            || p.protocols.len() > MAX_PROTOCOLS
        {
            return Err("ClientInfo directPlayProfile exceeds maximum array length.");
        }
        if labels_too_long(&p.containers)
            || labels_too_long(&p.audio_codecs)
            || labels_too_long(&p.protocols)
        {
            return Err("ClientInfo label exceeds maximum allowed length.");
        }
        expanded = expanded.saturating_add(p.containers.len());
        if expanded > MAX_EXPANDED_PROFILES {
            return Err("ClientInfo expands to too many directPlay profiles.");
        }
    }
    for p in &info.transcoding_profiles {
        if p.container.len() > MAX_LABEL_BYTES
            || p.audio_codec.len() > MAX_LABEL_BYTES
            || p.protocol.len() > MAX_LABEL_BYTES
        {
            return Err("ClientInfo label exceeds maximum allowed length.");
        }
    }
    for cp in &info.codec_profiles {
        if cp.name.len() > MAX_LABEL_BYTES || cp.limitations.len() > MAX_LIMITATIONS {
            return Err("ClientInfo codecProfile exceeds allowed bounds.");
        }
        for lim in &cp.limitations {
            if lim.name.len() > MAX_LABEL_BYTES
                || lim.comparison.len() > MAX_LABEL_BYTES
                || lim.values.len() > MAX_LIMITATION_VALUES
                || labels_too_long(&lim.values)
            {
                return Err("ClientInfo limitation exceeds allowed bounds.");
            }
        }
    }
    Ok(info)
}

fn labels_too_long(items: &[String]) -> bool {
    items.iter().any(|s| s.len() > MAX_LABEL_BYTES)
}

/// Map an OpenSubsonic codec/container label to a supported [`TargetCodec`].
#[must_use]
pub fn parse_target_codec(label: &str) -> Option<TargetCodec> {
    TargetCodec::parse(label)
}

/// Convert [`ClientInfoWire`] into kernel [`ClientCapabilities`].
#[must_use]
pub fn to_capabilities(info: &ClientInfoWire) -> ClientCapabilities {
    let mut direct_play = Vec::new();
    for profile in &info.direct_play_profiles {
        if !profile.protocols.is_empty()
            && !profile
                .protocols
                .iter()
                .any(|p| p.eq_ignore_ascii_case("http"))
        {
            continue;
        }
        let mut codecs = Vec::new();
        for codec in &profile.audio_codecs {
            let lower = codec.to_ascii_lowercase();
            if !lower.is_empty() && !codecs.contains(&lower) {
                codecs.push(lower);
            }
        }
        let mut seen_containers = Vec::new();
        for container in &profile.containers {
            if direct_play.len() >= MAX_EXPANDED_PROFILES {
                break;
            }
            let lower = container.to_ascii_lowercase();
            if lower.is_empty() || seen_containers.contains(&lower) {
                continue;
            }
            seen_containers.push(lower.clone());
            direct_play.push(CodecProfile {
                container: lower,
                codecs: codecs.clone(),
                max_bitrate_kbps: None,
                max_channels: profile.max_audio_channels,
                max_sample_rate: None,
            });
        }
    }

    let mut transcode_targets = Vec::new();
    let mut transcode_max_channels: Option<u8> = None;
    for profile in &info.transcoding_profiles {
        if !profile.protocol.is_empty() && !profile.protocol.eq_ignore_ascii_case("http") {
            continue;
        }
        let target = parse_target_codec(&profile.audio_codec)
            .or_else(|| parse_target_codec(&profile.container));
        if let Some(codec) = target {
            if !transcode_targets.contains(&codec) {
                transcode_targets.push(codec);
            }
            if let Some(ch) = profile.max_audio_channels {
                transcode_max_channels = min_opt(transcode_max_channels, Some(ch));
            }
        }
    }

    // OpenSubsonic bitrates are bits/sec; kernel `ClientCapabilities` uses kbps.
    let max_bitrate_kbps = info.max_audio_bitrate.and_then(bps_to_kbps);
    let mut caps = ClientCapabilities {
        direct_play,
        transcode_targets,
        max_bitrate_kbps,
        max_transcode_bitrate_kbps: info.max_transcoding_audio_bitrate.and_then(bps_to_kbps),
        max_channels: None,
        max_transcode_channels: transcode_max_channels,
        max_sample_rate: None,
        max_transcode_sample_rate: None,
    };
    apply_codec_profiles(&mut caps, &info.codec_profiles);
    caps
}

fn apply_codec_profiles(caps: &mut ClientCapabilities, codec_profiles: &[CodecProfileWire]) {
    for cp in codec_profiles {
        let mut cap_bitrate: Option<u32> = None;
        let mut cap_rate: Option<u32> = None;
        let mut cap_channels: Option<u8> = None;
        for lim in &cp.limitations {
            if !is_upper_bound(&lim.comparison) {
                continue;
            }
            let Some(val) = lim.values.first() else {
                continue;
            };
            if lim.name.eq_ignore_ascii_case("audioBitrate")
                && let Ok(bps) = val.parse::<u64>()
            {
                cap_bitrate = min_opt(cap_bitrate, bps_to_kbps(bps));
            } else if lim.name.eq_ignore_ascii_case("audioSamplerate")
                && let Ok(sr) = val.parse::<u32>()
            {
                cap_rate = min_opt(cap_rate, Some(sr));
            } else if lim.name.eq_ignore_ascii_case("audioChannels")
                && let Ok(ch) = val.parse::<u8>()
            {
                cap_channels = min_opt(cap_channels, Some(ch));
            }
        }
        let target_name = cp.name.trim();
        if target_name.is_empty() {
            caps.max_sample_rate = min_opt(caps.max_sample_rate, cap_rate);
            caps.max_channels = min_opt(caps.max_channels, cap_channels);
            for dp in &mut caps.direct_play {
                dp.max_bitrate_kbps = min_opt(dp.max_bitrate_kbps, cap_bitrate);
            }
            continue;
        }
        for dp in &mut caps.direct_play {
            let matches = dp.container.eq_ignore_ascii_case(target_name)
                || dp
                    .codecs
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(target_name));
            if matches {
                dp.max_bitrate_kbps = min_opt(dp.max_bitrate_kbps, cap_bitrate);
                dp.max_sample_rate = min_opt(dp.max_sample_rate, cap_rate);
                dp.max_channels = min_opt(dp.max_channels, cap_channels);
            }
        }
        if parse_target_codec(target_name).is_some_and(|t| caps.transcode_targets.contains(&t)) {
            caps.max_transcode_bitrate_kbps = min_opt(caps.max_transcode_bitrate_kbps, cap_bitrate);
            caps.max_transcode_sample_rate = min_opt(caps.max_transcode_sample_rate, cap_rate);
            caps.max_transcode_channels = min_opt(caps.max_transcode_channels, cap_channels);
        }
    }
}

fn is_upper_bound(comparison: &str) -> bool {
    comparison.is_empty()
        || comparison.eq_ignore_ascii_case("LessThanEqual")
        || comparison.eq_ignore_ascii_case("Equals")
}

fn min_opt<T: Ord>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (a, b) => a.or(b),
    }
}

fn bps_to_kbps(bps: u64) -> Option<u32> {
    if bps == 0 {
        return None;
    }
    let kbps = (bps / 1000).max(1);
    u32::try_from(kbps).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_client_info_separates_bitrates_and_rejects_amplification_bomb() {
        let json = br#"{"name":"Lantern","maxAudioBitrate":1500000,"maxTranscodingAudioBitrate":128000,"directPlayProfiles":[{"containers":["flac"],"audioCodecs":["flac"],"protocols":["http"]},{"containers":["mp3"],"audioCodecs":[],"protocols":["http"]}],"transcodingProfiles":[{"container":"ogg","audioCodec":"opus","protocol":"http","maxAudioChannels":2}],"codecProfiles":[{"name":"mp3","limitations":[{"name":"audioSamplerate","comparison":"LessThanEqual","values":["48000"]}]},{"name":"opus","limitations":[{"name":"audioSamplerate","comparison":"LessThanEqual","values":["48000"]},{"name":"audioBitrate","comparison":"LessThanEqual","values":["96000"]}]}]}"#;
        let info = parse_client_info(json).expect("valid client info");
        let caps = to_capabilities(&info);
        assert_eq!(caps.max_bitrate_kbps, Some(1500));
        assert_eq!(caps.max_transcode_bitrate_kbps, Some(96));
        assert_eq!(caps.max_channels, None);
        assert_eq!(caps.max_transcode_channels, Some(2));
        assert_eq!(caps.max_sample_rate, None);
        assert_eq!(caps.max_transcode_sample_rate, Some(48_000));
        assert_eq!(caps.direct_play.len(), 2);
        // MP3 and Opus codecProfile caps never leak onto FLAC direct play.
        assert_eq!(caps.direct_play[0].max_sample_rate, None);
        assert_eq!(caps.direct_play[0].max_channels, None);
        assert_eq!(caps.direct_play[1].max_sample_rate, Some(48_000));
        assert_eq!(caps.direct_play[1].codecs.len(), 0);

        let big = vec![b' '; MAX_CLIENT_INFO_BYTES + 1];
        assert!(parse_client_info(&big).is_err());

        // Cartesian-product amplification bomb (many containers x many codecs) is rejected.
        let many: Vec<&str> = vec!["a"; MAX_INNER_ITEMS + 1];
        let bomb = serde_json::json!({
            "directPlayProfiles": [{
                "containers": many,
                "audioCodecs": many,
            }]
        })
        .to_string();
        assert!(parse_client_info(bomb.as_bytes()).is_err());
    }
}
