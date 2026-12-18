//! SQLite persistence for cover art lookup cache, enriched originals, album/track
//! bindings, artist cover propagation, and disk cache eviction.

use crate::enrich::disk;
use crate::enrich::targets::TargetKind;
use crate::store::{all, exec, one, unsigned};
use timbre_edge_sqlite::Database;
use timbre_edge_sqlite::rusqlite::{Connection, OptionalExtension as _, params};
use timbre_kernel::Fallible;
use timbre_kernel::clock::now_unix_millis;

/// Cached lookup state from `library_art_lookup_cache`.
#[derive(Clone, Debug)]
pub(crate) enum LookupCacheHit {
    Found { hash: String },
    Negative,
}

/// Parameters for storing a newly verified enriched artwork on disk and in SQLite.
pub(crate) struct CommitEnriched<'a> {
    pub(crate) target: &'a TargetKind,
    pub(crate) lookup_key: &'a str,
    pub(crate) hash: &'a str,
    pub(crate) provider: &'a str,
    pub(crate) source_url: Option<&'a str>,
    pub(crate) file_name: &'a str,
    pub(crate) bytes_len: u64,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) max_cache_bytes: u64,
}

struct CacheRow {
    status: String,
    art_hash: Option<String>,
    expires_at_ms: Option<i64>,
    file_name: Option<String>,
}

/// Check the persistent lookup cache (`library_art_lookup_cache`).
pub(crate) fn check_lookup_cache(
    db: &Database,
    lookup_key: &str,
    bypass_negative: bool,
) -> Fallible<Option<LookupCacheHit>> {
    let now = now_unix_millis();
    let row: Option<CacheRow> = db.read(|sql| {
        sql.query_row(
            "SELECT c.status, c.art_hash, c.expires_at_ms, e.file_name
             FROM library_art_lookup_cache c
             LEFT JOIN library_enriched_art e ON e.hash = c.art_hash
             WHERE c.lookup_key = ?1",
            [lookup_key],
            |r| {
                Ok(CacheRow {
                    status: r.get(0)?,
                    art_hash: r.get(1)?,
                    expires_at_ms: r.get(2)?,
                    file_name: r.get(3)?,
                })
            },
        )
        .optional()
        .map_err(timbre_edge_sqlite::failures::query_error)
    })?;
    let Some(row) = row else {
        return Ok(None);
    };
    if row.status == "found"
        && let (Some(hash), Some(fname)) = (row.art_hash, row.file_name)
        && disk::exists_on_disk(db.path(), &fname)
    {
        return Ok(Some(LookupCacheHit::Found { hash }));
    }
    if row.status == "missing" && !bypass_negative && row.expires_at_ms.is_some_and(|exp| exp > now)
    {
        return Ok(Some(LookupCacheHit::Negative));
    }
    Ok(None)
}

/// Record a negative lookup cache entry with `ttl_secs`.
pub(crate) fn record_negative(db: &Database, lookup_key: &str, ttl_secs: u64) -> Fallible {
    if ttl_secs == 0 {
        return Ok(());
    }
    let now = now_unix_millis();
    let ttl_ms = i64::try_from(ttl_secs.saturating_mul(1_000)).unwrap_or(i64::MAX);
    let expires = now.saturating_add(ttl_ms);
    db.write(|sql| {
        exec(
            sql,
            "INSERT INTO library_art_lookup_cache(lookup_key, status, art_hash, provider, source_url, updated_at_ms, expires_at_ms)
             VALUES(?1, 'missing', NULL, NULL, NULL, ?2, ?3)
             ON CONFLICT(lookup_key) DO UPDATE SET
               status = 'missing',
               art_hash = NULL,
               provider = NULL,
               source_url = NULL,
               updated_at_ms = excluded.updated_at_ms,
               expires_at_ms = excluded.expires_at_ms",
            params![lookup_key, now, expires],
        )?;
        Ok(())
    })
}

/// Persist verified enriched art metadata, bind it to the target album or track
/// without overwriting Priority 1 embedded/sidecar art, update artist covers,
/// bump `change_seq`, and enforce the disk cache cap.
pub(crate) fn commit_enriched(db: &Database, item: &CommitEnriched<'_>) -> Fallible<String> {
    let now = now_unix_millis();
    let bytes_i64 = i64::try_from(item.bytes_len).unwrap_or(i64::MAX);
    let (cover_art, evicted) = db.write(|sql| {
        exec(
            sql,
            "INSERT OR IGNORE INTO library_art(hash, mime) VALUES(?1, 'image/jpeg')",
            [item.hash],
        )?;
        exec(
            sql,
            "INSERT INTO library_enriched_art(hash, provider, file_name, bytes, width, height, created_at_ms)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(hash) DO UPDATE SET
               file_name = excluded.file_name,
               bytes = excluded.bytes,
               width = excluded.width,
               height = excluded.height,
               created_at_ms = excluded.created_at_ms",
            params![
                item.hash,
                item.provider,
                item.file_name,
                bytes_i64,
                i64::from(item.width),
                i64::from(item.height),
                now
            ],
        )?;
        exec(
            sql,
            "INSERT INTO library_art_lookup_cache(lookup_key, status, art_hash, provider, source_url, updated_at_ms, expires_at_ms)
             VALUES(?1, 'found', ?2, ?3, ?4, ?5, NULL)
             ON CONFLICT(lookup_key) DO UPDATE SET
               status = 'found',
               art_hash = excluded.art_hash,
               provider = excluded.provider,
               source_url = excluded.source_url,
               updated_at_ms = excluded.updated_at_ms,
               expires_at_ms = NULL",
            params![item.lookup_key, item.hash, item.provider, item.source_url, now],
        )?;
        let cover_art = bind_target(sql, item.target, item.hash, item.lookup_key, now)?;
        let evicted = evict_if_over_cap(sql, item.hash, item.max_cache_bytes)?;
        Ok((cover_art, evicted))
    })?;
    for file_name in evicted {
        disk::remove_file(db.path(), &file_name);
    }
    Ok(cover_art)
}

/// Bind an already-cached enriched artwork `hash` to `target`.
pub(crate) fn bind_cached(
    db: &Database,
    target: &TargetKind,
    hash: &str,
    lookup_key: &str,
) -> Fallible<String> {
    let now = now_unix_millis();
    db.write(|sql| bind_target(sql, target, hash, lookup_key, now))
}

fn bind_target(
    sql: &Connection,
    target: &TargetKind,
    hash: &str,
    lookup_key: &str,
    now: i64,
) -> Fallible<String> {
    match *target {
        TargetKind::Album { album_id } => {
            exec(
                sql,
                "INSERT INTO library_album_enriched_art(album_id, hash, lookup_key, updated_at_ms)
                 VALUES(?1, ?2, ?3, ?4)
                 ON CONFLICT(album_id) DO UPDATE SET
                   hash = excluded.hash,
                   lookup_key = excluded.lookup_key,
                   updated_at_ms = excluded.updated_at_ms",
                params![album_id, hash, lookup_key, now],
            )?;
            let art_id = format!("al-{album_id}-{hash}");
            // Priority 1 embedded or sidecar art on the album is never replaced.
            let current: Option<String> = sql
                .query_row(
                    "SELECT cover_art FROM library_albums WHERE id = ?1",
                    [album_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(timbre_edge_sqlite::failures::query_error)?
                .flatten();
            if let Some(existing) = current.filter(|c| !c.is_empty()) {
                return Ok(existing);
            }
            let album_seq = crate::sync::next_seq(sql)?;
            exec(
                sql,
                "UPDATE library_albums SET cover_art = ?2, change_seq = ?3 WHERE id = ?1",
                params![album_id, art_id, album_seq],
            )?;
            let tracks: Vec<i64> = all(
                sql,
                "SELECT id FROM library_tracks WHERE album_id = ?1 AND (cover_art IS NULL OR cover_art = '')",
                [album_id],
                |r| r.get(0),
            )?;
            for track_id in tracks {
                let seq = crate::sync::next_seq(sql)?;
                exec(
                    sql,
                    "UPDATE library_tracks SET cover_art = ?2, change_seq = ?3 WHERE id = ?1",
                    params![track_id, art_id, seq],
                )?;
            }
            propagate_artist_cover_for_album(sql, album_id, &art_id)?;
            Ok(art_id)
        }
        TargetKind::Track { track_id } => {
            exec(
                sql,
                "INSERT INTO library_track_enriched_art(track_id, hash, lookup_key, updated_at_ms)
                 VALUES(?1, ?2, ?3, ?4)
                 ON CONFLICT(track_id) DO UPDATE SET
                   hash = excluded.hash,
                   lookup_key = excluded.lookup_key,
                   updated_at_ms = excluded.updated_at_ms",
                params![track_id, hash, lookup_key, now],
            )?;
            let art_id = format!("tr-{track_id}-{hash}");
            let current: Option<String> = sql
                .query_row(
                    "SELECT cover_art FROM library_tracks WHERE id = ?1",
                    [track_id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(timbre_edge_sqlite::failures::query_error)?
                .flatten();
            if let Some(existing) = current.filter(|c| !c.is_empty()) {
                return Ok(existing);
            }
            let seq = crate::sync::next_seq(sql)?;
            exec(
                sql,
                "UPDATE library_tracks SET cover_art = ?2, change_seq = ?3 WHERE id = ?1",
                params![track_id, art_id, seq],
            )?;
            Ok(art_id)
        }
    }
}

/// Return the preserved enriched cover id (`al-<album>-<hash>`) if one exists.
pub(crate) fn album_enriched_cover(sql: &Connection, album_id: i64) -> Fallible<Option<String>> {
    sql.query_row(
        "SELECT hash FROM library_album_enriched_art WHERE album_id = ?1",
        [album_id],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(timbre_edge_sqlite::failures::query_error)
    .map(|hash| hash.map(|h| format!("al-{album_id}-{h}")))
}

/// Return the preserved enriched cover id (`tr-<track>-<hash>`) if one exists.
pub(crate) fn track_enriched_cover(sql: &Connection, track_id: i64) -> Fallible<Option<String>> {
    sql.query_row(
        "SELECT hash FROM library_track_enriched_art WHERE track_id = ?1",
        [track_id],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(timbre_edge_sqlite::failures::query_error)
    .map(|hash| hash.map(|h| format!("tr-{track_id}-{h}")))
}

/// Set `library_artists.cover_art` for artists credited on `album_id` that do
/// not yet have a cover, bumping `change_seq` so delta sync delivers it.
pub(crate) fn propagate_artist_cover_for_album(
    sql: &Connection,
    album_id: i64,
    art_id: &str,
) -> Fallible {
    let artist_ids: Vec<i64> = all(
        sql,
        "SELECT DISTINCT a.id
         FROM library_artists a
         JOIN library_credits c ON c.artist_id = a.id
         WHERE c.album_id = ?1 AND (a.cover_art IS NULL OR a.cover_art = '')",
        [album_id],
        |r| r.get(0),
    )?;
    for artist_id in artist_ids {
        let seq = crate::sync::next_seq(sql)?;
        exec(
            sql,
            "UPDATE library_artists SET cover_art = ?2, change_seq = ?3 WHERE id = ?1",
            params![artist_id, art_id, seq],
        )?;
    }
    Ok(())
}

fn evict_if_over_cap(sql: &Connection, keep_hash: &str, cap_bytes: u64) -> Fallible<Vec<String>> {
    if cap_bytes == 0 {
        return Ok(Vec::new());
    }
    let total: u64 = one(
        sql,
        "SELECT COALESCE(SUM(bytes), 0) FROM library_enriched_art",
        [],
        |r| unsigned(r, 0),
    )?;
    if total <= cap_bytes {
        return Ok(Vec::new());
    }
    let candidates: Vec<(String, String, u64)> = all(
        sql,
        "SELECT hash, file_name, bytes FROM library_enriched_art
         WHERE hash != ?1
           AND NOT EXISTS(SELECT 1 FROM library_album_enriched_art WHERE hash = library_enriched_art.hash)
           AND NOT EXISTS(SELECT 1 FROM library_track_enriched_art WHERE hash = library_enriched_art.hash)
         ORDER BY created_at_ms ASC",
        [keep_hash],
        |r| Ok((r.get(0)?, r.get(1)?, unsigned(r, 2)?)),
    )?;
    let mut remaining = total;
    let mut removed = Vec::new();
    for (hash, file_name, bytes) in candidates {
        if remaining <= cap_bytes {
            break;
        }
        exec(
            sql,
            "DELETE FROM library_enriched_art WHERE hash = ?1",
            [&hash],
        )?;
        remaining = remaining.saturating_sub(bytes);
        removed.push(file_name);
    }
    Ok(removed)
}
