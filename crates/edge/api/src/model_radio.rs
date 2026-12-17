//! Internet radio wire DTOs for `/api/v1/radio`, with their kernel conversions.

use crate::model_providers::ProviderArtistWire;
use crate::time::to_unix_ms;
use serde::{Deserialize, Serialize};
use timbre_kernel::radio::{AutoRadioBatch, AutoRadioTrack, NowPlaying, Station};

/// One radio station.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StationWire {
    /// Opaque station id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Upstream stream or playlist URL.
    pub stream_url: String,
    /// Optional homepage URL.
    pub homepage_url: Option<String>,
    /// Canonical name of the user who created the station.
    pub created_by: String,
    /// Creation timestamp in Unix milliseconds.
    pub created_at_ms: u64,
    /// Last change timestamp in Unix milliseconds.
    pub updated_at_ms: u64,
}

/// What a station is playing (`GET /api/v1/radio/stations/{id}/now-playing`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StationNowPlayingWire {
    /// Station id.
    pub station: String,
    /// Last title the upstream announced, if any.
    pub title: Option<String>,
    /// Whether the shared upstream is connected.
    pub live: bool,
    /// Listeners attached to the shared upstream.
    pub listeners: u32,
}

/// Request body for `POST /api/v1/radio/stations` and
/// `PUT /api/v1/radio/stations/{id}`; `PUT` replaces every field, so an
/// absent `homepage_url` clears it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StationRequest {
    /// Display name.
    pub name: String,
    /// Upstream stream or playlist URL.
    pub stream_url: String,
    /// Optional homepage URL.
    #[serde(default)]
    pub homepage_url: Option<String>,
}

/// Convert a kernel [`Station`] to [`StationWire`].
#[must_use]
pub fn station_wire(station: Station) -> StationWire {
    StationWire {
        id: station.id,
        name: station.name,
        stream_url: station.stream_url,
        homepage_url: station.homepage_url,
        created_by: station.created_by,
        created_at_ms: to_unix_ms(station.created_at),
        updated_at_ms: to_unix_ms(station.updated_at),
    }
}

/// Convert a kernel [`NowPlaying`] to [`StationNowPlayingWire`].
#[must_use]
pub fn now_playing_wire(now: NowPlaying) -> StationNowPlayingWire {
    StationNowPlayingWire {
        station: now.station,
        title: now.title,
        live: now.live,
        listeners: now.listeners,
    }
}

/// Request body for `POST /api/v1/radio/auto`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutoRadioRequestWire {
    /// `start`, `next`, or `feedback`.
    pub action: String,
    /// Optional seed track id for `start`.
    #[serde(default)]
    pub seed_track_id: Option<String>,
    /// Session identifier returned by `start`.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Track ids currently in the caller's queue.
    #[serde(default)]
    pub queue_track_ids: Vec<String>,
    /// Recently played track ids (up to ~50).
    #[serde(default)]
    pub recent_track_ids: Vec<String>,
    /// Desired batch size (`1..=25`).
    #[serde(default)]
    pub limit: Option<usize>,
    /// Feedback event (`started`, `finished`, `skip`, `like`, `dislike`).
    #[serde(default)]
    pub event: Option<String>,
    /// Track id the feedback event refers to.
    #[serde(default)]
    pub track_id: Option<String>,
    /// Playback position in milliseconds at feedback time.
    #[serde(default)]
    pub position_ms: Option<u64>,
    /// Track duration in milliseconds at feedback time.
    #[serde(default)]
    pub duration_ms: Option<u64>,
}

/// One recommended track returned by `POST /api/v1/radio/auto`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AutoRadioTrackWire {
    /// Wire track id.
    pub id: String,
    /// Track title.
    pub title: String,
    /// Credited artists.
    pub artists: Vec<ProviderArtistWire>,
    /// Optional parent album wire id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album_ref: Option<String>,
    /// Optional parent album title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album_name: Option<String>,
    /// Track length in milliseconds when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// ISRC when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    /// Artwork wire id when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub art_id: Option<String>,
    /// Explicit flag when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explicit: Option<bool>,
    /// Release year when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub year: Option<u32>,
    /// Source that discovered this candidate.
    pub discovery_source: String,
    /// Higher-priority playback source when already resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_source: Option<String>,
}

/// Response body for `POST /api/v1/radio/auto`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AutoRadioBatchWire {
    /// Opaque session identifier for subsequent `next` / `feedback` calls.
    pub session_id: String,
    /// Primary recommendation source (`yandex`, `ytm`, `library`, `mixed`).
    pub source: String,
    /// Recommended tracks (empty for `feedback`).
    pub items: Vec<AutoRadioTrackWire>,
}

fn auto_track_wire(track: AutoRadioTrack) -> AutoRadioTrackWire {
    AutoRadioTrackWire {
        id: track.id,
        title: track.title,
        artists: track
            .artists
            .into_iter()
            .map(|a| ProviderArtistWire {
                id: a.id,
                name: a.name,
                role: a.role,
            })
            .collect(),
        album_ref: track.album_ref,
        album_name: track.album_name,
        duration_ms: track.duration_ms,
        isrc: track.isrc,
        art_id: track.art_id,
        explicit: track.explicit,
        year: track.year,
        discovery_source: track.discovery_source,
        resolved_source: track.resolved_source,
    }
}

/// Convert a kernel [`AutoRadioBatch`] into [`AutoRadioBatchWire`].
#[must_use]
pub fn auto_radio_batch_wire(batch: AutoRadioBatch) -> AutoRadioBatchWire {
    AutoRadioBatchWire {
        session_id: batch.session_id,
        source: batch.source,
        items: batch.items.into_iter().map(auto_track_wire).collect(),
    }
}
