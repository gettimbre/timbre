//! Protocol-independent access to library cover art.

use crate::{BoxFuture, Ctx, Fallible, Port};

/// An image body.
#[derive(Debug)]
pub enum ImageBody {
    /// Encoded image bytes.
    Bytes(Vec<u8>),
    /// An open, read-only handle on a generated cache file, positioned at
    /// its start. The handle is the proof: nothing can swap the entry for a
    /// symlink between the provider's checks and the caller's read.
    CacheFile(std::fs::File),
}

/// One encoded image and its content identity.
#[derive(Debug)]
pub struct Image {
    /// Where to read the image body.
    pub body: ImageBody,
    /// The IANA media type of the encoded image.
    pub mime: String,
    /// The hash identifying the encoded representation.
    pub etag: String,
}

/// Fetch artwork by the type-tagged, content-versioned id from a catalog value.
/// Callers should use [`Ctx::blocking`] when calling this from async code.
pub trait Artwork: Port {
    /// Fetch an original (`None`) or a thumbnail fitted to the requested long edge.
    ///
    /// # Errors
    /// Returns a failure if the artwork is absent, oversized or unreadable.
    fn image(&self, ctx: &Ctx, art_id: &str, size: Option<u32>) -> Fallible<Image>;
}

/// On-demand cover art enrichment for local library items lacking embedded
/// tags or folder sidecar artwork.
pub trait ArtworkEnricher: Port {
    /// Resolve artwork for a local entity id (`al-<album_id>` or
    /// `tr-<track_id>`) on demand, checking embedded/sidecar art first, then
    /// linked provider art, then public cover art APIs with persistent caching.
    ///
    /// Returns `Ok(Some(image))` when artwork was found or enriched, or
    /// `Ok(None)` when absent or negatively cached.
    fn resolve_on_demand(
        &self,
        ctx: &Ctx,
        raw_id: &str,
        size: Option<u32>,
    ) -> BoxFuture<Fallible<Option<Image>>>;

    /// Trigger non-blocking background cover art enrichment for a local track
    /// when playback starts and the track currently lacks artwork.
    fn enqueue_track(&self, ctx: &Ctx, track_id: &str);
}
