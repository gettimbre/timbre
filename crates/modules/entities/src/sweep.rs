//! Periodic sweep job enforcing transient retention, 24h grace protection,
//! reference re-promotion, and the per-user transient cap.

use crate::config::{Settings, shared_db};
use crate::log_events;
use crate::store::{self, RETENTION_DURABLE, RETENTION_TRANSIENT, sql_err};
use std::collections::HashSet;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use timbre_edge_sqlite::rusqlite::params;
use timbre_kernel::activity::{Activity, ItemKind};
use timbre_kernel::entity::EntityKind;
use timbre_kernel::identity::UserName;
use timbre_kernel::page::MAX_PAGE_LIMIT;
use timbre_kernel::playlists::Playlists;
use timbre_kernel::{BoxFuture, Ctx, Fallible, log, run_periodic};

/// Summary counts returned by one sweep pass (used for logging and tests).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SweepStats {
    pub(crate) promoted: u64,
    pub(crate) demoted: u64,
    pub(crate) evicted: u64,
}

/// Kernel-managed background job running [`run_sweep_once`] periodically until
/// server shutdown.
pub(crate) fn sweep_job(ctx: Ctx) -> BoxFuture<Fallible> {
    Box::pin(async move {
        let interval = Duration::from_secs(crate::state(&ctx)?.settings().sweep_interval_secs);
        run_periodic(
            &ctx,
            interval,
            interval,
            log_events::SWEEP_FAILED,
            sweep_pass,
        )
        .await
    })
}

fn sweep_pass(ctx: &Ctx) -> Fallible {
    let settings = crate::state(ctx)?.settings();
    let stats = run_sweep_once(ctx, settings, now_ms())?;
    if stats.promoted > 0 || stats.demoted > 0 || stats.evicted > 0 {
        log!(
            ctx,
            info,
            log_events::SWEEP_COMPLETED,
            promoted = stats.promoted,
            demoted = stats.demoted,
            evicted = stats.evicted
        );
    }
    Ok(())
}

/// Execute one deterministic sweep pass across every user in `entities_user_seq`.
pub(crate) fn run_sweep_once(ctx: &Ctx, settings: Settings, now_ms: i64) -> Fallible<SweepStats> {
    let shared = shared_db(ctx)?;
    let db = shared.get(ctx)?;
    let users: Vec<String> = db.read(|sql| {
        let mut stmt = sql
            .prepare("SELECT user FROM entities_user_seq")
            .map_err(|e| sql_err(&e))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| sql_err(&e))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| sql_err(&e))?);
        }
        Ok(out)
    })?;

    let mut total = SweepStats::default();
    let grace_cutoff = now_ms.saturating_sub(i64::try_from(settings.grace_ms).unwrap_or(i64::MAX));
    let ttl_ms = i64::try_from(settings.transient_ttl_ms).unwrap_or(i64::MAX);

    for raw_user in users {
        let Some(user) = UserName::parse_canonical(&raw_user) else {
            continue;
        };
        let candidates: Vec<(String, i64)> = db.read(|sql| {
            let mut stmt = sql
                .prepare("SELECT canonical_id, kind FROM entities_item WHERE user = ?1")
                .map_err(|e| sql_err(&e))?;
            let rows = stmt
                .query_map([user.as_str()], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })
                .map_err(|e| sql_err(&e))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| sql_err(&e))?);
            }
            Ok(out)
        })?;
        // Collect live references from Activity and Playlists STRICTLY outside
        // our SQLite write transaction so we never nest DB locks.
        let referenced = collect_referenced(ctx, &user, &candidates)?;
        let stats = db.write(|tx| {
            sweep_user(
                tx,
                user.as_str(),
                &referenced,
                now_ms,
                grace_cutoff,
                ttl_ms,
                settings.max_transient_per_user,
            )
        })?;
        total.promoted = total.promoted.saturating_add(stats.promoted);
        total.demoted = total.demoted.saturating_add(stats.demoted);
        total.evicted = total.evicted.saturating_add(stats.evicted);
    }
    Ok(total)
}

fn collect_referenced(
    ctx: &Ctx,
    user: &UserName,
    candidates: &[(String, i64)],
) -> Fallible<HashSet<String>> {
    let mut refs = HashSet::new();
    let mut tracks: Vec<&str> = Vec::new();
    let mut albums: Vec<&str> = Vec::new();
    let mut artists: Vec<&str> = Vec::new();
    for (id, kind_code) in candidates {
        match EntityKind::from_code(*kind_code) {
            Some(EntityKind::Track) => tracks.push(id.as_str()),
            Some(EntityKind::Album) => albums.push(id.as_str()),
            Some(EntityKind::Artist) => artists.push(id.as_str()),
            Some(EntityKind::Playlist) | None => {}
        }
    }
    if let Some(activity) = ctx.ports().get::<dyn Activity>() {
        for (kind, ids) in [
            (ItemKind::Track, tracks.as_slice()),
            (ItemKind::Album, albums.as_slice()),
            (ItemKind::Artist, artists.as_slice()),
        ] {
            for chunk in ids.chunks(MAX_PAGE_LIMIT) {
                for id in activity.referenced(ctx, user, kind, chunk)? {
                    refs.insert(id);
                }
            }
        }
    }
    if let Some(playlists) = ctx.ports().get::<dyn Playlists>() {
        for chunk in tracks.chunks(MAX_PAGE_LIMIT) {
            for id in playlists.referenced_tracks(ctx, user, chunk)? {
                refs.insert(id);
            }
        }
    }
    Ok(refs)
}

fn sweep_user(
    tx: &timbre_edge_sqlite::rusqlite::Connection,
    user: &str,
    referenced: &HashSet<String>,
    now_ms: i64,
    grace_cutoff: i64,
    ttl_ms: i64,
    max_transient: usize,
) -> Fallible<SweepStats> {
    let mut stats = SweepStats::default();
    let mut stmt = tx
        .prepare(
            "SELECT canonical_id, retention, retain_until_ms, touched_at_ms
             FROM entities_item WHERE user = ?1",
        )
        .map_err(|e| sql_err(&e))?;
    let rows: Vec<(String, i64, Option<i64>, i64)> = stmt
        .query_map([user], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .map_err(|e| sql_err(&e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| sql_err(&e))?;
    drop(stmt);

    let mut remaining_transient: Vec<(i64, String)> = Vec::new();
    for (id, retention, retain_until, touched_at) in rows {
        let is_ref = referenced.contains(&id);
        let in_grace = touched_at > grace_cutoff;

        if is_ref {
            if retention != RETENTION_DURABLE {
                tx.execute(
                    "UPDATE entities_item SET retention = ?1, retain_until_ms = NULL
                     WHERE user = ?2 AND canonical_id = ?3",
                    params![RETENTION_DURABLE, user, &id],
                )
                .map_err(|e| sql_err(&e))?;
                stats.promoted = stats.promoted.saturating_add(1);
            }
            continue;
        }

        if retention == RETENTION_DURABLE {
            if !in_grace {
                let until = now_ms.saturating_add(ttl_ms);
                tx.execute(
                    "UPDATE entities_item SET retention = ?1, retain_until_ms = ?2
                     WHERE user = ?3 AND canonical_id = ?4",
                    params![RETENTION_TRANSIENT, until, user, &id],
                )
                .map_err(|e| sql_err(&e))?;
                stats.demoted = stats.demoted.saturating_add(1);
                remaining_transient.push((touched_at, id));
            }
            continue;
        }

        // Transient & unreferenced: expire past retain_until_ms if outside grace.
        let expired = retain_until.is_some_and(|until| until <= now_ms);
        if expired && !in_grace {
            store::tombstone_delete(tx, user, &id)?;
            stats.evicted = stats.evicted.saturating_add(1);
        } else {
            remaining_transient.push((touched_at, id));
        }
    }

    // Enforce per-user transient cap by evicting oldest `touched_at_ms ASC`.
    if remaining_transient.len() > max_transient {
        remaining_transient.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let excess = remaining_transient.len() - max_transient;
        for (_, id) in remaining_transient.into_iter().take(excess) {
            store::tombstone_delete(tx, user, &id)?;
            stats.evicted = stats.evicted.saturating_add(1);
        }
    }

    Ok(stats)
}

fn now_ms() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    i64::try_from(millis).unwrap_or(i64::MAX)
}
