//! Wire DTOs and kernel conversions for `GET /api/v1/search/unified`.

use crate::model_meta::{ItemMetaWire, item_meta_wire};
use crate::model_providers::ProviderArtistWire;
use serde::Serialize;
use timbre_kernel::entity::ArtistCreditRef;
use timbre_kernel::providers::{
    SourceQuality, UnifiedSearchItem, UnifiedSearchResponse, UnifiedSource, UnifiedSourceStatus,
};

/// Wire representation of one source's audio quality ranking.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SourceQualityWire {
    /// Coarse quality tier (`local_lossless`, `remote_lossless`, `lossy_high`, ...).
    pub tier: &'static str,
    /// Monotonic numeric rank score.
    pub score: u32,
    /// Compact display badge (for example `"FLAC"`, `"320k"`, `"OPUS"`).
    pub label: String,
    /// Canonical codec name when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec: Option<String>,
    /// Bitrate in kbps when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitrate_kbps: Option<u32>,
    /// Sample rate in Hz when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_rate_hz: Option<u32>,
    /// Bits per sample when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bit_depth: Option<u8>,
    /// Whether the rendition is lossless.
    pub lossless: bool,
}

/// One source option inside a deduplicated search result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent JSON flags of the public wire shape"
)]
pub struct UnifiedSourceWire {
    /// Wire entity identifier (`tr-...` or `<provider>~<native>`).
    pub id: String,
    /// Source identifier (`"library"` or provider id).
    pub source: String,
    /// Human-readable source label.
    pub source_name: String,
    /// Delivery class (`"bytes"`, `"timed"`, `"client_drm"`).
    pub delivery: &'static str,
    /// Quality metadata for this source.
    pub quality: SourceQualityWire,
    /// Whether this source can stream full audio.
    pub playable: bool,
    /// Whether this source only offers a truncated preview.
    pub is_preview: bool,
    /// Whether this source lives in the local library.
    pub in_library: bool,
    /// Whether this specific source id is starred by the user.
    pub is_favorite: bool,
    /// Cover art id from this source when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub art_id: Option<String>,
    /// Reported duration in milliseconds when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Deduplication match reason (`"isrc"` or `"metadata"`) for non-primary sources.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub match_method: Option<&'static str>,
}

/// One canonical deduplicated result from `GET /api/v1/search/unified`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UnifiedSearchItemWire {
    /// Wire identifier of the selected primary source.
    pub id: String,
    /// Primary source identifier (`"library"` or provider id).
    pub source: String,
    /// Human-readable primary source name.
    pub source_name: String,
    /// Entity kind (`"track"`, `"album"`, `"artist"`, `"playlist"`).
    pub kind: &'static str,
    /// Display title.
    pub title: String,
    /// Inline credited artists.
    pub artists: Vec<ProviderArtistWire>,
    /// Parent album wire id when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album_ref: Option<String>,
    /// Parent album title when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album_name: Option<String>,
    /// Duration in milliseconds when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// ISRC when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    /// Cover artwork wire id when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub art_id: Option<String>,
    /// Explicit content flag when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explicit: Option<bool>,
    /// Track number when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_number: Option<u32>,
    /// Disc number when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disc_number: Option<u32>,
    /// Release year when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub year: Option<u32>,
    /// Audio delivery class of the selected primary source.
    pub delivery: &'static str,
    /// Whether the selected primary source can stream full audio.
    pub playable: bool,
    /// Quality summary of the selected primary source.
    pub quality: SourceQualityWire,
    /// `true` when any source in the deduplicated group belongs to the local library.
    pub in_library: bool,
    /// `true` when any source in the deduplicated group is in the user's favorites.
    pub is_favorite: bool,
    /// Local library track id when `in_library` is true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub library_track_id: Option<String>,
    /// Playable format hints reported by the primary source.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub playable_formats: Vec<String>,
    /// Upstream liked flag when reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_liked: Option<bool>,
    /// Account storefront/region when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// Extended metadata keys.
    #[serde(flatten)]
    pub meta: ItemMetaWire,
    /// All matched sources in this deduplicated group ordered best-to-worst.
    pub sources: Vec<UnifiedSourceWire>,
}

/// Per-source timing and degradation report for `GET /api/v1/search/unified`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UnifiedSourceStatusWire {
    /// Source identifier (`"library"` or provider id).
    pub source: String,
    /// Human-readable source label.
    pub source_name: String,
    /// Outcome state (`"ok"`, `"timed_out"`, `"failed"`, `"skipped"`).
    pub state: &'static str,
    /// Raw items returned by this source before deduplication.
    pub item_count: usize,
    /// Elapsed milliseconds spent querying this source.
    pub elapsed_ms: u64,
    /// Optional non-fatal error code or short reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Response payload for `GET /api/v1/search/unified`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct UnifiedSearchWire {
    /// Trimmed query searched.
    pub query: String,
    /// Scope wire label (`"all"`, `"library"`, or provider id).
    pub scope: String,
    /// Deduplicated, best-quality-selected results.
    pub items: Vec<UnifiedSearchItemWire>,
    /// Per-source timing and degradation statuses.
    pub sources: Vec<UnifiedSourceStatusWire>,
    /// Non-fatal degradation notice when one or more sources timed out or failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub degraded: Option<String>,
    /// Total elapsed wall-clock milliseconds.
    pub elapsed_ms: u64,
}

/// Convert a kernel [`UnifiedSearchResponse`] into its JSON wire shape.
pub fn unified_search_wire(resp: UnifiedSearchResponse) -> UnifiedSearchWire {
    UnifiedSearchWire {
        query: resp.query,
        scope: resp.scope,
        items: resp.items.into_iter().map(unified_item_wire).collect(),
        sources: resp.sources.into_iter().map(source_status_wire).collect(),
        degraded: resp.degraded,
        elapsed_ms: resp.elapsed_ms,
    }
}

fn quality_wire(q: SourceQuality) -> SourceQualityWire {
    SourceQualityWire {
        tier: q.tier.as_str(),
        score: q.score,
        label: q.label,
        codec: q.codec,
        bitrate_kbps: q.bitrate_kbps,
        sample_rate_hz: q.sample_rate_hz,
        bit_depth: q.bit_depth,
        lossless: q.lossless,
    }
}

fn unified_source_wire(s: UnifiedSource) -> UnifiedSourceWire {
    UnifiedSourceWire {
        id: s.id,
        source: s.source,
        source_name: s.source_name,
        delivery: s.delivery.as_str(),
        quality: quality_wire(s.quality),
        playable: s.playable,
        is_preview: s.is_preview,
        in_library: s.in_library,
        is_favorite: s.is_favorite,
        art_id: s.art_id,
        duration_ms: s.duration_ms,
        match_method: s
            .match_method
            .map(timbre_kernel::providers::MatchMethod::as_str),
    }
}

fn unified_item_wire(item: UnifiedSearchItem) -> UnifiedSearchItemWire {
    UnifiedSearchItemWire {
        id: item.id,
        source: item.source,
        source_name: item.source_name,
        kind: item.kind.as_str(),
        title: item.title,
        artists: item
            .artists
            .into_iter()
            .map(|ArtistCreditRef { id, name, role }| ProviderArtistWire { id, name, role })
            .collect(),
        album_ref: item.album_ref,
        album_name: item.album_name,
        duration_ms: item.duration_ms,
        isrc: item.isrc,
        art_id: item.art_id,
        explicit: item.explicit,
        track_number: item.track_number,
        disc_number: item.disc_number,
        year: item.year,
        delivery: item.delivery.as_str(),
        playable: item.playable,
        quality: quality_wire(item.quality),
        in_library: item.in_library,
        is_favorite: item.is_favorite,
        library_track_id: item.library_track_id,
        playable_formats: item.playable_formats,
        provider_liked: item.provider_liked,
        region: item.region,
        meta: item_meta_wire(item.meta),
        sources: item.sources.into_iter().map(unified_source_wire).collect(),
    }
}

fn source_status_wire(st: UnifiedSourceStatus) -> UnifiedSourceStatusWire {
    UnifiedSourceStatusWire {
        source: st.source,
        source_name: st.source_name,
        state: st.state.as_str(),
        item_count: st.item_count,
        elapsed_ms: st.elapsed_ms,
        error: st.error,
    }
}
