//! Stations and generated playlists a provider makes for the user.

use super::{ProviderItem, UnifiedSourceState};
use crate::entity::ProviderId;

/// How an entry of a provider's mix feed is played.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MixKind {
    /// Endless; started with [`StationRequest::station`](super::StationRequest::station).
    Station,
    /// Finite tracklist, read with
    /// [`Providers::collection_items`](super::Providers::collection_items).
    Playlist,
}

impl MixKind {
    /// Lowercase wire label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Station => "station",
            Self::Playlist => "playlist",
        }
    }

    /// Decode a wire label.
    pub fn parse(raw: &str) -> Option<Self> {
        [Self::Station, Self::Playlist]
            .into_iter()
            .find(|k| k.as_str() == raw)
    }
}

/// One station or generated playlist. Its tracks all come from the provider
/// of `item`.
#[derive(Clone, Debug)]
pub struct Mix {
    /// How the entry is played.
    pub kind: MixKind,
    /// Title, artwork and description; always an
    /// [`EntityKind::Playlist`](crate::entity::EntityKind::Playlist) reference.
    pub item: ProviderItem,
}

/// One provider's part of the mix feed.
#[derive(Clone, Debug)]
pub struct MixSection {
    /// Provider that made every entry of `mixes`.
    pub provider: ProviderId,
    /// Human-readable provider name.
    pub provider_name: String,
    /// Whether the provider answered.
    pub state: UnifiedSourceState,
    /// Failure code or short reason when `state` is not `Ok`.
    pub error: Option<String>,
    /// Entries in the provider's own order.
    pub mixes: Vec<Mix>,
}
