//! Server-side Auto-Radio (`Autoplay`) port and types: multi-source
//! recommendation sessions with deduplication, artist spacing, version
//! hygiene, live taste drift, and Smart Source Resolver hints.

use crate::entity::ArtistCreditRef;
use crate::identity::UserName;
use crate::{BoxFuture, Ctx, Fallible, Port};

/// Action of one [`AutoRadio::step`] call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoRadioAction {
    /// Start a new Auto-Radio session (seeded by a track or personal wave).
    Start,
    /// Fetch the next batch of candidates for an existing session.
    Next,
    /// Report a listening event (`started`, `finished`, `skip`, `like`, `dislike`).
    Feedback,
}

impl AutoRadioAction {
    /// Lowercase wire label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Next => "next",
            Self::Feedback => "feedback",
        }
    }

    /// Decode a wire label.
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "start" => Some(Self::Start),
            "next" => Some(Self::Next),
            "feedback" => Some(Self::Feedback),
            _ => None,
        }
    }
}

/// Listening event reported to an active Auto-Radio session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoRadioEvent {
    /// Playback of a track started.
    Started,
    /// Track played to completion (or past the completion threshold).
    Finished,
    /// Listener skipped the track (early skips penalize artist/branch).
    Skip,
    /// Listener liked the track (shifts taste drift toward this track).
    Like,
    /// Listener disliked the track (penalizes artist and excludes track).
    Dislike,
}

impl AutoRadioEvent {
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
        match raw {
            "started" => Some(Self::Started),
            "finished" => Some(Self::Finished),
            "skip" => Some(Self::Skip),
            "like" => Some(Self::Like),
            "dislike" => Some(Self::Dislike),
            _ => None,
        }
    }
}

/// Request payload for one [`AutoRadio::step`] invocation.
#[derive(Clone, Debug, Default)]
pub struct AutoRadioRequest {
    /// What to do (`start`, `next`, or `feedback`).
    pub action: Option<AutoRadioAction>,
    /// Optional local or remote wire track id seeding a new session.
    /// `None` opens a personal wave when a station-capable provider is ready.
    pub seed_track_id: Option<String>,
    /// Session identifier returned by `start`.
    pub session_id: Option<String>,
    /// Track ids currently in the caller's queue (excluded from candidates).
    pub queue_track_ids: Vec<String>,
    /// Recently played track ids (up to ~50, excluded from candidates).
    pub recent_track_ids: Vec<String>,
    /// Desired batch size (`1..=25`, defaults to `10`).
    pub limit: Option<usize>,
    /// Event kind for `feedback`.
    pub event: Option<AutoRadioEvent>,
    /// Track id the `feedback` event applies to.
    pub track_id: Option<String>,
    /// Playback position in milliseconds at the time of `feedback`.
    pub position_ms: Option<u64>,
    /// Known track duration in milliseconds (for >70% completion drift).
    pub duration_ms: Option<u64>,
}

/// One recommended track emitted by Auto-Radio.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoRadioTrack {
    /// Wire track id (local catalog id or `<provider>~<native>`).
    pub id: String,
    /// Track title.
    pub title: String,
    /// Credited artists.
    pub artists: Vec<ArtistCreditRef>,
    /// Optional parent album wire id.
    pub album_ref: Option<String>,
    /// Optional parent album title.
    pub album_name: Option<String>,
    /// Track length in milliseconds when known.
    pub duration_ms: Option<u64>,
    /// Normalized or raw ISRC when known.
    pub isrc: Option<String>,
    /// Artwork wire id (`al-...` or `pa~...`) when known.
    pub art_id: Option<String>,
    /// Explicit flag when known.
    pub explicit: Option<bool>,
    /// Release year when known.
    pub year: Option<u32>,
    /// Source that discovered this candidate (`library`, `yandex`, `ytm`, ...).
    pub discovery_source: String,
    /// Higher-priority playback source when already resolved (`library`, `tidal`, ...).
    pub resolved_source: Option<String>,
}

/// Response from one [`AutoRadio::step`] call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AutoRadioBatch {
    /// Opaque session identifier to pass on subsequent `next` / `feedback` calls.
    pub session_id: String,
    /// Primary recommendation source for this batch (`yandex`, `ytm`, `library`, `mixed`).
    pub source: String,
    /// Filtered, deduplicated, artist-spaced tracks (empty for `feedback`).
    pub items: Vec<AutoRadioTrack>,
}

/// Multi-source server-side Auto-Radio engine.
pub trait AutoRadio: Port {
    /// Execute a `start`, `next`, or `feedback` step for `user`.
    ///
    /// # Errors
    /// Returns a bad-request failure for malformed requests, not-found for an
    /// unknown/expired session id, or an upstream/catalog failure when no
    /// recommendation source can serve candidates.
    fn step(
        &self,
        ctx: &Ctx,
        user: &UserName,
        request: AutoRadioRequest,
    ) -> BoxFuture<Fallible<AutoRadioBatch>>;
}
