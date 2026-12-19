//! Implementation of the kernel `Entities` port.

use crate::config::{Settings, shared_db};
use crate::failures::EntitiesFailure;
use crate::log_events::LINK_RECONCILE_FAILED;
use crate::store;
use crate::sync_read;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};
use timbre_kernel::entities::{Archived, Entities, LinkOverride, SourceLinkUpsert};
use timbre_kernel::entity::{
    AccountView, EntityKind, EntityRef, EntitySyncPage, Resolved, Retention, Unavailability,
    effective_delivery,
};
use timbre_kernel::identity::UserName;
use timbre_kernel::page::Window;
use timbre_kernel::providers::{ProviderItem, Providers};
use timbre_kernel::{BoxFuture, Ctx, Fallible, Port, SyncCursor, log};

/// Module state implementing [`Entities`].
#[derive(Default)]
pub(crate) struct EntitiesService {
    pub(crate) settings: OnceLock<Settings>,
}

impl Port for EntitiesService {}

impl Entities for EntitiesService {
    fn resolve_stored(
        &self,
        ctx: &Ctx,
        user: &UserName,
        kind: EntityKind,
        ids: &[&str],
    ) -> Fallible<Vec<Resolved>> {
        Window::check_limit(ids.len())?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        // Strictly remote-only SQLite read; never calls Catalog to prevent
        // nested SQLite reader-lease pool exhaustion.
        let loaded = shared_db(ctx)?.get(ctx)?.read_transaction(|sql| {
            let mut out = Vec::with_capacity(ids.len());
            for &id in ids {
                out.push(store::load_one(sql, user.as_str(), id)?);
            }
            Ok(out)
        })?;

        let accounts: AccountView = ctx
            .ports()
            .get::<dyn Providers>()
            .map_or_else(AccountView::default, |p| p.account_view(user));

        let mut results = Vec::with_capacity(loaded.len());
        for entry in loaded {
            let Some(stored) = entry else {
                results.push(Resolved::Unknown);
                continue;
            };
            if stored.entity.kind != kind {
                results.push(Resolved::Unknown);
                continue;
            }
            match effective_delivery(
                &stored.entity.sources,
                &accounts,
                false,
                stored.persisted_unavailable,
            ) {
                Ok(_) => results.push(Resolved::Present(stored.entity)),
                Err(reason) => results.push(Resolved::Unavailable {
                    entity: stored.entity,
                    reason,
                }),
            }
        }
        Ok(results)
    }

    fn sync_since(
        &self,
        ctx: &Ctx,
        user: &UserName,
        cursor: SyncCursor,
        limit: usize,
    ) -> Fallible<EntitySyncPage> {
        sync_read::sync_since(ctx, user, cursor, limit)
    }

    fn materialize(
        &self,
        ctx: &Ctx,
        user: &UserName,
        refs: Vec<EntityRef>,
        retention: Retention,
    ) -> BoxFuture<Fallible<Vec<String>>> {
        let ctx = ctx.clone();
        let user = user.clone();
        Box::pin(async move { materialize_impl(&ctx, &user, refs, retention).await })
    }

    fn upsert_source_link(&self, ctx: &Ctx, link: &SourceLinkUpsert<'_>) -> Fallible {
        crate::manual::upsert_source_link(ctx, link)
    }

    fn record_alias(&self, ctx: &Ctx, user: &UserName, from_id: &str, to_id: &str) -> Fallible {
        crate::manual::record_alias(ctx, user, from_id, to_id)
    }

    fn remove_alias(&self, ctx: &Ctx, user: &UserName, from_id: &str) -> Fallible {
        crate::manual::remove_alias(ctx, user, from_id)
    }

    fn local_source(
        &self,
        ctx: &Ctx,
        user: &UserName,
        canonical_id: &str,
    ) -> Fallible<Option<String>> {
        crate::manual::local_source(ctx, user, canonical_id)
    }

    fn set_local_link(
        &self,
        ctx: &Ctx,
        user: &UserName,
        canonical_id: &str,
        local_track: &str,
        action: LinkOverride,
    ) -> Fallible {
        crate::manual::set_local_link(ctx, user, canonical_id, local_track, action)
    }

    fn archive(
        &self,
        ctx: &Ctx,
        user: &UserName,
        canonical_id: &str,
    ) -> BoxFuture<Fallible<Archived>> {
        let ctx = ctx.clone();
        let user = user.clone();
        let id = canonical_id.to_owned();
        Box::pin(async move { crate::archive::archive(&ctx, &user, &id).await })
    }

    fn record_availability_check(
        &self,
        ctx: &Ctx,
        user: &UserName,
        entity_id: &str,
        definitive_missing: bool,
        reason: Option<Unavailability>,
    ) -> Fallible {
        let now = now_ms();
        shared_db(ctx)?.get(ctx)?.write(|tx| {
            store::record_availability_at(
                tx,
                user.as_str(),
                entity_id,
                definitive_missing,
                reason,
                now,
            )
        })
    }

    fn linked_art_id(
        &self,
        ctx: &Ctx,
        user: &UserName,
        local_track_id: &str,
    ) -> Fallible<Option<String>> {
        shared_db(ctx)?
            .get(ctx)?
            .read(|sql| store::links::linked_art_id(sql, user, local_track_id))
    }
}

pub(crate) async fn materialize_impl(
    ctx: &Ctx,
    user: &UserName,
    refs: Vec<EntityRef>,
    retention: Retention,
) -> Fallible<Vec<String>> {
    Window::check_limit(refs.len())?;
    if refs.is_empty() {
        return Ok(Vec::new());
    }
    for r in &refs {
        if r.is_local() {
            return Err(
                EntitiesFailure::InvalidInput("Local references cannot be materialized.").boxed(),
            );
        }
    }

    let ordered_ids: Vec<String> = refs.iter().map(EntityRef::encode_wire).collect();
    let now = now_ms();

    // 1. Touch any references already stored in SQLite for this user.
    let work_ctx = ctx.clone();
    let user_s = user.as_str().to_owned();
    let unique_refs = dedup_refs(&refs);
    let check_ids: Vec<String> = unique_refs.iter().map(EntityRef::encode_wire).collect();
    let missing_ids: HashSet<String> = ctx
        .blocking(move || {
            let shared = shared_db(&work_ctx)?;
            let db = shared.get(&work_ctx)?;
            db.write(|tx| {
                let mut missing = HashSet::new();
                for id in check_ids {
                    if !store::touch_existing(tx, &user_s, &id, retention, now)? {
                        missing.insert(id);
                    }
                }
                Ok(missing)
            })
        })
        .await??;

    if missing_ids.is_empty() {
        return Ok(ordered_ids);
    }

    // 2. Resolve missing items via Providers::cached_snapshot first, then Providers::fetch.
    let providers = ctx
        .ports()
        .get::<dyn Providers>()
        .ok_or_else(|| EntitiesFailure::ProvidersUnavailable.boxed())?;

    let mut to_store: HashMap<String, ProviderItem> = HashMap::new();
    let mut cached_hits: Vec<ProviderItem> = Vec::new();
    let mut fetch_misses: Vec<EntityRef> = Vec::new();
    for r in unique_refs {
        let id = r.encode_wire();
        if !missing_ids.contains(&id) {
            continue;
        }
        if let Some(cached) = providers.cached_snapshot(user, &r) {
            cached_hits.push(cached.clone());
            to_store.insert(id, cached);
        } else {
            fetch_misses.push(r);
        }
    }

    // Persist `remote_art` mappings for search-cache hits BEFORE entities commits.
    if !cached_hits.is_empty() {
        let prov_art = std::sync::Arc::clone(&providers);
        let art_ctx = ctx.clone();
        ctx.blocking(move || {
            for item in &cached_hits {
                prov_art.remember_art(&art_ctx, item)?;
            }
            Ok::<(), Box<dyn timbre_kernel::Failure>>(())
        })
        .await??;
    }

    if !fetch_misses.is_empty() {
        let fetched = providers.fetch(ctx, user, fetch_misses).await?;
        for item in fetched {
            to_store.insert(item.entity_ref.encode_wire(), item);
        }
    }

    for needed in &missing_ids {
        if !to_store.contains_key(needed) {
            return Err(
                EntitiesFailure::NotFound("One or more remote entities were not found.").boxed(),
            );
        }
    }

    // 3. Commit all newly materialized items in one write transaction.
    let items_to_write: Vec<ProviderItem> = to_store.into_values().collect();
    let write_ctx = ctx.clone();
    let user_w = user.as_str().to_owned();
    let user_l = user.clone();
    ctx.blocking(move || {
        let shared = shared_db(&write_ctx)?;
        let db = shared.get(&write_ctx)?;
        db.write(|tx| {
            for item in &items_to_write {
                store::upsert_materialized(tx, &user_w, item, retention, now)?;
            }
            Ok(())
        })?;
        relink_after_materialize(&write_ctx, &user_l);
        Ok::<(), Box<dyn timbre_kernel::Failure>>(())
    })
    .await??;

    Ok(ordered_ids)
}

/// A remote track materialized after its local file was indexed links here;
/// a failed pass must not undo the user's star or playlist add.
fn relink_after_materialize(ctx: &Ctx, user: &UserName) {
    if let Err(failure) = crate::autolink::reconcile(ctx, Some(user)) {
        log!(
            ctx,
            warn,
            LINK_RECONCILE_FAILED,
            user = user.as_str(),
            code = failure.code().as_str()
        );
    }
}

fn dedup_refs(refs: &[EntityRef]) -> Vec<EntityRef> {
    let mut seen = HashSet::with_capacity(refs.len());
    let mut out = Vec::with_capacity(refs.len());
    for r in refs {
        if seen.insert(r.encode_wire()) {
            out.push(r.clone());
        }
    }
    out
}

pub(crate) fn now_ms() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    i64::try_from(millis).unwrap_or(i64::MAX)
}
