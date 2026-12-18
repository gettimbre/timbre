//! Optional provider operations beyond search and streaming: lyrics, album and
//! artist pages, related tracks, stations, typed collections and library writes.

use super::{Mix, MixSection, ProviderAuthKind, ProviderItem};
use crate::catalog::Lyrics;
use crate::entity::{Delivery, EntityKind, EntityRef, ProviderId};
use crate::identity::UserName;
use crate::page::{Page, PageRequest};
use crate::{BoxFuture, Ctx, Fallible, Port};

/// Operation a provider plugin advertises in its handshake.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ProviderCapability {
    /// Catalog search.
    Search,
    /// Metadata refresh by reference.
    Fetch,
    /// Browsing the account's collections.
    Collections,
    /// Upstream locator resolution.
    Locate,
    /// Byte-range streaming through the plugin.
    Read,
    /// Time-seekable streaming through the plugin.
    Timed,
    /// Plain and synced lyrics.
    Lyrics,
    /// Full album page with tracklist.
    Album,
    /// Artist page with top tracks, discography and similar artists.
    Artist,
    /// Tracks related to a seed track.
    Related,
    /// Endless radio / personal wave with listening feedback.
    Station,
    /// Likes and playlist edits written back to the provider account.
    LibraryWrite,
    /// Collections filtered by [`CollectionKind`].
    TypedCollections,
    /// Feed of personal stations and generated playlists ([`Mix`]).
    Mixes,
}

impl ProviderCapability {
    /// Every capability in wire order.
    pub const ALL: [Self; 14] = [
        Self::Search,
        Self::Fetch,
        Self::Collections,
        Self::Locate,
        Self::Read,
        Self::Timed,
        Self::Lyrics,
        Self::Album,
        Self::Artist,
        Self::Related,
        Self::Station,
        Self::LibraryWrite,
        Self::TypedCollections,
        Self::Mixes,
    ];

    /// Lowercase wire label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::Fetch => "fetch",
            Self::Collections => "collections",
            Self::Locate => "locate",
            Self::Read => "read",
            Self::Timed => "timed",
            Self::Lyrics => "lyrics",
            Self::Album => "album",
            Self::Artist => "artist",
            Self::Related => "related",
            Self::Station => "station",
            Self::LibraryWrite => "library_write",
            Self::TypedCollections => "typed_collections",
            Self::Mixes => "mixes",
        }
    }

    /// Decode a wire label.
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.as_str() == raw)
    }
}

/// Static capabilities declared by a provider during its `HELLO` handshake.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderDescriptor {
    /// Validated lowercase provider id.
    pub id: ProviderId,
    /// Human-readable display name.
    pub display_name: String,
    /// Plugin binary version string.
    pub version: String,
    /// Account linking mechanism.
    pub auth_kind: ProviderAuthKind,
    /// Delivery classes this provider can produce.
    pub deliveries: Vec<Delivery>,
    /// Whether `search` is supported.
    pub supports_search: bool,
    /// Whether user collection/playlist browsing is supported.
    pub supports_collections: bool,
    /// Every operation the plugin advertises.
    pub capabilities: Vec<ProviderCapability>,
    /// Browsing and playback work without a linked account; linking adds
    /// personal collections.
    pub account_optional: bool,
}

impl ProviderDescriptor {
    /// Whether the plugin advertises `capability`.
    pub fn supports(&self, capability: ProviderCapability) -> bool {
        self.capabilities.contains(&capability)
    }
}

/// Search text and the entity kinds the caller wants back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchQuery {
    /// Free-text query.
    pub text: String,
    /// Kinds to return; empty means every kind.
    pub kinds: Vec<EntityKind>,
}

impl SearchQuery {
    /// A query over every kind.
    pub fn any_kind(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            kinds: Vec::new(),
        }
    }

    /// Whether `kind` is requested.
    pub fn wants(&self, kind: EntityKind) -> bool {
        self.kinds.is_empty() || self.kinds.contains(&kind)
    }
}

/// Which slice of an account's library `collections` lists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CollectionKind {
    /// Owned and followed playlists.
    #[default]
    Playlists,
    /// Liked tracks.
    LikedTracks,
    /// Saved albums.
    SavedAlbums,
    /// Followed artists.
    FollowedArtists,
}

impl CollectionKind {
    /// Lowercase wire label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Playlists => "playlists",
            Self::LikedTracks => "liked_tracks",
            Self::SavedAlbums => "saved_albums",
            Self::FollowedArtists => "followed_artists",
        }
    }

    /// Decode a wire label.
    pub fn parse(raw: &str) -> Option<Self> {
        [
            Self::Playlists,
            Self::LikedTracks,
            Self::SavedAlbums,
            Self::FollowedArtists,
        ]
        .into_iter()
        .find(|k| k.as_str() == raw)
    }
}

/// Album with its tracklist.
#[derive(Clone, Debug)]
pub struct AlbumPage {
    /// The album itself (label, type, release date, artwork in its snapshot).
    pub album: ProviderItem,
    /// Tracks in disc and track order.
    pub tracks: Vec<ProviderItem>,
}

/// Artist with discovery sections.
#[derive(Clone, Debug)]
pub struct ArtistPage {
    /// The artist itself (biography in `meta.description`, avatar as artwork).
    pub artist: ProviderItem,
    /// Most popular tracks.
    pub top_tracks: Vec<ProviderItem>,
    /// Albums, singles and compilations.
    pub albums: Vec<ProviderItem>,
    /// Similar artists.
    pub similar: Vec<ProviderItem>,
}

/// What a station request does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StationAction {
    /// Open a session, optionally seeded.
    Start,
    /// Ask for the next batch of a running session.
    Next,
    /// Report a listening event so the provider can adapt.
    Feedback,
}

impl StationAction {
    /// Lowercase wire label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Next => "next",
            Self::Feedback => "feedback",
        }
    }
}

/// Listening event reported through [`StationAction::Feedback`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StationEvent {
    /// Playback of a station track started.
    Started,
    /// A station track played to the end.
    Finished,
    /// The listener skipped a station track.
    Skip,
    /// The listener liked a station track.
    Like,
    /// The listener disliked a station track.
    Dislike,
}

impl StationEvent {
    /// Lowercase wire label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Finished => "finished",
            Self::Skip => "skip",
            Self::Like => "like",
            Self::Dislike => "dislike",
        }
    }

    /// Decode a wire label.
    pub fn parse(raw: &str) -> Option<Self> {
        [
            Self::Started,
            Self::Finished,
            Self::Skip,
            Self::Like,
            Self::Dislike,
        ]
        .into_iter()
        .find(|e| e.as_str() == raw)
    }
}

/// One station call.
#[derive(Clone, Debug)]
pub struct StationRequest {
    /// Provider running the station.
    pub provider: ProviderId,
    /// What to do.
    pub action: StationAction,
    /// Seed entity for [`StationAction::Start`]; without it and `station` the
    /// provider opens the personal wave.
    pub seed: Option<EntityRef>,
    /// [`MixKind::Station`](super::MixKind::Station) entry to start; excludes `seed`.
    pub station: Option<EntityRef>,
    /// Session returned by an earlier call.
    pub session: Option<String>,
    /// Event for [`StationAction::Feedback`].
    pub event: Option<StationEvent>,
    /// Track the event refers to.
    pub track: Option<EntityRef>,
    /// Playback position of the event in milliseconds.
    pub position_ms: Option<u64>,
}

/// Tracks returned by a station call.
#[derive(Clone, Debug)]
pub struct StationBatch {
    /// Session to pass on the next call.
    pub session: String,
    /// Next tracks to queue; empty for feedback calls.
    pub items: Vec<ProviderItem>,
}

/// Change written back to the provider account.
#[derive(Clone, Debug)]
pub enum LibraryWrite {
    /// Like or unlike a track, album, artist or playlist.
    Like {
        /// Entity to (un)like.
        target: EntityRef,
        /// `true` to like, `false` to unlike.
        liked: bool,
    },
    /// Add or remove tracks in a provider playlist.
    PlaylistTracks {
        /// Playlist to edit.
        playlist: EntityRef,
        /// Tracks to add or remove.
        tracks: Vec<EntityRef>,
        /// `true` to add, `false` to remove.
        add: bool,
    },
}

/// Optional provider operations; each fails with `providers.not_supported`
/// when the plugin does not advertise the matching [`ProviderCapability`].
pub trait ProviderDiscovery: Port {
    /// Plain and synced lyrics of a remote track, empty when none exist.
    fn lyrics(
        &self,
        ctx: &Ctx,
        user: &UserName,
        track: EntityRef,
    ) -> BoxFuture<Fallible<Vec<Lyrics>>>;

    /// Album page with tracklist.
    fn album(&self, ctx: &Ctx, user: &UserName, album: EntityRef)
    -> BoxFuture<Fallible<AlbumPage>>;

    /// Artist page.
    fn artist(
        &self,
        ctx: &Ctx,
        user: &UserName,
        artist: EntityRef,
    ) -> BoxFuture<Fallible<ArtistPage>>;

    /// Tracks related to `seed`.
    fn related(
        &self,
        ctx: &Ctx,
        user: &UserName,
        seed: EntityRef,
        page: PageRequest<'_>,
    ) -> BoxFuture<Fallible<Page<ProviderItem>>>;

    /// Start, continue or give feedback to a station.
    fn station(
        &self,
        ctx: &Ctx,
        user: &UserName,
        request: StationRequest,
    ) -> BoxFuture<Fallible<StationBatch>>;

    /// Stations and generated playlists of one provider; empty when it has
    /// none for this user.
    fn mixes(
        &self,
        ctx: &Ctx,
        user: &UserName,
        provider: &ProviderId,
    ) -> BoxFuture<Fallible<Vec<Mix>>>;

    /// [`Self::mixes`] of every enabled provider that offers them, one section
    /// each; a slow or failing provider only marks its own section.
    fn mix_feed(&self, ctx: &Ctx, user: &UserName) -> BoxFuture<Fallible<Vec<MixSection>>>;

    /// Write a like or playlist edit to the user's provider account.
    fn write(
        &self,
        ctx: &Ctx,
        user: &UserName,
        provider: &ProviderId,
        change: LibraryWrite,
    ) -> BoxFuture<Fallible>;
}
