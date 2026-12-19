//! Canonical entity store port (`Entities`) separating durable per-user
//! references from local file scanning ([`Catalog`](crate::catalog::Catalog))
//! and ephemeral remote browsing ([`Providers`](crate::providers::Providers)).
//!
//! `resolve_stored` and `sync_since` are strictly synchronous SQLite reads and
//! never perform network I/O. Only [`Entities::materialize`] may contact a
//! remote provider when a reference misses the server's in-memory snapshot
//! cache.

use crate::entity::{
    Delivery, EntityKind, EntityRef, EntitySyncPage, LinkOrigin, Resolved, Retention,
    Unavailability,
};
use crate::identity::UserName;
use crate::{BoxFuture, Ctx, Fallible, Port, SyncCursor};

/// Parameters for attaching or updating a linked source on a canonical entity.
#[derive(Clone, Copy, Debug)]
pub struct SourceLinkUpsert<'a> {
    /// User whose stored entity receives the link.
    pub user: &'a UserName,
    /// Permanent canonical entity id to link onto.
    pub canonical_id: &'a str,
    /// Source reference being linked.
    pub source: &'a EntityRef,
    /// Audio delivery class of this specific source.
    pub delivery: Delivery,
    /// How this link was established.
    pub origin: LinkOrigin,
    /// Strong-key value (for example ISRC, MBID, or native ref).
    pub key_value: &'a str,
    /// Optional quality description (for example `"FLAC 16/44.1"`).
    pub quality_hint: Option<&'a str>,
}

/// A user's manual decision about one local source of a canonical entity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LinkOverride {
    /// Link the local track and keep it across rescans.
    Pin,
    /// Remove the link and never auto-link this local track to the entity again.
    Reject,
    /// Forget the manual decision so strong-key matching applies again.
    Reset,
}

/// Outcome of [`Entities::archive`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Archived {
    /// Canonical entity the archived file is linked onto.
    pub canonical_id: String,
    /// Local catalog track id of the archived file.
    pub track_id: String,
    /// Size of the archived file in bytes.
    pub bytes: u64,
    /// An earlier archive of the same item was indexed again without downloading.
    pub reused: bool,
}

/// Canonical remote entity storage, materialization, source linking, and
/// per-user delta sync.
pub trait Entities: Port {
    /// Synchronously resolve stored remote entities for `user` from local
    /// SQLite only. Never performs network I/O and never calls `Catalog`
    /// (callers split local vs remote ids by [`EntityRef`] to avoid nested
    /// SQLite reader leases).
    ///
    /// Returns one [`Resolved`] entry per input id in input order.
    ///
    /// # Errors
    /// Returns `kernel.page_too_large` when `ids.len() > MAX_PAGE_LIMIT`, or a
    /// storage failure.
    fn resolve_stored(
        &self,
        ctx: &Ctx,
        user: &UserName,
        kind: EntityKind,
        ids: &[&str],
    ) -> Fallible<Vec<Resolved>>;

    /// Keyset-paginated bootstrap or delta sync of `user`'s materialized remote
    /// entities, tombstones, and alias redirects using a single per-user
    /// indexed `(user, seq, canonical_id)` cursor.
    ///
    /// # Errors
    /// Returns `400` on invalid cursor or `limit == 0`, `kernel.page_too_large`
    /// when `limit > MAX_PAGE_LIMIT`, or a storage failure.
    fn sync_since(
        &self,
        ctx: &Ctx,
        user: &UserName,
        cursor: SyncCursor,
        limit: usize,
    ) -> Fallible<EntitySyncPage>;

    /// Materialize one or more references into durable storage for `user` with
    /// the requested [`Retention`], consulting the in-memory snapshot cache
    /// first and falling back to [`Providers::fetch`](crate::providers::Providers::fetch)
    /// on cache miss.
    ///
    /// Returns canonical wire ids (aliases followed) in input order.
    fn materialize(
        &self,
        ctx: &Ctx,
        user: &UserName,
        refs: Vec<EntityRef>,
        retention: Retention,
    ) -> BoxFuture<Fallible<Vec<String>>>;

    /// Attach or update a linked source on an existing canonical entity of
    /// `link.user` (for example linking a newly downloaded local FLAC onto an
    /// existing `alpha~...` entity without rewriting playlists or play
    /// history). A local source the user rejected is not re-linked by an
    /// automatic origin.
    ///
    /// # Errors
    /// Returns a failure when `link.canonical_id` does not exist or storage fails.
    fn upsert_source_link(&self, ctx: &Ctx, link: &SourceLinkUpsert<'_>) -> Fallible;

    /// Record a reversible canonical merge (`from_id -> to_id`) for `user` and
    /// emit a sync redirect so clients rewrite stored references.
    ///
    /// # Errors
    /// Returns a failure when either id is absent, creates a cycle, or storage fails.
    fn record_alias(&self, ctx: &Ctx, user: &UserName, from_id: &str, to_id: &str) -> Fallible;

    /// Undo [`Entities::record_alias`]: `from_id` becomes its own canonical
    /// entity again and both ids re-sync.
    ///
    /// # Errors
    /// Returns a failure when `from_id` is not an alias or storage fails.
    fn remove_alias(&self, ctx: &Ctx, user: &UserName, from_id: &str) -> Fallible;

    /// The local catalog track that currently wins effective delivery for
    /// `user`'s entity `canonical_id` (aliases followed): a pinned link first,
    /// then a strong-key link. `None` when only remote sources exist.
    ///
    /// # Errors
    /// Returns a storage failure.
    fn local_source(
        &self,
        ctx: &Ctx,
        user: &UserName,
        canonical_id: &str,
    ) -> Fallible<Option<String>>;

    /// Apply a manual [`LinkOverride`] for local track `local_track` on
    /// `user`'s entity `canonical_id`. Overrides survive rescans.
    ///
    /// # Errors
    /// Returns a failure when the entity is unknown or not a track, the local
    /// track does not exist, or storage fails.
    fn set_local_link(
        &self,
        ctx: &Ctx,
        user: &UserName,
        canonical_id: &str,
        local_track: &str,
        action: LinkOverride,
    ) -> Fallible;

    /// Copy the full original bytes of `user`'s remote track `canonical_id`
    /// into the library import directory, index it and link it as a pinned
    /// local source. Only items whose source declared them archivable and
    /// that deliver plain bytes (never timed, DRM or preview streams) qualify.
    ///
    /// # Errors
    /// Returns a forbidden failure for items that may not be archived, a
    /// conflict when no import directory is configured, or a provider, I/O
    /// or indexing failure.
    fn archive(
        &self,
        ctx: &Ctx,
        user: &UserName,
        canonical_id: &str,
    ) -> BoxFuture<Fallible<Archived>>;

    /// Record the outcome of an upstream availability check for `(user, entity)`.
    ///
    /// Only two definitive upstream missing answers (`404`/`410`) spaced at
    /// least 24 hours apart transition an entity to `Unavailable`; transient
    /// network, auth, or 5xx errors never flip availability.
    ///
    /// # Errors
    /// Returns a storage failure.
    fn record_availability_check(
        &self,
        ctx: &Ctx,
        user: &UserName,
        entity_id: &str,
        definitive_missing: bool,
        reason: Option<Unavailability>,
    ) -> Fallible;

    /// Return the public remote provider artwork id (`pa~<32-hex>`) of a
    /// canonical entity owned by `user` and linked to local catalog track
    /// `local_track_id`, if any. Account-scoped and legacy-unscoped artwork is
    /// never returned so private covers cannot leak into shared library rows.
    ///
    /// # Errors
    /// Returns a storage failure.
    fn linked_art_id(
        &self,
        _ctx: &Ctx,
        _user: &UserName,
        _local_track_id: &str,
    ) -> Fallible<Option<String>> {
        Ok(None)
    }
}
