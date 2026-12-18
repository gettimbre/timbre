//! SQLite persistence for enriched lyrics (`library_enriched_lyrics`) with
//! synced/plain distinction and negative TTL cache.

use crate::store::exec;
use std::sync::Arc;
use std::time::Duration;
use timbre_edge_config::serde;
use timbre_edge_sqlite::rusqlite::{OptionalExtension as _, params};
use timbre_edge_sqlite::{Database, json};
use timbre_kernel::Fallible;
use timbre_kernel::catalog::{LyricLine, Lyrics, WordCue};
use timbre_kernel::clock::now_unix_millis;

/// Cached lookup outcome read from `library_enriched_lyrics`.
#[derive(Clone, Debug)]
pub(crate) enum CacheHit {
    FoundSynced(Vec<Lyrics>),
    FoundPlain(Vec<Lyrics>),
    Negative,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(crate = "timbre_edge_config::serde")]
struct StoredLyrics {
    language: Option<String>,
    description: Option<String>,
    synced: bool,
    lines: Vec<StoredLine>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(crate = "timbre_edge_config::serde")]
struct StoredLine {
    start_ms: Option<u64>,
    text: String,
    #[serde(default)]
    words: Vec<StoredWord>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(crate = "timbre_edge_config::serde")]
struct StoredWord {
    start_ms: u64,
    text: String,
}

struct CacheRow {
    status: String,
    synced: bool,
    payload_json: Option<String>,
    expires_at_ms: Option<i64>,
}

/// Look up a cached enriched lyrics entry for `lookup_key`.
pub(crate) fn check_cache(db: &Database, lookup_key: &str) -> Fallible<Option<CacheHit>> {
    let now = now_unix_millis();
    let row: Option<CacheRow> = db.read(|sql| {
        sql.query_row(
            "SELECT status, synced, payload_json, expires_at_ms
             FROM library_enriched_lyrics
             WHERE lookup_key = ?1",
            [lookup_key],
            |r| {
                Ok(CacheRow {
                    status: r.get(0)?,
                    synced: r.get::<_, i64>(1)? != 0,
                    payload_json: r.get(2)?,
                    expires_at_ms: r.get(3)?,
                })
            },
        )
        .optional()
        .map_err(timbre_edge_sqlite::failures::query_error)
    })?;
    let Some(row) = row else {
        return Ok(None);
    };
    if row.expires_at_ms.is_some_and(|exp| exp <= now) {
        return Ok(None);
    }
    if row.status == "found"
        && let Some(raw) = row.payload_json
        && let Ok(stored) = json::decode::<Vec<StoredLyrics>>(&raw)
    {
        let decoded: Vec<Lyrics> = stored.into_iter().map(StoredLyrics::into_kernel).collect();
        if !decoded.is_empty() {
            return Ok(Some(if row.synced {
                CacheHit::FoundSynced(decoded)
            } else {
                CacheHit::FoundPlain(decoded)
            }));
        }
    }
    if row.status == "missing" && row.expires_at_ms.is_some_and(|exp| exp > now) {
        return Ok(Some(CacheHit::Negative));
    }
    Ok(None)
}

/// Persist a positive enriched lyrics hit. Synced lyrics are stored permanently
/// (`ttl_secs = None`); plain lyrics carry an expiry so a later pass can
/// upgrade them to synced.
pub(crate) fn save_found(
    db: &Database,
    lookup_key: &str,
    source: &str,
    synced: bool,
    lyrics: &[Lyrics],
    ttl_secs: Option<u64>,
) -> Fallible {
    let now = now_unix_millis();
    let expires = ttl_secs.and_then(|secs| {
        (secs > 0).then(|| {
            let ttl_ms = i64::try_from(secs.saturating_mul(1_000)).unwrap_or(i64::MAX);
            now.saturating_add(ttl_ms)
        })
    });
    let language = lyrics.first().and_then(|l| l.language.as_deref());
    let encoded: Vec<StoredLyrics> = lyrics.iter().map(StoredLyrics::from_kernel).collect();
    let payload_json = json::encode(&encoded)?;
    let synced_flag = i64::from(synced);
    db.write(|sql| {
        exec(
            sql,
            "INSERT INTO library_enriched_lyrics(
               lookup_key, status, synced, source, language, payload_json, updated_at_ms, expires_at_ms
             ) VALUES(?1, 'found', ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(lookup_key) DO UPDATE SET
               status = 'found',
               synced = excluded.synced,
               source = excluded.source,
               language = excluded.language,
               payload_json = excluded.payload_json,
               updated_at_ms = excluded.updated_at_ms,
               expires_at_ms = excluded.expires_at_ms",
            params![
                lookup_key,
                synced_flag,
                source,
                language,
                payload_json,
                now,
                expires
            ],
        )?;
        Ok(())
    })
}

/// Persist a negative lookup entry with `ttl_secs`. Callers must NEVER invoke
/// this when any upstream failed transiently (`429`/`5xx`/timeout).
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
            "INSERT INTO library_enriched_lyrics(
               lookup_key, status, synced, source, language, payload_json, updated_at_ms, expires_at_ms
             ) VALUES(?1, 'missing', 0, NULL, NULL, NULL, ?2, ?3)
             ON CONFLICT(lookup_key) DO UPDATE SET
               status = 'missing',
               synced = 0,
               source = NULL,
               language = NULL,
               payload_json = NULL,
               updated_at_ms = excluded.updated_at_ms,
               expires_at_ms = excluded.expires_at_ms",
            params![lookup_key, now, expires],
        )?;
        Ok(())
    })
}

impl StoredLyrics {
    fn from_kernel(lyrics: &Lyrics) -> Self {
        Self {
            language: lyrics.language.clone(),
            description: lyrics.description.clone(),
            synced: lyrics.synced,
            lines: lyrics
                .lines
                .iter()
                .map(|line| StoredLine {
                    start_ms: line
                        .start
                        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
                    text: line.text.to_string(),
                    words: line
                        .words
                        .iter()
                        .map(|w| StoredWord {
                            start_ms: u64::try_from(w.start.as_millis()).unwrap_or(u64::MAX),
                            text: w.text.to_string(),
                        })
                        .collect(),
                })
                .collect(),
        }
    }

    fn into_kernel(self) -> Lyrics {
        Lyrics {
            language: self.language,
            description: self.description,
            synced: self.synced,
            lines: self
                .lines
                .into_iter()
                .map(|line| LyricLine {
                    start: line.start_ms.map(Duration::from_millis),
                    text: Arc::from(line.text),
                    words: line
                        .words
                        .into_iter()
                        .map(|w| WordCue {
                            start: Duration::from_millis(w.start_ms),
                            text: Arc::from(w.text),
                        })
                        .collect(),
                })
                .collect(),
        }
    }
}
