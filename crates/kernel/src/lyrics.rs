//! Protocol-independent synced-first lyrics enrichment port.

use crate::catalog::Lyrics;
use crate::entity::EntityRef;
use crate::identity::UserName;
use crate::{BoxFuture, Ctx, Fallible, Port};

/// Synced-first lyrics resolver combining local tags/sidecars, origin and
/// cross-provider lyrics (skipping open-circuit providers), LRCLIB, and
/// `NetEase` Cloud Music with persistent SQLite caching and single-flight
/// deduplication.
pub trait LyricsEnricher: Port {
    /// Resolve lyrics for a local library track id (`<numeric_id>`).
    ///
    /// Returns local synced lyrics immediately when present; otherwise checks
    /// the persistent enrichment cache and runs the synced-first cascade
    /// (cross-provider -> LRCLIB -> `NetEase`), falling back to local or
    /// network plain lyrics.
    fn resolve_local(
        &self,
        ctx: &Ctx,
        user: Option<&UserName>,
        track_id: &str,
    ) -> BoxFuture<Fallible<Vec<Lyrics>>>;

    /// Resolve lyrics for a remote provider track (`<provider>~<native>`).
    ///
    /// Runs the synced-first cascade starting from the persistent cache, then
    /// the track's origin provider, ready non-open-circuit lyrics providers,
    /// LRCLIB, and `NetEase`.
    fn resolve_remote(
        &self,
        ctx: &Ctx,
        user: &UserName,
        track: EntityRef,
    ) -> BoxFuture<Fallible<Vec<Lyrics>>>;
}
