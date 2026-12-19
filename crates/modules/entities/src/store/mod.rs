//! Pure SQLite persistence helpers for `entities_*` tables.

mod hydrate;
pub(crate) mod links;
mod meta;

#[cfg(test)]
pub(crate) use hydrate::TWO_STRIKE_WINDOW_MS;
pub(crate) use hydrate::{StoredArtist, hydrate, load_links, map_item_row, record_availability_at};

use crate::failures::EntitiesFailure;
use timbre_edge_sqlite::json;
use timbre_edge_sqlite::rusqlite::{Connection, OptionalExtension as _, params};
use timbre_kernel::Fallible;
use timbre_kernel::catalog::{TrackKey, normalize_key};
use timbre_kernel::entity::{
    Entity, LinkOrigin, ProviderId, Retention, SnapshotScope, Unavailability,
};
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::ProviderItem;

pub(crate) const RETENTION_DURABLE: i64 = 1;
pub(crate) const RETENTION_TRANSIENT: i64 = 2;

/// Stored item row hydrated with its persisted unavailability code (if any).
pub(crate) struct StoredEntity {
    pub(crate) entity: Entity,
    pub(crate) persisted_unavailable: Option<Unavailability>,
}

/// Allocate the next monotonic per-user sequence number inside a write tx.
pub(crate) fn next_seq(tx: &Connection, user: &str) -> Fallible<u64> {
    let current: Option<i64> = tx
        .query_row(
            "SELECT seq FROM entities_user_seq WHERE user = ?1",
            [user],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| sql_err(&e))?;
    let next = current.unwrap_or(0).saturating_add(1);
    tx.execute(
        "INSERT INTO entities_user_seq (user, seq, pruned_through_seq) VALUES (?1, ?2, 0)
         ON CONFLICT(user) DO UPDATE SET seq = excluded.seq",
        params![user, next],
    )
    .map_err(|e| sql_err(&e))?;
    Ok(u64::try_from(next).unwrap_or(0))
}

/// Return `(latest_seq, pruned_through_seq)` for `user` (`(0, 0)` if unseen).
pub(crate) fn user_seq_state(sql: &Connection, user: &str) -> Fallible<(u64, u64)> {
    let row: Option<(i64, i64)> = sql
        .query_row(
            "SELECT seq, pruned_through_seq FROM entities_user_seq WHERE user = ?1",
            [user],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| sql_err(&e))?;
    Ok(match row {
        Some((s, p)) => (u64::try_from(s).unwrap_or(0), u64::try_from(p).unwrap_or(0)),
        None => (0, 0),
    })
}

/// Column list read by [`map_item_row`].
pub(crate) const ITEM_COLUMNS: &str = "canonical_id, kind, seq, rev, title, artists_json,
    album_ref, album_name, duration_ms, isrc, art_id, explicit, track_number, disc_number,
    year, region, playable_formats_json, provider_liked, unavailable_code, meta_json,
    archivable, alias_to";

/// Load one stored entity by `(user, canonical_id)` along with its source links.
pub(crate) fn load_one(
    sql: &Connection,
    user: &str,
    canonical_id: &str,
) -> Fallible<Option<StoredEntity>> {
    let row = sql
        .query_row(
            &format!(
                "SELECT {ITEM_COLUMNS} FROM entities_item WHERE user = ?1 AND canonical_id = ?2"
            ),
            params![user, canonical_id],
            map_item_row,
        )
        .optional()
        .map_err(|e| sql_err(&e))?;
    let Some(raw) = row else {
        return Ok(None);
    };
    if let Some(target) = raw.alias_to.as_deref() {
        // Aliases never chain (`record_alias` re-points incoming aliases), so
        // one hop reaches the surviving entity.
        let target_row = sql
            .query_row(
                &format!(
                    "SELECT {ITEM_COLUMNS} FROM entities_item
                     WHERE user = ?1 AND canonical_id = ?2 AND alias_to IS NULL"
                ),
                params![user, target],
                map_item_row,
            )
            .optional()
            .map_err(|e| sql_err(&e))?;
        let Some(survivor) = target_row else {
            return Ok(None);
        };
        let sources = load_links(sql, user, &survivor.canonical_id)?;
        return Ok(Some(hydrate(survivor, sources)?));
    }
    let sources = load_links(sql, user, canonical_id)?;
    Ok(Some(hydrate(raw, sources)?))
}

/// Touch an already-stored item's retention and `touched_at_ms`. Returns `true`
/// if the row existed.
pub(crate) fn touch_existing(
    tx: &Connection,
    user: &str,
    canonical_id: &str,
    retention: Retention,
    now_ms: i64,
) -> Fallible<bool> {
    let existing: Option<(i64, Option<i64>)> = tx
        .query_row(
            "SELECT retention, retain_until_ms FROM entities_item
             WHERE user = ?1 AND canonical_id = ?2",
            params![user, canonical_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(|e| sql_err(&e))?;
    let Some((cur_ret, cur_until)) = existing else {
        return Ok(false);
    };
    let (next_ret, next_until) = match retention {
        Retention::Durable => (RETENTION_DURABLE, None),
        Retention::Transient { .. } if cur_ret == RETENTION_DURABLE => {
            (RETENTION_DURABLE, cur_until)
        }
        Retention::Transient { retain_until_ms } => {
            let req = i64::try_from(retain_until_ms).unwrap_or(i64::MAX);
            (
                RETENTION_TRANSIENT,
                Some(cur_until.map_or(req, |c| c.max(req))),
            )
        }
    };
    tx.execute(
        "UPDATE entities_item
         SET retention = ?1, retain_until_ms = ?2, touched_at_ms = ?3
         WHERE user = ?4 AND canonical_id = ?5",
        params![next_ret, next_until, now_ms, user, canonical_id],
    )
    .map_err(|e| sql_err(&e))?;
    Ok(true)
}

const UPSERT_ITEM_SQL: &str = "
INSERT INTO entities_item (
    user, canonical_id, provider, kind, native, delivery,
    retention, retain_until_ms, touched_at_ms, seq, rev,
    title, artists_json, album_ref, album_name, duration_ms,
    isrc, art_id, explicit, track_number, disc_number, year,
    region, playable_formats_json, provider_liked, meta_json,
    first_missing_at_ms, unavailable_code, archivable, mbid, art_scope
) VALUES (
    ?1, ?2, ?3, ?4, ?5, ?6,
    ?7, ?8, ?9, ?10, 1,
    ?11, ?12, ?13, ?14, ?15,
    ?16, ?17, ?18, ?19, ?20, ?21,
    ?22, ?23, ?24, ?25,
    NULL, NULL, ?26, ?27, ?28
)
ON CONFLICT(user, canonical_id) DO UPDATE SET
    delivery = excluded.delivery,
    retention = CASE
        WHEN entities_item.retention = 1 OR excluded.retention = 1 THEN 1
        ELSE 2
    END,
    retain_until_ms = CASE
        WHEN entities_item.retention = 1 OR excluded.retention = 1 THEN NULL
        ELSE MAX(COALESCE(entities_item.retain_until_ms, 0), COALESCE(excluded.retain_until_ms, 0))
    END,
    touched_at_ms = excluded.touched_at_ms,
    seq = excluded.seq,
    rev = entities_item.rev + 1,
    title = excluded.title,
    artists_json = excluded.artists_json,
    album_ref = excluded.album_ref,
    album_name = excluded.album_name,
    duration_ms = excluded.duration_ms,
    isrc = excluded.isrc,
    art_id = excluded.art_id,
    explicit = excluded.explicit,
    track_number = excluded.track_number,
    disc_number = excluded.disc_number,
    year = excluded.year,
    region = excluded.region,
    playable_formats_json = excluded.playable_formats_json,
    provider_liked = excluded.provider_liked,
    meta_json = excluded.meta_json,
    archivable = excluded.archivable,
    mbid = excluded.mbid,
    art_scope = excluded.art_scope,
    first_missing_at_ms = NULL,
    unavailable_code = NULL";

/// Upsert one materialized remote [`ProviderItem`] and its `Origin` link.
pub(crate) fn upsert_materialized(
    tx: &Connection,
    user: &str,
    item: &ProviderItem,
    retention: Retention,
    now_ms: i64,
) -> Fallible<String> {
    let canonical_id = item.entity_ref.encode_wire();
    let Some(provider) = item.entity_ref.source.provider() else {
        return Err(
            EntitiesFailure::InvalidInput("Cannot materialize a local entity reference.").boxed(),
        );
    };
    let seq = next_seq(tx, user)?;
    let seq_i64 = i64::try_from(seq).unwrap_or(i64::MAX);
    let (ret_code, ret_until) = match retention {
        Retention::Durable => (RETENTION_DURABLE, None),
        Retention::Transient { retain_until_ms } => (
            RETENTION_TRANSIENT,
            Some(i64::try_from(retain_until_ms).unwrap_or(i64::MAX)),
        ),
    };
    let s = &item.snapshot;
    let artists: Vec<StoredArtist> = s
        .artists
        .iter()
        .map(|a| StoredArtist {
            id: a.id.clone(),
            name: a.name.clone(),
            role: a.role.clone(),
        })
        .collect();
    let artists_json = json::encode(&artists)?;
    let formats_json = json::encode(&s.playable_formats)?;
    let meta_json = meta::encode(&s.meta)?;

    tx.execute(
        UPSERT_ITEM_SQL,
        params![
            user,
            &canonical_id,
            provider.as_str(),
            item.entity_ref.kind.code(),
            item.entity_ref.native.as_str(),
            item.delivery.code(),
            ret_code,
            ret_until,
            now_ms,
            seq_i64,
            &s.title,
            &artists_json,
            &s.album_ref,
            &s.album_name,
            s.duration_ms.and_then(|v| i64::try_from(v).ok()),
            &s.isrc,
            &s.art_id,
            s.explicit.map(i64::from),
            s.track_number.map(i64::from),
            s.disc_number.map(i64::from),
            s.year.map(i64::from),
            &s.region,
            &formats_json,
            s.provider_liked.map(i64::from),
            &meta_json,
            i64::from(s.archivable),
            s.meta
                .mbid
                .as_deref()
                .and_then(|raw| normalize_key(TrackKey::RecordingMbid, raw)),
            s.art_id.as_ref().map(|_| match item.scope {
                SnapshotScope::Public => 0_i64,
                SnapshotScope::Account => 1_i64,
            }),
        ],
    )
    .map_err(|e| sql_err(&e))?;

    tx.execute(
        "INSERT INTO entities_source_link (user, canonical_id, source, native, delivery, origin, confidence, quality_hint)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 100, NULL)
         ON CONFLICT(user, canonical_id, source, native) DO UPDATE SET
            delivery = excluded.delivery",
        params![
            user,
            &canonical_id,
            provider.as_str(),
            item.entity_ref.native.as_str(),
            item.delivery.code(),
            LinkOrigin::Origin.code(),
        ],
    )
    .map_err(|e| sql_err(&e))?;

    tx.execute(
        "DELETE FROM entities_tombstone WHERE user = ?1 AND canonical_id = ?2",
        params![user, &canonical_id],
    )
    .map_err(|e| sql_err(&e))?;

    Ok(canonical_id)
}

/// Delete one entity for `user` and emit a sync tombstone.
pub(crate) fn tombstone_delete(tx: &Connection, user: &str, canonical_id: &str) -> Fallible {
    let seq = next_seq(tx, user)?;
    let seq_i64 = i64::try_from(seq).unwrap_or(i64::MAX);
    tx.execute(
        "DELETE FROM entities_source_link WHERE user = ?1 AND canonical_id = ?2",
        params![user, canonical_id],
    )
    .map_err(|e| sql_err(&e))?;
    tx.execute(
        "DELETE FROM entities_item WHERE user = ?1 AND canonical_id = ?2",
        params![user, canonical_id],
    )
    .map_err(|e| sql_err(&e))?;
    tx.execute(
        "DELETE FROM entities_tombstone WHERE user = ?1 AND canonical_id = ?2",
        params![user, canonical_id],
    )
    .map_err(|e| sql_err(&e))?;
    tx.execute(
        "DELETE FROM entities_link_override WHERE user = ?1 AND canonical_id = ?2",
        params![user, canonical_id],
    )
    .map_err(|e| sql_err(&e))?;
    tx.execute(
        "INSERT INTO entities_tombstone (user, seq, canonical_id) VALUES (?1, ?2, ?3)",
        params![user, seq_i64, canonical_id],
    )
    .map_err(|e| sql_err(&e))?;
    Ok(())
}

/// Purge all stored entities belonging to `(user, provider)` on `ProviderUnlinked`.
pub(crate) fn purge_provider(
    tx: &Connection,
    user: &UserName,
    provider: &ProviderId,
) -> Fallible<usize> {
    let mut stmt = tx
        .prepare("SELECT canonical_id FROM entities_item WHERE user = ?1 AND provider = ?2")
        .map_err(|e| sql_err(&e))?;
    let ids: Vec<String> = stmt
        .query_map(params![user.as_str(), provider.as_str()], |r| r.get(0))
        .map_err(|e| sql_err(&e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| sql_err(&e))?;
    drop(stmt);
    for id in &ids {
        tombstone_delete(tx, user.as_str(), id)?;
    }
    Ok(ids.len())
}

/// Purge every row belonging to `user` on `UserRemoved`.
pub(crate) fn purge_user(tx: &Connection, user: &UserName) -> Fallible<usize> {
    let u = user.as_str();
    tx.execute("DELETE FROM entities_source_link WHERE user = ?1", [u])
        .map_err(|e| sql_err(&e))?;
    tx.execute("DELETE FROM entities_link_override WHERE user = ?1", [u])
        .map_err(|e| sql_err(&e))?;
    let removed = tx
        .execute("DELETE FROM entities_item WHERE user = ?1", [u])
        .map_err(|e| sql_err(&e))?;
    tx.execute("DELETE FROM entities_tombstone WHERE user = ?1", [u])
        .map_err(|e| sql_err(&e))?;
    tx.execute("DELETE FROM entities_user_seq WHERE user = ?1", [u])
        .map_err(|e| sql_err(&e))?;
    Ok(removed)
}

pub(crate) fn sql_err(
    err: &timbre_edge_sqlite::rusqlite::Error,
) -> Box<dyn timbre_kernel::Failure> {
    EntitiesFailure::Internal(format!("sqlite error: {err}")).boxed()
}
