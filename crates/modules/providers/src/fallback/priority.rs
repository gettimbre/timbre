//! Smart Source Resolver priority ladder, eligible provider selection, and
//! configuration fingerprinting.
//!
//! Default playback priority:
//! `Local (FLAC/ALAC > lossy)` -> `Lossless providers (TIDAL / Qobuz)` ->
//! `other connected providers (Yandex / Spotify / YTM / SoundCloud)`.
//! `bandcamp` is excluded from automatic fallback unless explicitly named in
//! `[providers].fallback_order` (or `[providers].source_priority`).
//! Explicit `[providers].fallback_order` orders reactive fallbacks, and
//! `[providers].source_priority` overrides the proactive upgrade ladder.

use crate::service::ProvidersCore;
use std::fmt::Write as _;
use timbre_edge_crypto::sha256;
use timbre_kernel::catalog::Track;
use timbre_kernel::entity::{Delivery, ProviderId};
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::ProviderHealth;

const LOSSLESS_CODECS: &[&str] = &[
    "flac", "alac", "wav", "aiff", "aif", "pcm", "wv", "wavpack", "ape", "dsf", "dff", "dsd",
];

/// Providers excluded from automatic fallback unless explicitly listed in the
/// configured fallback or priority order.
const OPT_IN_FALLBACK_PROVIDERS: &[&str] = &["bandcamp"];

/// Whether `id` may participate in automatic fallback under `configured_order`.
pub(crate) fn allowed_in_fallback(id: &ProviderId, configured_order: &[ProviderId]) -> bool {
    !OPT_IN_FALLBACK_PROVIDERS.contains(&id.as_str())
        || configured_order.iter().any(|entry| entry == id)
}

/// Whether a local track's codec or filename suffix is lossless.
pub(crate) fn is_local_lossless(codec: Option<&str>, suffix: &str) -> bool {
    let check = |raw: &str| {
        let lower = raw.trim().to_ascii_lowercase();
        LOSSLESS_CODECS
            .iter()
            .any(|name| lower == *name || lower.starts_with("pcm_"))
    };
    codec.is_some_and(check) || check(suffix)
}

/// Quality score for ranking local library matches: lossless strictly beats
/// lossy, then higher bit depth / bitrate wins.
pub(crate) fn local_quality_rank(track: &Track) -> (u8, u32) {
    if is_local_lossless(track.codec.as_deref(), &track.suffix) {
        let depth = u32::from(track.bit_depth.unwrap_or(16));
        let rate = track.sample_rate.unwrap_or(44_100) / 1_000;
        (2, depth.saturating_mul(1_000).saturating_add(rate))
    } else {
        let kbps = track.bitrate_kbps.unwrap_or(0);
        let tier = u8::from(kbps >= 256);
        (tier, kbps)
    }
}

/// Default tier of a remote provider when no explicit priority names it
/// (lower is higher priority).
pub(crate) fn default_provider_tier(id: &str) -> (u8, u8) {
    match id {
        "tidal" => (0, 0),
        "qobuz" => (0, 1),
        "yandex" => (1, 0),
        "spotify" => (2, 0),
        "ytm" => (2, 1),
        "soundcloud" => (2, 2),
        "bandcamp" => (3, 1),
        _ => (3, 0),
    }
}

/// Sort key for a remote provider (smaller wins).
pub(crate) fn provider_rank<'a>(
    id: &'a ProviderId,
    configured_order: &[ProviderId],
) -> (usize, u8, u8, &'a str) {
    if let Some(pos) = configured_order.iter().position(|entry| entry == id) {
        return (pos, 0, 0, id.as_str());
    }
    let (tier, sub) = default_provider_tier(id.as_str());
    (usize::MAX, tier, sub, id.as_str())
}

/// Whether `candidate` sits strictly above `origin` in the proactive Smart
/// Source Resolver ladder.
pub(crate) fn is_strictly_higher(
    candidate: &ProviderId,
    origin: &ProviderId,
    source_priority: &[ProviderId],
) -> bool {
    if candidate == origin {
        return false;
    }
    let cand_pos = source_priority.iter().position(|p| p == candidate);
    let orig_pos = source_priority.iter().position(|p| p == origin);
    match (cand_pos, orig_pos) {
        (Some(c), Some(o)) => c < o,
        (Some(_), None) => true,
        (None, Some(_)) => false,
        (None, None) => {
            default_provider_tier(candidate.as_str()).0 < default_provider_tier(origin.as_str()).0
        }
    }
}

/// Ready providers other than `origin` that can search and stream for `user`,
/// ordered by `order` then the default lossless-first ladder. Opt-in providers
/// such as `bandcamp` are excluded unless explicitly listed in `order`.
pub(crate) fn eligible_providers(
    core: &ProvidersCore,
    user: &UserName,
    origin: Option<&ProviderId>,
    order: &[ProviderId],
) -> Vec<ProviderId> {
    let mut eligible: Vec<ProviderId> = core
        .supervisor
        .summaries()
        .into_iter()
        .filter(|slot| {
            let id = &slot.descriptor.id;
            origin != Some(id)
                && allowed_in_fallback(id, order)
                && slot.health == ProviderHealth::Ready
                && core.breaker.allows_speculative(id)
                && slot.descriptor.supports_search
                && slot
                    .descriptor
                    .deliveries
                    .iter()
                    .any(|d| matches!(d, Delivery::Bytes | Delivery::Timed))
                && (!slot.requires_account || core.accounts.get(user, id).is_some())
        })
        .map(|slot| slot.descriptor.id)
        .collect();
    eligible.sort_by(|a, b| provider_rank(a, order).cmp(&provider_rank(b, order)));
    eligible
}

/// Ready providers strictly higher than `origin` in the Smart Source Resolver
/// upgrade ladder.
pub(crate) fn higher_priority_providers(
    core: &ProvidersCore,
    user: &UserName,
    origin: &ProviderId,
) -> Vec<ProviderId> {
    let priority = core
        .settings()
        .map_or_else(|_| Vec::new(), |settings| settings.source_priority.clone());
    eligible_providers(core, user, Some(origin), &priority)
        .into_iter()
        .filter(|candidate| is_strictly_higher(candidate, origin, &priority))
        .collect()
}

/// Stable fingerprint of resolver settings and ready providers for `user`.
/// Any change in `[providers]` config, plugin enablement, or linked accounts
/// produces a different hash, invalidating cached SQLite matches.
pub(crate) fn config_fingerprint(core: &ProvidersCore, user: &UserName) -> String {
    let mut material = String::from("v2|");
    if let Ok(settings) = core.settings() {
        let _ = write!(
            material,
            "fb={}|sr={}|order=",
            settings.fallback_enabled, settings.smart_resolver_enabled
        );
        for id in &settings.fallback_order {
            material.push_str(id.as_str());
            material.push(',');
        }
        material.push_str("|prio=");
        for id in &settings.source_priority {
            material.push_str(id.as_str());
            material.push(',');
        }
    }
    material.push_str("|ready=");
    let mut slots: Vec<(String, bool)> = core
        .supervisor
        .summaries()
        .into_iter()
        .filter(|slot| slot.health == ProviderHealth::Ready)
        .map(|slot| {
            let linked = core.accounts.is_linked(user, &slot.descriptor.id);
            (slot.descriptor.id.as_str().to_owned(), linked)
        })
        .collect();
    slots.sort();
    for (id, linked) in slots {
        let _ = write!(material, "{id}:{linked},");
    }
    let digest = sha256(material.as_bytes());
    let mut hex = String::with_capacity(64);
    for b in digest.as_bytes() {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn pid(raw: &str) -> ProviderId {
        ProviderId::parse(raw).expect("valid provider id")
    }

    fn local_track(codec: Option<&str>, suffix: &str, kbps: Option<u32>) -> Track {
        Track {
            id: "tr-1".to_owned(),
            title: "Song".to_owned(),
            sort_name: None,
            album_id: "al-1".to_owned(),
            album: "Album".to_owned(),
            display_artist: "Artist".to_owned(),
            display_album_artist: "Artist".to_owned(),
            display_composer: String::new(),
            credits: Vec::new(),
            track_number: None,
            disc_number: None,
            year: None,
            genres: Vec::new(),
            musicbrainz_id: None,
            isrc: Vec::new(),
            moods: Vec::new(),
            bpm: None,
            comment: None,
            media_type: None,
            explicit_status: None,
            movements: Vec::new(),
            groupings: Vec::new(),
            works: Vec::new(),
            show_movement: None,
            replay_gain: timbre_kernel::catalog::ReplayGain::default(),
            cover_art: None,
            duration: Duration::from_secs(200),
            size: 1_000,
            bitrate_kbps: kbps,
            sample_rate: Some(44_100),
            channels: Some(2),
            bit_depth: Some(16),
            suffix: suffix.to_owned(),
            container: codec.map(str::to_owned),
            codec: codec.map(str::to_owned),
            validator: None,
            created: SystemTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn lossless_local_tracks_outrank_lossy_ones() {
        let flac = local_track(Some("flac"), "flac", None);
        let alac = local_track(Some("alac"), "m4a", None);
        let mp3_320 = local_track(Some("mp3"), "mp3", Some(320));
        let opus_128 = local_track(Some("opus"), "opus", Some(128));
        assert!(local_quality_rank(&flac) > local_quality_rank(&mp3_320));
        assert!(local_quality_rank(&alac) > local_quality_rank(&mp3_320));
        assert!(local_quality_rank(&mp3_320) > local_quality_rank(&opus_128));
    }

    #[test]
    fn default_ladder_orders_lossless_before_other_providers() {
        let mut ids = [
            pid("bandcamp"),
            pid("soundcloud"),
            pid("ytm"),
            pid("yandex"),
            pid("qobuz"),
            pid("tidal"),
            pid("spotify"),
        ];
        ids.sort_by(|a, b| provider_rank(a, &[]).cmp(&provider_rank(b, &[])));
        let names: Vec<&str> = ids.iter().map(ProviderId::as_str).collect();
        assert_eq!(
            names,
            [
                "tidal",
                "qobuz",
                "yandex",
                "spotify",
                "ytm",
                "soundcloud",
                "bandcamp"
            ]
        );
        assert!(is_strictly_higher(&pid("tidal"), &pid("ytm"), &[]));
        assert!(is_strictly_higher(&pid("qobuz"), &pid("yandex"), &[]));
        assert!(is_strictly_higher(
            &pid("soundcloud"),
            &pid("bandcamp"),
            &[]
        ));
        assert!(!is_strictly_higher(
            &pid("bandcamp"),
            &pid("soundcloud"),
            &[]
        ));
        assert!(!is_strictly_higher(&pid("ytm"), &pid("tidal"), &[]));
        assert!(!is_strictly_higher(&pid("qobuz"), &pid("tidal"), &[]));
    }

    #[test]
    fn bandcamp_is_excluded_from_fallback_unless_explicitly_ordered() {
        assert!(!allowed_in_fallback(&pid("bandcamp"), &[]));
        assert!(!allowed_in_fallback(
            &pid("bandcamp"),
            &[pid("tidal"), pid("soundcloud")]
        ));
        assert!(allowed_in_fallback(
            &pid("bandcamp"),
            &[pid("tidal"), pid("bandcamp")]
        ));
        assert!(allowed_in_fallback(&pid("soundcloud"), &[]));
        assert!(allowed_in_fallback(&pid("ytm"), &[]));
    }

    #[test]
    fn explicit_source_priority_overrides_default_tiers() {
        let order = [pid("yandex"), pid("tidal")];
        assert!(is_strictly_higher(&pid("yandex"), &pid("tidal"), &order));
        assert!(is_strictly_higher(&pid("tidal"), &pid("qobuz"), &order));
        assert!(!is_strictly_higher(&pid("qobuz"), &pid("yandex"), &order));
    }
}
