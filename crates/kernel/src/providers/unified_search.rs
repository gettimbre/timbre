//! Unified deduplicated federated search contracts (`UnifiedSearch` port)
//! spanning the local library, user favorites, and external music providers
//! with best-quality primary source selection and ordered fallback sources.

use super::MatchMethod;
use crate::entity::{ArtistCreditRef, Delivery, EntityKind, EntityMeta, ProviderId};
use crate::identity::UserName;
use crate::{BoxFuture, Ctx, Fallible, Port};
use std::time::Duration;

/// Scope of a unified search query.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UnifiedSearchScope {
    /// Fan out across local library, user favorites, and every ready searchable provider.
    #[default]
    All,
    /// Search only the local library and user favorites.
    Library,
    /// Search only one specific external provider.
    Provider(ProviderId),
}

impl UnifiedSearchScope {
    /// Wire label (`"all"`, `"library"`, or the provider identifier).
    pub fn as_str(&self) -> &str {
        match self {
            Self::All => "all",
            Self::Library => "library",
            Self::Provider(id) => id.as_str(),
        }
    }
}

/// Request passed to [`UnifiedSearch::unified_search`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnifiedSearchRequest {
    /// Trimmed non-empty search text.
    pub query: String,
    /// Target source scope (`All` by default).
    pub scope: UnifiedSearchScope,
    /// Entity kinds to include; empty means every kind.
    pub kinds: Vec<EntityKind>,
    /// Maximum canonical items to return.
    pub limit: usize,
    /// Optional per-provider timeout override.
    pub provider_timeout: Option<Duration>,
}

/// Coarse playback quality tier ordered from unplayable catalog-only to local lossless.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum QualityTier {
    /// Catalog-only, DRM-blocked, or preview-only item (never outranks a playable track).
    CatalogOnly = 0,
    /// Low-bitrate lossy stream (for example `SoundCloud` 128 kbps or <= 128 kbps).
    LossyLow = 1,
    /// Standard lossy stream (for example Opus 160 kbps or 144-255 kbps).
    LossyStandard = 2,
    /// High-bitrate MP3 stream (for example MP3 320 kbps).
    LossyMp3High = 3,
    /// High-bitrate modern lossy stream (AAC, Opus, or Vorbis >= 256 kbps).
    LossyHigh = 4,
    /// Playable remote lossless or Hi-Res stream (provider FLAC, ALAC, PCM).
    RemoteLossless = 5,
    /// Local library lossless file (FLAC, ALAC, WAV, AIFF, PCM, DSD).
    LocalLossless = 6,
}

impl QualityTier {
    /// Stable lowercase wire label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CatalogOnly => "catalog_only",
            Self::LossyLow => "lossy_low",
            Self::LossyStandard => "lossy_standard",
            Self::LossyMp3High => "lossy_mp3_high",
            Self::LossyHigh => "lossy_high",
            Self::RemoteLossless => "remote_lossless",
            Self::LocalLossless => "local_lossless",
        }
    }
}

/// Ranked audio quality summary for one track source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceQuality {
    /// Coarse playback tier.
    pub tier: QualityTier,
    /// Monotonic rank score (higher wins within and across tiers).
    pub score: u32,
    /// Compact display badge (for example `"FLAC"`, `"FLAC 24/96"`, `"320k"`, `"OPUS"`).
    pub label: String,
    /// Canonical codec name when known.
    pub codec: Option<String>,
    /// Bitrate in kbps when known.
    pub bitrate_kbps: Option<u32>,
    /// Sample rate in Hz when known.
    pub sample_rate_hz: Option<u32>,
    /// Bits per sample when known.
    pub bit_depth: Option<u8>,
    /// Whether the audio rendition is lossless.
    pub lossless: bool,
}

/// One concrete source backing a deduplicated [`UnifiedSearchItem`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent source state flags mirrored directly on the wire"
)]
pub struct UnifiedSource {
    /// Wire identifier (`tr-...` for library, `<provider>~<native>` for remote).
    pub id: String,
    /// Source identifier (`"library"` or provider id).
    pub source: String,
    /// Human-readable source label (`"Library"`, `"TIDAL"`, `"Yandex Music"`, ...).
    pub source_name: String,
    /// Audio delivery class for this source.
    pub delivery: Delivery,
    /// Quality ranking of this source.
    pub quality: SourceQuality,
    /// Whether this source can currently stream full audio.
    pub playable: bool,
    /// Whether this source only offers a truncated preview.
    pub is_preview: bool,
    /// Whether this source lives in the local library.
    pub in_library: bool,
    /// Whether this specific source id is starred by the user.
    pub is_favorite: bool,
    /// Optional cover artwork id supplied by this source.
    pub art_id: Option<String>,
    /// Playing duration in milliseconds reported by this source.
    pub duration_ms: Option<u64>,
    /// How this source matched the canonical group (`None` for the seed/primary).
    pub match_method: Option<MatchMethod>,
}

/// One deduplicated canonical search result with its best playable source promoted
/// to primary and all remaining sources retained in quality order.
#[derive(Clone, Debug, PartialEq)]
pub struct UnifiedSearchItem {
    /// Wire identifier of the selected primary source.
    pub id: String,
    /// Source identifier of the selected primary source (`"library"` or provider id).
    pub source: String,
    /// Human-readable source name of the selected primary source.
    pub source_name: String,
    /// Entity kind (`Track`, `Album`, `Artist`, `Playlist`).
    pub kind: EntityKind,
    /// Display title.
    pub title: String,
    /// Inline credited artists.
    pub artists: Vec<ArtistCreditRef>,
    /// Optional parent album wire id.
    pub album_ref: Option<String>,
    /// Optional parent album title.
    pub album_name: Option<String>,
    /// Duration in milliseconds when known.
    pub duration_ms: Option<u64>,
    /// Normalized or reported ISRC when known.
    pub isrc: Option<String>,
    /// Wire artwork id (`al-...` or `pa~...`) when available.
    pub art_id: Option<String>,
    /// Explicit content flag when known.
    pub explicit: Option<bool>,
    /// Track number when known.
    pub track_number: Option<u32>,
    /// Disc number when known.
    pub disc_number: Option<u32>,
    /// Release year when known.
    pub year: Option<u32>,
    /// Delivery class of the selected primary source.
    pub delivery: Delivery,
    /// Whether the selected primary source can stream full audio.
    pub playable: bool,
    /// Best quality metadata of the selected primary source.
    pub quality: SourceQuality,
    /// `true` when any source in this deduplicated group belongs to the local library.
    pub in_library: bool,
    /// `true` when any source in this deduplicated group is in the user's favorites.
    pub is_favorite: bool,
    /// Local catalog track id when `in_library` is true.
    pub library_track_id: Option<String>,
    /// Playable format labels reported by the primary source.
    pub playable_formats: Vec<String>,
    /// Upstream provider liked flag when reported.
    pub provider_liked: Option<bool>,
    /// Account storefront/region when known.
    pub region: Option<String>,
    /// Extended metadata from the primary source.
    pub meta: EntityMeta,
    /// Ordered sources in this deduplicated group (index 0 is primary, followed by alternatives).
    pub sources: Vec<UnifiedSource>,
}

/// Execution outcome of one searched source during a unified fan-out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UnifiedSourceState {
    /// Source answered within the timeout.
    Ok,
    /// Source exceeded the per-provider search deadline.
    TimedOut,
    /// Source returned a runtime or upstream error.
    Failed,
    /// Source was skipped (unlinked account, unhealthy, or disabled).
    Skipped,
}

impl UnifiedSourceState {
    /// Lowercase wire label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::TimedOut => "timed_out",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
        }
    }
}

/// Per-source timing and degradation report returned alongside unified search results.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnifiedSourceStatus {
    /// Source identifier (`"library"` or provider id).
    pub source: String,
    /// Human-readable display name.
    pub source_name: String,
    /// Outcome state for this source.
    pub state: UnifiedSourceState,
    /// Raw items returned by this source before deduplication.
    pub item_count: usize,
    /// Wall-clock duration in milliseconds spent querying this source.
    pub elapsed_ms: u64,
    /// Optional non-fatal error code or short reason when not `Ok`.
    pub error: Option<String>,
}

/// Complete response from [`UnifiedSearch::unified_search`].
#[derive(Clone, Debug, PartialEq)]
pub struct UnifiedSearchResponse {
    /// Normalized query string searched.
    pub query: String,
    /// Scope wire label (`"all"`, `"library"`, or provider id).
    pub scope: String,
    /// Deduplicated, best-quality-selected results.
    pub items: Vec<UnifiedSearchItem>,
    /// Per-source status and timing diagnostics.
    pub sources: Vec<UnifiedSourceStatus>,
    /// Optional non-fatal notice when one or more sources degraded or timed out.
    pub degraded: Option<String>,
    /// Total elapsed wall-clock milliseconds for the unified search.
    pub elapsed_ms: u64,
}

/// Federated unified search port aggregating local library, user favorites, and
/// ready external providers with deduplication and quality ranking.
pub trait UnifiedSearch: Port {
    /// Execute a unified search for `user`.
    fn unified_search(
        &self,
        ctx: &Ctx,
        user: &UserName,
        request: UnifiedSearchRequest,
    ) -> BoxFuture<Fallible<UnifiedSearchResponse>>;
}
