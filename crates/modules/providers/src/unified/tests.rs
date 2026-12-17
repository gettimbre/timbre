//! Unit tests for unified search deduplication and quality ranking.

use super::dedup::RawCandidate;
use super::quality::{rank_format_hint, rank_local_track, rank_remote_snapshot};
use std::time::{Duration, SystemTime};
use timbre_kernel::catalog::{ReplayGain, Track};
use timbre_kernel::entity::{
    ArtistCreditRef, AudioFormat, Delivery, EntityKind, EntityMeta, EntitySnapshot, PreviewInfo,
    ProviderId,
};
use timbre_kernel::providers::{LIBRARY_SOURCE, QualityTier, SourceQuality};

pub(super) fn pid(raw: &str) -> ProviderId {
    ProviderId::parse(raw).expect("valid provider id")
}

pub(super) fn local_track(
    id: &str,
    title: &str,
    artist: &str,
    codec: Option<&str>,
    kbps: Option<u32>,
    pcm: Option<(u8, u32)>,
) -> Track {
    let suffix = codec.unwrap_or("mp3");
    Track {
        id: id.to_owned(),
        title: title.to_owned(),
        sort_name: None,
        album_id: "al-1".to_owned(),
        album: "Album".to_owned(),
        display_artist: artist.to_owned(),
        display_album_artist: artist.to_owned(),
        display_composer: String::new(),
        credits: Vec::new(),
        track_number: None,
        disc_number: None,
        year: Some(2024),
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
        replay_gain: ReplayGain::default(),
        cover_art: None,
        duration: Duration::from_secs(210),
        size: 10_000_000,
        bitrate_kbps: kbps,
        sample_rate: pcm.map(|(_, r)| r),
        channels: Some(2),
        bit_depth: pcm.map(|(d, _)| d),
        suffix: suffix.to_owned(),
        container: codec.map(str::to_owned),
        codec: codec.map(str::to_owned),
        validator: None,
        created: SystemTime::UNIX_EPOCH,
    }
}

pub(super) fn cand(
    id: &str,
    source: &str,
    title: &str,
    artist: &str,
    duration_ms: Option<u64>,
    quality: SourceQuality,
) -> RawCandidate {
    let playable = quality.tier != QualityTier::CatalogOnly;
    RawCandidate {
        id: id.to_owned(),
        source: source.to_owned(),
        source_name: source.to_owned(),
        kind: EntityKind::Track,
        title: title.to_owned(),
        artists: vec![ArtistCreditRef {
            id: format!("{source}~a1"),
            name: artist.to_owned(),
            role: Some("main".to_owned()),
        }],
        album_ref: None,
        album_name: Some("Album".to_owned()),
        duration_ms,
        isrc: None,
        art_id: None,
        explicit: None,
        track_number: None,
        disc_number: None,
        year: None,
        delivery: if playable {
            Delivery::Bytes
        } else {
            Delivery::ClientDrm
        },
        playable,
        is_preview: false,
        quality,
        in_library: source == LIBRARY_SOURCE,
        is_favorite: false,
        playable_formats: Vec::new(),
        provider_liked: None,
        region: None,
        meta: EntityMeta::default(),
        source_rank: 0,
    }
}

pub(super) fn remote_quality(
    provider: &str,
    delivery: Delivery,
    formats: Vec<AudioFormat>,
    preview: Option<PreviewInfo>,
    provider_playable: bool,
) -> (bool, SourceQuality) {
    let snap = EntitySnapshot {
        title: "Song".to_owned(),
        meta: EntityMeta {
            formats,
            preview,
            ..EntityMeta::default()
        },
        ..EntitySnapshot::default()
    };
    rank_remote_snapshot(provider, delivery, &snap, provider_playable)
}

fn fmt(
    codec: &str,
    kbps: Option<u32>,
    depth: Option<u8>,
    rate: Option<u32>,
    lossless: bool,
) -> AudioFormat {
    AudioFormat {
        codec: codec.to_owned(),
        bitrate_kbps: kbps,
        sample_rate_hz: rate,
        bit_depth: depth,
        lossless: Some(lossless),
    }
}

#[test]
fn quality_ladder_orders_local_lossless_through_catalog_only() {
    let local_hires = rank_local_track(&local_track(
        "tr-1",
        "Song",
        "Artist",
        Some("flac"),
        None,
        Some((24, 96_000)),
    ));
    let local_cd = rank_local_track(&local_track(
        "tr-2",
        "Song",
        "Artist",
        Some("flac"),
        None,
        Some((16, 44_100)),
    ));
    let (_, prov_hires) = remote_quality(
        "tidal",
        Delivery::Bytes,
        vec![fmt("flac", None, Some(24), Some(96_000), true)],
        None,
        true,
    );
    let (_, prov_flac) = remote_quality(
        "qobuz",
        Delivery::Bytes,
        vec![fmt("flac", None, Some(16), Some(44_100), true)],
        None,
        true,
    );
    let (_, aac_256) = remote_quality(
        "apple",
        Delivery::Bytes,
        vec![fmt("aac", Some(256), None, None, false)],
        None,
        true,
    );
    let (_, mp3_320) = remote_quality(
        "yandex",
        Delivery::Bytes,
        vec![fmt("mp3", Some(320), None, None, false)],
        None,
        true,
    );
    let (_, opus_160) = remote_quality(
        "ytm",
        Delivery::Bytes,
        vec![fmt("opus", Some(160), None, None, false)],
        None,
        true,
    );
    let (_, sc_128) = remote_quality(
        "soundcloud",
        Delivery::Bytes,
        vec![fmt("mp3", Some(128), None, None, false)],
        None,
        true,
    );
    let flac_hi = vec![fmt("flac", None, Some(24), Some(96_000), true)];
    let (drm_playable, drm_flac) =
        remote_quality("spotify", Delivery::ClientDrm, flac_hi.clone(), None, true);
    let preview = Some(PreviewInfo {
        is_preview: true,
        full_duration_ms: Some(210_000),
    });
    let (prev_playable, preview_flac) =
        remote_quality("tidal", Delivery::Bytes, flac_hi, preview, true);

    assert!(!drm_playable);
    assert!(!prev_playable);
    assert_eq!(local_hires.label, "FLAC 24/96");
    assert_eq!(local_cd.label, "FLAC");
    assert_eq!(mp3_320.label, "320k");
    assert_eq!(opus_160.label, "OPUS");
    assert_eq!(sc_128.label, "128k");

    let chain = [
        local_hires.score,
        local_cd.score,
        prov_hires.score,
        prov_flac.score,
        aac_256.score,
        mp3_320.score,
        opus_160.score,
        sc_128.score,
        drm_flac.score,
    ];
    for pair in chain.windows(2) {
        assert!(pair[0] > pair[1], "expected {} > {}", pair[0], pair[1]);
    }
    assert_eq!(preview_flac.tier, QualityTier::CatalogOnly);
    assert_eq!(
        rank_format_hint("opus_256").expect("hint").tier,
        QualityTier::LossyHigh
    );
}
