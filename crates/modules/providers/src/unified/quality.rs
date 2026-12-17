//! Playability gate and audio quality ranking for unified deduplicated search.
//!
//! Ranking ladder (highest to lowest):
//! `Local Lossless/FLAC > Provider FLAC/Hi-Res > AAC/Opus/Vorbis >=256k >
//!  MP3 >=256k (320k) > Standard lossy (Opus 160 / AAC 192) >
//!  Low lossy (SoundCloud 128 / <=128k) > Catalog-only / DRM / Preview`.

use crate::fallback::priority::is_local_lossless;
use timbre_kernel::catalog::Track;
use timbre_kernel::entity::{AudioFormat, Delivery, EntitySnapshot};
use timbre_kernel::providers::{QualityTier, SourceQuality};

const LOSSLESS_NAMES: &[&str] = &[
    "flac", "alac", "wav", "aiff", "aif", "pcm", "wv", "wavpack", "ape", "dsf", "dff", "dsd",
];

/// Evaluate a local library track's audio quality. Local files are always playable.
pub(crate) fn rank_local_track(track: &Track) -> SourceQuality {
    let codec_raw = track
        .codec
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&track.suffix);
    let codec = canonical_codec(codec_raw);
    if is_local_lossless(track.codec.as_deref(), &track.suffix) {
        let depth = track.bit_depth;
        let rate = track.sample_rate;
        let score = lossless_score(true, true, depth, rate);
        let label = format_lossless_label(codec.as_deref(), depth, rate);
        return SourceQuality {
            tier: QualityTier::LocalLossless,
            score,
            label,
            codec,
            bitrate_kbps: track.bitrate_kbps,
            sample_rate_hz: rate,
            bit_depth: depth,
            lossless: true,
        };
    }
    rank_lossy(true, codec, track.bitrate_kbps)
}

/// Evaluate a remote track snapshot and playability flag.
///
/// `provider_playable` must be `true` only when the provider is ready, supports
/// `Bytes` or `Timed` delivery, and has a linked account if one is required.
pub(crate) fn rank_remote_snapshot(
    provider_id: &str,
    delivery: Delivery,
    snapshot: &EntitySnapshot,
    provider_playable: bool,
) -> (bool, SourceQuality) {
    let is_preview = snapshot.meta.preview.is_some_and(|p| p.is_preview);
    let playable =
        provider_playable && !is_preview && matches!(delivery, Delivery::Bytes | Delivery::Timed);
    if !playable {
        let label = if is_preview { "Preview" } else { "Catalog" };
        return (false, catalog_only_quality(label));
    }

    let mut best: Option<SourceQuality> = None;
    for fmt in &snapshot.meta.formats {
        let candidate = rank_audio_format(fmt);
        if best.as_ref().is_none_or(|cur| candidate.score > cur.score) {
            best = Some(candidate);
        }
    }
    for hint in &snapshot.playable_formats {
        if let Some(candidate) = rank_format_hint(hint)
            && best.as_ref().is_none_or(|cur| candidate.score > cur.score)
        {
            best = Some(candidate);
        }
    }
    let quality = best.unwrap_or_else(|| provider_baseline_quality(provider_id));
    (true, quality)
}

/// Neutral quality placeholder for non-track entities (albums, artists, playlists).
pub(crate) fn non_track_quality(playable: bool) -> SourceQuality {
    SourceQuality {
        tier: if playable {
            QualityTier::LossyStandard
        } else {
            QualityTier::CatalogOnly
        },
        score: if playable { 200_000 } else { 0 },
        label: String::new(),
        codec: None,
        bitrate_kbps: None,
        sample_rate_hz: None,
        bit_depth: None,
        lossless: false,
    }
}

/// Catalog-only / non-playable quality value (score 0 so any playable stream wins).
pub(crate) fn catalog_only_quality(label: &str) -> SourceQuality {
    SourceQuality {
        tier: QualityTier::CatalogOnly,
        score: 0,
        label: label.to_owned(),
        codec: None,
        bitrate_kbps: None,
        sample_rate_hz: None,
        bit_depth: None,
        lossless: false,
    }
}

fn rank_audio_format(fmt: &AudioFormat) -> SourceQuality {
    let codec = canonical_codec(&fmt.codec);
    let is_lossless = fmt.lossless == Some(true)
        || codec
            .as_deref()
            .is_some_and(|c| is_lossless_codec_name(c) && fmt.lossless != Some(false));
    if is_lossless {
        let score = lossless_score(false, true, fmt.bit_depth, fmt.sample_rate_hz);
        let label = format_lossless_label(codec.as_deref(), fmt.bit_depth, fmt.sample_rate_hz);
        return SourceQuality {
            tier: QualityTier::RemoteLossless,
            score,
            label,
            codec,
            bitrate_kbps: fmt.bitrate_kbps,
            sample_rate_hz: fmt.sample_rate_hz,
            bit_depth: fmt.bit_depth,
            lossless: true,
        };
    }
    rank_lossy(false, codec, fmt.bitrate_kbps)
}

/// Parse provider format hint labels such as `"flac"`, `"aac_256"`, `"mp3_320"`,
/// `"opus_webm"`, `"opus_160"`, or `"mp3_128"`.
pub(crate) fn rank_format_hint(raw: &str) -> Option<SourceQuality> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.contains("lossless")
        || lower.contains("hires")
        || lower.contains("hi_res")
        || lower.contains("flac")
        || lower.contains("alac")
        || lower.contains("wav")
    {
        let codec = if lower.contains("alac") {
            Some("alac".to_owned())
        } else if lower.contains("wav") {
            Some("wav".to_owned())
        } else {
            Some("flac".to_owned())
        };
        let hi_res = lower.contains("hires") || lower.contains("hi_res") || lower.contains("24");
        let depth = hi_res.then_some(24);
        let rate = hi_res.then_some(96_000);
        let score = lossless_score(false, true, depth, rate);
        let label = format_lossless_label(codec.as_deref(), depth, rate);
        return Some(SourceQuality {
            tier: QualityTier::RemoteLossless,
            score,
            label,
            codec,
            bitrate_kbps: None,
            sample_rate_hz: rate,
            bit_depth: depth,
            lossless: true,
        });
    }

    let codec = if lower.contains("opus") || lower.contains("webm") {
        Some("opus".to_owned())
    } else if lower.contains("aac") || lower.contains("m4a") || lower.contains("mp4") {
        Some("aac".to_owned())
    } else if lower.contains("vorbis") || lower.contains("ogg") {
        Some("vorbis".to_owned())
    } else if lower.contains("mp3") || lower.contains("mpeg") {
        Some("mp3".to_owned())
    } else {
        None
    };

    let kbps = extract_bitrate_kbps(&lower);
    if codec.is_none() && kbps.is_none() {
        return None;
    }
    Some(rank_lossy(false, codec, kbps))
}

fn provider_baseline_quality(provider_id: &str) -> SourceQuality {
    match provider_id {
        "tidal" | "qobuz" => SourceQuality {
            tier: QualityTier::RemoteLossless,
            score: lossless_score(false, false, Some(16), Some(44_100)),
            label: "FLAC".to_owned(),
            codec: Some("flac".to_owned()),
            bitrate_kbps: None,
            sample_rate_hz: Some(44_100),
            bit_depth: Some(16),
            lossless: true,
        },
        "yandex" => rank_lossy(false, Some("mp3".to_owned()), Some(320)),
        "spotify" => rank_lossy(false, Some("vorbis".to_owned()), Some(320)),
        "ytm" | "youtube" | "ytmusic" => rank_lossy(false, Some("opus".to_owned()), Some(160)),
        "soundcloud" | "sc" | "bandcamp" => rank_lossy(false, Some("mp3".to_owned()), Some(128)),
        _ => rank_lossy(false, None, Some(160)),
    }
}

fn rank_lossy(is_local: bool, codec: Option<String>, bitrate_kbps: Option<u32>) -> SourceQuality {
    let codec_ref = codec.as_deref().unwrap_or("");
    let is_modern = matches!(codec_ref, "opus" | "aac" | "m4a" | "vorbis" | "ogg");
    let effective_kbps = bitrate_kbps.unwrap_or(match codec_ref {
        "aac" | "m4a" | "vorbis" | "ogg" | "mp3" => 192,
        _ => 160,
    });
    let local_bonus: u32 = if is_local { 1_000 } else { 0 };
    let codec_bonus: u32 = match codec_ref {
        "opus" => 400,
        "aac" | "m4a" => 300,
        "vorbis" | "ogg" => 250,
        "mp3" => 100,
        _ => 0,
    };
    let clamped_kbps = effective_kbps.min(999);

    let (tier, base) = if is_modern && effective_kbps >= 256 {
        (QualityTier::LossyHigh, 400_000_u32)
    } else if effective_kbps >= 256 {
        (QualityTier::LossyMp3High, 300_000_u32)
    } else if effective_kbps >= 144 {
        (QualityTier::LossyStandard, 200_000_u32)
    } else {
        (QualityTier::LossyLow, 100_000_u32)
    };

    let score = base
        .saturating_add(local_bonus)
        .saturating_add(codec_bonus)
        .saturating_add(clamped_kbps);
    let label = format_lossy_label(codec.as_deref(), bitrate_kbps);
    SourceQuality {
        tier,
        score,
        label,
        codec,
        bitrate_kbps,
        sample_rate_hz: None,
        bit_depth: None,
        lossless: false,
    }
}

fn lossless_score(
    is_local: bool,
    verified: bool,
    bit_depth: Option<u8>,
    sample_rate_hz: Option<u32>,
) -> u32 {
    let base: u32 = if is_local {
        600_000
    } else if verified {
        550_000
    } else {
        500_000
    };
    let depth = u32::from(bit_depth.unwrap_or(16)).min(32);
    let khz = (sample_rate_hz.unwrap_or(44_100) / 1_000).min(384);
    base.saturating_add(depth.saturating_mul(1_000))
        .saturating_add(khz)
}

fn format_lossless_label(
    codec: Option<&str>,
    bit_depth: Option<u8>,
    sample_rate_hz: Option<u32>,
) -> String {
    let tag = match codec {
        Some("alac") => "ALAC",
        Some("wav") => "WAV",
        Some("aiff" | "aif") => "AIFF",
        Some("dsd" | "dsf" | "dff") => "DSD",
        Some(c) if c.starts_with("pcm") => "PCM",
        _ => "FLAC",
    };
    let hi_res = bit_depth.is_some_and(|d| d >= 24) || sample_rate_hz.is_some_and(|r| r >= 88_200);
    if hi_res && let (Some(depth), Some(rate)) = (bit_depth, sample_rate_hz) {
        let khz = rate / 1_000;
        if khz > 0 {
            return format!("{tag} {depth}/{khz}");
        }
    }
    tag.to_owned()
}

fn format_lossy_label(codec: Option<&str>, bitrate_kbps: Option<u32>) -> String {
    match (codec, bitrate_kbps) {
        (Some("opus"), Some(kbps)) if !(128..256).contains(&kbps) => format!("OPUS {kbps}"),
        (Some("opus"), _) => "OPUS".to_owned(),
        (Some("aac" | "m4a"), Some(kbps)) if kbps > 0 => format!("AAC {kbps}"),
        (Some("aac" | "m4a"), _) => "AAC".to_owned(),
        (Some("mp3" | "vorbis" | "ogg"), Some(kbps)) if kbps > 0 => format!("{kbps}k"),
        (Some("mp3"), _) => "MP3".to_owned(),
        (Some("vorbis" | "ogg"), _) => "OGG".to_owned(),
        (_, Some(kbps)) if kbps > 0 => format!("{kbps}k"),
        (Some(other), _) if !other.is_empty() => other.to_ascii_uppercase(),
        _ => String::new(),
    }
}

fn canonical_codec(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return None;
    }
    let norm = match trimmed.as_str() {
        "m4a" | "mp4a" => "aac",
        "mpeg" | "mp3" => "mp3",
        "ogg" | "vorbis" => "vorbis",
        "webm" => "opus",
        other => other,
    };
    Some(norm.to_owned())
}

fn is_lossless_codec_name(codec: &str) -> bool {
    LOSSLESS_NAMES.contains(&codec) || codec.starts_with("pcm_") || codec == "pcm"
}

fn extract_bitrate_kbps(text: &str) -> Option<u32> {
    for part in text.split(|c: char| !c.is_ascii_digit()) {
        if part.len() < 2 || part.len() > 4 {
            continue;
        }
        if let Ok(val) = part.parse::<u32>()
            && (32..=1500).contains(&val)
        {
            return Some(val);
        }
    }
    None
}
