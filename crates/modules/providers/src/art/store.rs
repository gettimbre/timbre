//! Ephemeral 4k in-memory artwork mapping LRU and persistent
//! `providers_remote_art` SQLite storage.

use crate::config::shared_db;
use crate::failures::ProvidersFailure;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};
use timbre_edge_image::remote_art_hash;
use timbre_edge_sqlite::rusqlite::{OptionalExtension as _, params};
use timbre_kernel::entity::{ArtHash, ArtId, ProviderId, SnapshotScope};
use timbre_kernel::providers::ProviderItem;
use timbre_kernel::{Ctx, Fallible, Secret};

/// Maximum entries held in the in-memory ephemeral search artwork LRU.
const EPHEMERAL_LRU_CAP: usize = 4_096;

#[derive(Clone)]
pub(crate) struct ArtMapping {
    pub(crate) provider: ProviderId,
    pub(crate) art_key: String,
    pub(crate) art_url: Option<Secret<String>>,
    pub(crate) url_expires_at_ms: Option<u64>,
}

struct EphemeralInner {
    map: HashMap<ArtHash, (u64, ArtMapping)>,
    order: BTreeMap<u64, ArtHash>,
    next_tick: u64,
}

pub(crate) struct ArtMappings {
    ephemeral: Mutex<EphemeralInner>,
}

impl Default for ArtMappings {
    fn default() -> Self {
        Self {
            ephemeral: Mutex::new(EphemeralInner {
                map: HashMap::new(),
                order: BTreeMap::new(),
                next_tick: 1,
            }),
        }
    }
}

impl ArtMappings {
    pub(crate) fn put_ephemeral(&self, hash: ArtHash, mapping: ArtMapping) {
        let mut inner = self
            .ephemeral
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((old_tick, _)) = inner.map.remove(&hash) {
            inner.order.remove(&old_tick);
        }
        let tick = inner.next_tick;
        inner.next_tick = inner.next_tick.saturating_add(1);
        inner.order.insert(tick, hash.clone());
        inner.map.insert(hash, (tick, mapping));
        while inner.map.len() > EPHEMERAL_LRU_CAP {
            let Some((&oldest_tick, _)) = inner.order.iter().next() else {
                break;
            };
            if let Some(oldest_hash) = inner.order.remove(&oldest_tick) {
                inner.map.remove(&oldest_hash);
            }
        }
    }

    pub(crate) fn get_ephemeral(&self, hash: &ArtHash) -> Option<ArtMapping> {
        let mut inner = self
            .ephemeral
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (old_tick, mapping) = inner.map.get(hash).cloned()?;
        let new_tick = inner.next_tick;
        inner.next_tick = inner.next_tick.saturating_add(1);
        inner.order.remove(&old_tick);
        inner.order.insert(new_tick, hash.clone());
        if let Some((tick, _)) = inner.map.get_mut(hash) {
            *tick = new_tick;
        }
        Some(mapping)
    }

    /// Persist `(hash, provider, art_key, art_url)` into `providers_remote_art`.
    pub(crate) fn persist_mapping(ctx: &Ctx, item: &ProviderItem) -> Fallible {
        let Some(provider) = item.entity_ref.source.provider() else {
            return Ok(());
        };
        let Some(art_key) = item.art_key.as_deref() else {
            return Ok(());
        };
        // The stamped id already carries the key and user of account-scoped art;
        // without it only public art can be hashed here.
        let stamped = item
            .snapshot
            .art_id
            .as_deref()
            .and_then(|id| ArtId::parse(id).ok())
            .and_then(|id| match id {
                ArtId::Remote(hash) => Some(hash),
                ArtId::Local(_) => None,
            });
        let hash = match (stamped, item.scope) {
            (Some(hash), _) => hash,
            (None, SnapshotScope::Public) => remote_art_hash(provider, art_key),
            (None, SnapshotScope::Account) => return Ok(()),
        };
        let url = item.art_url.as_ref().map(|s| s.expose().as_str());
        let exp = item
            .art_url_expires_at_ms
            .and_then(|v| i64::try_from(v).ok());
        let now = now_ms_i64();
        let shared = shared_db(ctx)?;
        let db = shared.get(ctx)?;
        db.write(|tx| {
            tx.execute(
                "INSERT INTO providers_remote_art (hash, provider, art_key, art_url, url_expires_at_ms, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(hash) DO UPDATE SET
                    art_url = COALESCE(excluded.art_url, providers_remote_art.art_url),
                    url_expires_at_ms = COALESCE(excluded.url_expires_at_ms, providers_remote_art.url_expires_at_ms),
                    updated_at_ms = excluded.updated_at_ms",
                params![hash.as_str(), provider.as_str(), art_key, url, exp, now],
            )
            .map_err(|e| sql_err(&e))?;
            Ok(())
        })
    }

    /// Look up `(provider, art_key)` in ephemeral LRU first, then SQLite.
    pub(crate) async fn resolve(&self, ctx: &Ctx, hash: &ArtHash) -> Fallible<ArtMapping> {
        if let Some(m) = self.get_ephemeral(hash) {
            return Ok(m);
        }
        let work_ctx = ctx.clone();
        let hash_str = hash.as_str().to_owned();
        let found = ctx
            .blocking(move || {
                let shared = shared_db(&work_ctx)?;
                let db = shared.get(&work_ctx)?;
                db.read(|sql| {
                    sql.query_row(
                        "SELECT provider, art_key, art_url, url_expires_at_ms
                         FROM providers_remote_art WHERE hash = ?1",
                        [&hash_str],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, Option<String>>(2)?,
                                r.get::<_, Option<i64>>(3)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(|e| sql_err(&e))
                })
            })
            .await??;
        let Some((prov_raw, art_key, art_url, exp_i64)) = found else {
            return Err(ProvidersFailure::NotFound("Artwork was not found.").boxed());
        };
        let provider = ProviderId::parse(&prov_raw)
            .map_err(|_| ProvidersFailure::NotFound("Artwork was not found.").boxed())?;
        Ok(ArtMapping {
            provider,
            art_key,
            art_url: art_url.map(Secret::new),
            url_expires_at_ms: exp_i64.and_then(|v| u64::try_from(v).ok()),
        })
    }
}

pub(crate) fn now_ms_u64() -> u64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    u64::try_from(millis).unwrap_or(u64::MAX)
}

fn now_ms_i64() -> i64 {
    i64::try_from(now_ms_u64()).unwrap_or(i64::MAX)
}

fn sql_err(err: &timbre_edge_sqlite::rusqlite::Error) -> Box<dyn timbre_kernel::Failure> {
    ProvidersFailure::Internal(format!("sqlite error: {err}")).boxed()
}
