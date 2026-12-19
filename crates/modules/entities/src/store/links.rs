//! Source-link rows, manual link overrides and aliases (`entities_source_link`,
//! `entities_link_override`, `entities_item.alias_to`).

use super::{next_seq, sql_err};
use crate::failures::EntitiesFailure;
use timbre_edge_sqlite::rusqlite::{Connection, OptionalExtension as _, params};
use timbre_kernel::Fallible;
use timbre_kernel::entity::{Delivery, EntityKind, LinkOrigin};
use timbre_kernel::identity::UserName;

/// Override state: the user linked this local track by hand.
pub(crate) const OVERRIDE_PINNED: i64 = 1;
/// Override state: the user refused this local track for the entity.
pub(crate) const OVERRIDE_REJECTED: i64 = 2;

/// Source label stored for local catalog links.
pub(crate) const LOCAL: &str = "local";

/// The surviving canonical id and kind for `(user, id)`, following an alias.
pub(crate) fn canonical_of(
    sql: &Connection,
    user: &str,
    id: &str,
) -> Fallible<Option<(String, EntityKind)>> {
    let row: Option<(String, i64, Option<String>)> = sql
        .query_row(
            "SELECT canonical_id, kind, alias_to FROM entities_item
             WHERE user = ?1 AND canonical_id = ?2",
            params![user, id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(|e| sql_err(&e))?;
    let Some((canonical, kind_code, alias_to)) = row else {
        return Ok(None);
    };
    let kind = EntityKind::from_code(kind_code).ok_or_else(|| {
        EntitiesFailure::Internal("invalid stored entity kind".to_owned()).boxed()
    })?;
    Ok(Some((alias_to.unwrap_or(canonical), kind)))
}

/// Give `canonical_id` a fresh sequence number so delta sync re-emits it.
pub(crate) fn touch_seq(tx: &Connection, user: &str, canonical_id: &str) -> Fallible {
    let seq = i64::try_from(next_seq(tx, user)?).unwrap_or(i64::MAX);
    tx.execute(
        "UPDATE entities_item SET seq = ?1 WHERE user = ?2 AND canonical_id = ?3",
        params![seq, user, canonical_id],
    )
    .map_err(|e| sql_err(&e))?;
    Ok(())
}

/// Stored override state of one local track on one entity.
pub(crate) fn override_state(
    sql: &Connection,
    user: &str,
    canonical_id: &str,
    native: &str,
) -> Fallible<Option<i64>> {
    sql.query_row(
        "SELECT state FROM entities_link_override
         WHERE user = ?1 AND canonical_id = ?2 AND source = ?3 AND native = ?4",
        params![user, canonical_id, LOCAL, native],
        |r| r.get(0),
    )
    .optional()
    .map_err(|e| sql_err(&e))
}

/// Record (`Some`) or forget (`None`) a manual decision about a local track.
pub(crate) fn write_override(
    tx: &Connection,
    user: &str,
    canonical_id: &str,
    native: &str,
    state: Option<i64>,
    now_ms: i64,
) -> Fallible {
    match state {
        Some(state) => tx.execute(
            "INSERT INTO entities_link_override (user, canonical_id, source, native, state, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(user, canonical_id, source, native) DO UPDATE SET
                state = excluded.state, updated_at_ms = excluded.updated_at_ms",
            params![user, canonical_id, LOCAL, native, state, now_ms],
        ),
        None => tx.execute(
            "DELETE FROM entities_link_override
             WHERE user = ?1 AND canonical_id = ?2 AND source = ?3 AND native = ?4",
            params![user, canonical_id, LOCAL, native],
        ),
    }
    .map_err(|e| sql_err(&e))?;
    Ok(())
}

/// One row to write into `entities_source_link`.
pub(crate) struct LinkRow<'a> {
    pub(crate) source: &'a str,
    pub(crate) native: &'a str,
    pub(crate) delivery: Delivery,
    pub(crate) origin: LinkOrigin,
    pub(crate) quality_hint: Option<&'a str>,
}

/// Insert or replace one source link of `canonical_id`.
pub(crate) fn put_link(
    tx: &Connection,
    user: &str,
    canonical_id: &str,
    link: &LinkRow<'_>,
) -> Fallible {
    let confidence: i64 = if link.origin.is_strong() { 100 } else { 50 };
    tx.execute(
        "INSERT INTO entities_source_link (user, canonical_id, source, native, delivery, origin, confidence, quality_hint)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(user, canonical_id, source, native) DO UPDATE SET
            delivery = excluded.delivery, origin = excluded.origin,
            confidence = excluded.confidence, quality_hint = excluded.quality_hint",
        params![
            user,
            canonical_id,
            link.source,
            link.native,
            link.delivery.code(),
            link.origin.code(),
            confidence,
            link.quality_hint,
        ],
    )
    .map_err(|e| sql_err(&e))?;
    Ok(())
}

/// Remove one local link of `canonical_id`; `true` when a row was deleted.
pub(crate) fn delete_local_link(
    tx: &Connection,
    user: &str,
    canonical_id: &str,
    native: &str,
) -> Fallible<bool> {
    let removed = tx
        .execute(
            "DELETE FROM entities_source_link
             WHERE user = ?1 AND canonical_id = ?2 AND source = ?3 AND native = ?4",
            params![user, canonical_id, LOCAL, native],
        )
        .map_err(|e| sql_err(&e))?;
    Ok(removed > 0)
}

/// Local links stored directly on `canonical_id`, as `(native, origin)`.
pub(crate) fn local_links(
    sql: &Connection,
    user: &str,
    canonical_id: &str,
) -> Fallible<Vec<(String, LinkOrigin)>> {
    let mut stmt = sql
        .prepare_cached(
            "SELECT native, origin FROM entities_source_link
             WHERE user = ?1 AND canonical_id = ?2 AND source = ?3
             ORDER BY native",
        )
        .map_err(|e| sql_err(&e))?;
    let rows = stmt
        .query_map(params![user, canonical_id, LOCAL], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })
        .map_err(|e| sql_err(&e))?;
    let mut out = Vec::new();
    for row in rows {
        let (native, code) = row.map_err(|e| sql_err(&e))?;
        if let Some(origin) = LinkOrigin::from_code(code) {
            out.push((native, origin));
        }
    }
    Ok(out)
}

/// The local track that wins delivery for `canonical_id` (aliased entities
/// included): a user link first, then any other strong link, lowest id first.
pub(crate) fn winning_local(
    sql: &Connection,
    user: &str,
    canonical_id: &str,
) -> Fallible<Option<String>> {
    sql.query_row(
        "SELECT native FROM entities_source_link
         WHERE user = ?1 AND source = ?3 AND origin != ?4
           AND (canonical_id = ?2 OR canonical_id IN (
               SELECT canonical_id FROM entities_item WHERE user = ?1 AND alias_to = ?2))
         ORDER BY CASE origin WHEN ?5 THEN 0 ELSE 1 END, length(native), native
         LIMIT 1",
        params![
            user,
            canonical_id,
            LOCAL,
            LinkOrigin::Suggested.code(),
            LinkOrigin::User.code()
        ],
        |r| r.get(0),
    )
    .optional()
    .map_err(|e| sql_err(&e))
}

/// Return a public remote provider artwork id (`pa~<32-hex>`) from a canonical
/// entity owned by `user` and linked to `local_track_id`, preferring user-pinned
/// and highest-confidence links. Account-scoped (`1`) and legacy (`NULL`) rows
/// are excluded so private covers never promote into shared library albums.
pub(crate) fn linked_art_id(
    sql: &Connection,
    user: &UserName,
    local_track_id: &str,
) -> Fallible<Option<String>> {
    sql.query_row(
        "SELECT i.art_id
         FROM entities_source_link l
         JOIN entities_item i
           ON i.user = l.user AND i.canonical_id = l.canonical_id
         WHERE l.user = ?1 AND l.source = ?2 AND l.native = ?3 AND l.origin != ?4
           AND i.art_scope = 0
           AND i.art_id IS NOT NULL AND i.art_id != ''
         ORDER BY CASE l.origin WHEN ?5 THEN 0 ELSE 1 END, l.confidence DESC, i.touched_at_ms DESC
         LIMIT 1",
        params![
            user.as_str(),
            LOCAL,
            local_track_id,
            LinkOrigin::Suggested.code(),
            LinkOrigin::User.code()
        ],
        |r| r.get(0),
    )
    .optional()
    .map_err(|e| sql_err(&e))
}

/// Merge `from_id` into `to_id`, re-pointing aliases of `from_id` so they never chain.
pub(crate) fn set_alias(tx: &Connection, user: &str, from_id: &str, to_id: &str) -> Fallible {
    let incoming: Vec<String> = {
        let mut stmt = tx
            .prepare("SELECT canonical_id FROM entities_item WHERE user = ?1 AND alias_to = ?2")
            .map_err(|e| sql_err(&e))?;
        let rows = stmt
            .query_map(params![user, from_id], |r| r.get(0))
            .map_err(|e| sql_err(&e))?;
        rows.collect::<Result<_, _>>().map_err(|e| sql_err(&e))?
    };
    for id in incoming.iter().map(String::as_str).chain([from_id]) {
        tx.execute(
            "UPDATE entities_item SET alias_to = ?1 WHERE user = ?2 AND canonical_id = ?3",
            params![to_id, user, id],
        )
        .map_err(|e| sql_err(&e))?;
        touch_seq(tx, user, id)?;
    }
    touch_seq(tx, user, to_id)
}

/// Undo an alias; returns the id it pointed to, or `None` when `from_id` was no alias.
pub(crate) fn clear_alias(tx: &Connection, user: &str, from_id: &str) -> Fallible<Option<String>> {
    let target: Option<Option<String>> = tx
        .query_row(
            "SELECT alias_to FROM entities_item WHERE user = ?1 AND canonical_id = ?2",
            params![user, from_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| sql_err(&e))?;
    let Some(Some(target)) = target else {
        return Ok(None);
    };
    tx.execute(
        "UPDATE entities_item SET alias_to = NULL WHERE user = ?1 AND canonical_id = ?2",
        params![user, from_id],
    )
    .map_err(|e| sql_err(&e))?;
    touch_seq(tx, user, from_id)?;
    touch_seq(tx, user, &target)?;
    Ok(Some(target))
}
