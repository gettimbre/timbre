//! Persistent SQLite cache for Smart Source Resolver canonical matches
//! (`providers_resolver_cache`), with TTL expiration and config-hash
//! invalidation.

use crate::config::shared_db;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use timbre_edge_sqlite::rusqlite::{OptionalExtension as _, params};
use timbre_kernel::Ctx;
use timbre_kernel::entity::{EntityKind, EntityRef};
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::{FallbackTarget, MatchMethod, ResolvedFallback};

const KIND_LIBRARY: &str = "library";
const KIND_REMOTE: &str = "remote";

fn now_ms_u64() -> u64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    u64::try_from(millis).unwrap_or(u64::MAX)
}

fn encode_target(found: &ResolvedFallback) -> (&'static str, String) {
    match &found.target {
        FallbackTarget::Library { track_id } => (KIND_LIBRARY, track_id.clone()),
        FallbackTarget::Remote { track } => (KIND_REMOTE, track.encode_wire()),
    }
}

fn decode_target(kind: &str, target_id: String, method_raw: &str) -> Option<ResolvedFallback> {
    let match_method = match method_raw {
        "isrc" => MatchMethod::Isrc,
        "metadata" => MatchMethod::Metadata,
        _ => return None,
    };
    let target = match kind {
        KIND_LIBRARY => FallbackTarget::Library {
            track_id: target_id,
        },
        KIND_REMOTE => {
            let track = EntityRef::parse_wire(EntityKind::Track, &target_id).ok()?;
            FallbackTarget::Remote { track }
        }
        _ => return None,
    };
    Some(ResolvedFallback {
        target,
        match_method,
    })
}

/// Look up a fresh, config-valid cached match in SQLite.
pub(crate) async fn load(
    ctx: &Ctx,
    user: &UserName,
    track: &EntityRef,
    config_hash: &str,
) -> Option<ResolvedFallback> {
    let Ok(shared) = shared_db(ctx) else {
        return None;
    };
    let work_ctx = ctx.clone();
    let user_s = user.as_str().to_owned();
    let track_s = track.encode_wire();
    let hash_s = config_hash.to_owned();
    let now = i64::try_from(now_ms_u64()).unwrap_or(i64::MAX);
    ctx.blocking(move || {
        let db = shared.get(&work_ctx).ok()?;
        db.read(|sql| {
            let row = sql
                .query_row(
                    "SELECT target_kind, target_id, match_method
                     FROM providers_resolver_cache
                     WHERE user = ?1 AND track_wire = ?2
                       AND config_hash = ?3 AND expires_at_ms > ?4",
                    params![user_s, track_s, hash_s, now],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    },
                )
                .optional()
                .ok()
                .flatten();
            Ok(row.and_then(|(k, id, m)| decode_target(&k, id, &m)))
        })
        .ok()
        .flatten()
    })
    .await
    .ok()
    .flatten()
}

/// Persist a resolved canonical match in SQLite with TTL `ttl`.
pub(crate) async fn store(
    ctx: &Ctx,
    user: &UserName,
    track: &EntityRef,
    config_hash: &str,
    found: &ResolvedFallback,
    ttl: Duration,
) {
    let Ok(shared) = shared_db(ctx) else {
        return;
    };
    let (kind, target_id) = encode_target(found);
    let method = found.match_method.as_str();
    let ttl_ms = u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX);
    let now = now_ms_u64();
    let expires_at = i64::try_from(now.saturating_add(ttl_ms)).unwrap_or(i64::MAX);
    let now_i64 = i64::try_from(now).unwrap_or(i64::MAX);
    let work_ctx = ctx.clone();
    let user_s = user.as_str().to_owned();
    let track_s = track.encode_wire();
    let hash_s = config_hash.to_owned();
    let _ = ctx
        .blocking(move || {
            let Ok(db) = shared.get(&work_ctx) else {
                return;
            };
            let _ = db.write(|tx| {
                let _ = tx.execute(
                    "DELETE FROM providers_resolver_cache WHERE expires_at_ms <= ?1",
                    [now_i64],
                );
                let _ = tx.execute(
                    "INSERT INTO providers_resolver_cache
                        (user, track_wire, config_hash, target_kind, target_id, match_method, expires_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(user, track_wire) DO UPDATE SET
                        config_hash = excluded.config_hash,
                        target_kind = excluded.target_kind,
                        target_id = excluded.target_id,
                        match_method = excluded.match_method,
                        expires_at_ms = excluded.expires_at_ms",
                    params![user_s, track_s, hash_s, kind, target_id, method, expires_at],
                );
                Ok(())
            });
        })
        .await;
}

/// Purge all cached resolver rows belonging to `user`.
pub(crate) fn delete_user_sync(ctx: &Ctx, user: &UserName) {
    let Ok(shared) = shared_db(ctx) else {
        return;
    };
    let Ok(db) = shared.get(ctx) else {
        return;
    };
    let user_s = user.as_str();
    let _ = db.write(|tx| {
        let _ = tx.execute(
            "DELETE FROM providers_resolver_cache WHERE user = ?1",
            [user_s],
        );
        Ok(())
    });
}
