//! Extended provider metadata flattened into provider item and entity JSON,
//! plus the provider page DTOs built from it.

use crate::model_providers::{ProviderItemWire, provider_item_wire};
use serde::{Deserialize, Serialize};
use timbre_kernel::entity::{AudioFormat, EntityMeta, Loudness, PreviewInfo};
use timbre_kernel::providers::{AlbumPage, ArtistPage, ProviderItem, StationBatch};

/// Loudness normalization values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct LoudnessWire {
    /// Track gain in decibels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replay_gain_db: Option<f64>,
    /// Track peak amplitude ratio.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peak: Option<f64>,
    /// Integrated loudness in LUFS.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lufs: Option<f64>,
}

/// Preview-only state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct PreviewWire {
    /// Only a truncated preview is streamable for this account.
    pub is_preview: bool,
    /// Real track length in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_duration_ms: Option<u64>,
}

/// One deliverable rendition.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AudioFormatWire {
    /// Codec label.
    pub codec: String,
    /// Nominal bitrate in kbit/s.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitrate_kbps: Option<u32>,
    /// Sample rate in Hz.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_rate_hz: Option<u32>,
    /// Bits per sample.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bit_depth: Option<u8>,
    /// Whether the rendition is lossless.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lossless: Option<bool>,
}

/// Optional metadata keys shared by provider items and entities.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ItemMetaWire {
    /// `YYYY`, `YYYY-MM` or `YYYY-MM-DD`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    /// Genre labels.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub genres: Vec<String>,
    /// Free-form tags.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Beats per minute.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bpm: Option<u32>,
    /// Musical key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub musical_key: Option<String>,
    /// MusicBrainz identifier.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mbid: Option<String>,
    /// Record label.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Universal product code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upc: Option<String>,
    /// Release type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album_type: Option<String>,
    /// Track count of an album or playlist.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_count: Option<u32>,
    /// Public provider page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permalink_url: Option<String>,
    /// Description or biography.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Upstream play counter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub play_count: Option<u64>,
    /// Upstream like counter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub like_count: Option<u64>,
    /// Loudness normalization values.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loudness: Option<LoudnessWire>,
    /// Preview-only state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<PreviewWire>,
    /// Deliverable renditions.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub formats: Vec<AudioFormatWire>,
    /// Whether lyrics exist upstream.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_lyrics: Option<bool>,
    /// Whether synced lyrics exist upstream.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has_synced_lyrics: Option<bool>,
    /// Provider passthrough object.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ext: Option<serde_json::Value>,
}

fn loudness_wire(l: Loudness) -> Option<LoudnessWire> {
    (!l.is_empty()).then_some(LoudnessWire {
        replay_gain_db: l.replay_gain_db,
        peak: l.peak,
        lufs: l.lufs,
    })
}

fn preview_wire(p: PreviewInfo) -> PreviewWire {
    PreviewWire {
        is_preview: p.is_preview,
        full_duration_ms: p.full_duration_ms,
    }
}

fn format_wire(f: AudioFormat) -> AudioFormatWire {
    AudioFormatWire {
        codec: f.codec,
        bitrate_kbps: f.bitrate_kbps,
        sample_rate_hz: f.sample_rate_hz,
        bit_depth: f.bit_depth,
        lossless: f.lossless,
    }
}

/// Convert kernel metadata into its flattened JSON keys.
pub fn item_meta_wire(meta: EntityMeta) -> ItemMetaWire {
    ItemMetaWire {
        release_date: meta.release_date,
        genres: meta.genres,
        tags: meta.tags,
        bpm: meta.bpm,
        musical_key: meta.musical_key,
        mbid: meta.mbid,
        label: meta.label,
        upc: meta.upc,
        album_type: meta.album_type,
        track_count: meta.track_count,
        permalink_url: meta.permalink_url,
        description: meta.description,
        play_count: meta.play_count,
        like_count: meta.like_count,
        loudness: loudness_wire(meta.loudness),
        preview: meta.preview.map(preview_wire),
        formats: meta.formats.into_iter().map(format_wire).collect(),
        has_lyrics: meta.has_lyrics,
        has_synced_lyrics: meta.has_synced_lyrics,
        ext: meta
            .ext
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .filter(serde_json::Value::is_object),
    }
}

fn items_wire(items: Vec<ProviderItem>) -> Vec<ProviderItemWire> {
    items.into_iter().map(provider_item_wire).collect()
}

/// `GET /api/v1/providers/{p}/albums/{id}` response.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AlbumPageWire {
    /// The album.
    pub album: ProviderItemWire,
    /// Tracks in disc and track order.
    pub tracks: Vec<ProviderItemWire>,
}

/// Convert an album page.
pub fn album_page_wire(page: AlbumPage) -> AlbumPageWire {
    AlbumPageWire {
        album: provider_item_wire(page.album),
        tracks: items_wire(page.tracks),
    }
}

/// `GET /api/v1/providers/{p}/artists/{id}` response.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ArtistPageWire {
    /// The artist (biography in `description`).
    pub artist: ProviderItemWire,
    /// Most popular tracks.
    pub top_tracks: Vec<ProviderItemWire>,
    /// Discography.
    pub albums: Vec<ProviderItemWire>,
    /// Similar artists.
    pub similar: Vec<ProviderItemWire>,
}

/// Convert an artist page.
pub fn artist_page_wire(page: ArtistPage) -> ArtistPageWire {
    ArtistPageWire {
        artist: provider_item_wire(page.artist),
        top_tracks: items_wire(page.top_tracks),
        albums: items_wire(page.albums),
        similar: items_wire(page.similar),
    }
}

/// `POST /api/v1/providers/{p}/station` request body.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StationRequestWire {
    /// `start`, `next` or `feedback`.
    pub action: String,
    /// Seed entity id for `start`.
    #[serde(default)]
    pub seed: Option<String>,
    /// Seed kind (`track` by default).
    #[serde(default)]
    pub seed_kind: Option<String>,
    /// Station id from a mix feed entry, for `start` without `seed`.
    #[serde(default)]
    pub station: Option<String>,
    /// Session from an earlier call.
    #[serde(default)]
    pub session: Option<String>,
    /// Feedback event.
    #[serde(default)]
    pub event: Option<String>,
    /// Track the event refers to.
    #[serde(default)]
    pub track: Option<String>,
    /// Playback position of the event.
    #[serde(default)]
    pub position_ms: Option<u64>,
}

/// `POST /api/v1/providers/{p}/station` response.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StationBatchWire {
    /// Session for the next call.
    pub session: String,
    /// Tracks to queue.
    pub items: Vec<ProviderItemWire>,
}

/// Convert a station batch.
pub fn station_batch_wire(batch: StationBatch) -> StationBatchWire {
    StationBatchWire {
        session: batch.session,
        items: items_wire(batch.items),
    }
}

/// Body of provider playlist track edits.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlaylistTracksWire {
    /// Remote track ids.
    pub track_ids: Vec<String>,
}
