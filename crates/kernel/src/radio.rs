//! Internet radio stations: a shared list of stream URLs administrators curate
//! and every listener can play through the server.
//!
//! Access control lives inside the port implementation: changing the station
//! list requires the implementation's management permission on the calling
//! principal, while listing, listening and reading the current title only
//! require an authenticated caller. One upstream connection per station feeds
//! every concurrent listener of that station.

mod auto;

pub use auto::{
    AutoRadio, AutoRadioAction, AutoRadioBatch, AutoRadioEvent, AutoRadioRequest, AutoRadioTrack,
};

use crate::http::Chunks;
use crate::page::{Page, PageRequest};
use crate::{BoxFuture, Ctx, Fallible, Port};
use std::fmt;
use std::pin::Pin;
use std::time::SystemTime;

/// One stored station.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Station {
    /// Opaque station id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Upstream stream or playlist URL (`http://` or `https://`).
    pub stream_url: String,
    /// Optional homepage of the station.
    pub homepage_url: Option<String>,
    /// Canonical name of the user who created the station.
    pub created_by: String,
    /// When the station was created.
    pub created_at: SystemTime,
    /// When the station last changed.
    pub updated_at: SystemTime,
}

/// Input for creating a station.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NewStation<'a> {
    /// Display name (trimmed, non-empty, bounded).
    pub name: &'a str,
    /// Upstream stream or playlist URL.
    pub stream_url: &'a str,
    /// Optional homepage URL.
    pub homepage_url: Option<&'a str>,
}

/// Edits to an existing station; `None` leaves a field unchanged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StationUpdate<'a> {
    /// New display name.
    pub name: Option<&'a str>,
    /// New upstream URL; listeners of the old upstream are disconnected.
    pub stream_url: Option<&'a str>,
    /// `Some(None)` clears the homepage, `Some(Some(url))` replaces it.
    pub homepage_url: Option<Option<&'a str>>,
}

/// What a station is playing right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NowPlaying {
    /// Station id.
    pub station: String,
    /// Last `StreamTitle` the upstream announced, if any.
    pub title: Option<String>,
    /// Whether an upstream connection is open.
    pub live: bool,
    /// Listeners attached to the shared upstream.
    pub listeners: u32,
}

/// A listener's audio: the upstream bytes with in-band metadata removed.
pub struct RadioStream {
    /// Upstream `Content-Type` (for example `audio/mpeg`).
    pub content_type: String,
    /// Endless audio body; it ends when the station stops or the listener
    /// falls too far behind.
    pub body: Pin<Box<dyn Chunks + Send + Sync>>,
}

impl fmt::Debug for RadioStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RadioStream")
            .field("content_type", &self.content_type)
            .finish_non_exhaustive()
    }
}

/// Internet radio stations and their shared live streams. Synchronous methods
/// may block on storage, so asynchronous callers should use
/// [`Ctx::blocking`]. `list` serves at most
/// [`MAX_PAGE_LIMIT`](crate::MAX_PAGE_LIMIT) items per page, ordered by name
/// then id.
pub trait Radio: Port {
    /// One page of stations.
    ///
    /// # Errors
    /// Returns a failure when storage is unavailable or the page request is invalid.
    fn list(&self, ctx: &Ctx, page: PageRequest<'_>) -> Fallible<Page<Station>>;

    /// One station by id.
    ///
    /// # Errors
    /// Returns a not-found failure when no station has this id.
    fn get(&self, ctx: &Ctx, id: &str) -> Fallible<Station>;

    /// Create a station; the principal must hold the management permission.
    ///
    /// # Errors
    /// Returns a forbidden, invalid-input or limit failure, or a storage failure.
    fn create(&self, ctx: &Ctx, station: &NewStation<'_>) -> Fallible<Station>;

    /// Change a station; the principal must hold the management permission.
    ///
    /// # Errors
    /// Returns a forbidden, not-found or invalid-input failure, or a storage failure.
    fn update(&self, ctx: &Ctx, id: &str, update: &StationUpdate<'_>) -> Fallible<Station>;

    /// Delete a station and disconnect its listeners; the principal must hold
    /// the management permission.
    ///
    /// # Errors
    /// Returns a forbidden or not-found failure, or a storage failure.
    fn delete(&self, ctx: &Ctx, id: &str) -> Fallible;

    /// Attach a listener to the station's shared upstream, connecting it when
    /// this is the first listener.
    ///
    /// # Errors
    /// Returns a not-found failure, a capacity failure when a listener or
    /// station limit is reached, or an upstream failure when the first
    /// connection could not be established.
    fn listen(&self, ctx: &Ctx, id: &str) -> BoxFuture<Fallible<RadioStream>>;

    /// The station's current title and listener count.
    ///
    /// # Errors
    /// Returns a not-found failure when no station has this id.
    fn now_playing(&self, ctx: &Ctx, id: &str) -> Fallible<NowPlaying>;
}
