//! Persisted non-secret plugin descriptor cache (`providers_plugin_meta`).
//!
//! Remembers each plugin binary's `display_name` and `plugin_version` keyed by
//! `(provider, sha256)` after its first `HELLO` handshake so disabled or
//! restarting plugins report their real version across server restarts.

use super::{Vault, now_ms, sql_err};
use crate::config::shared_db;
use std::collections::BTreeMap;
use timbre_edge_sqlite::rusqlite::params;
use timbre_kernel::entity::ProviderId;
use timbre_kernel::{Ctx, Fallible};

/// Non-secret metadata captured from a plugin's last validated `HELLO`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CachedPluginMeta {
    pub(crate) sha256: String,
    pub(crate) display_name: String,
    pub(crate) version: String,
}

impl Vault {
    /// Load every cached `(provider -> metadata)` entry at startup.
    pub(crate) fn load_plugin_meta(ctx: &Ctx) -> Fallible<BTreeMap<ProviderId, CachedPluginMeta>> {
        let shared = shared_db(ctx)?;
        let db = shared.get(ctx)?;
        let rows = db.read(|sql| {
            let mut stmt = sql
                .prepare(
                    "SELECT provider, sha256, display_name, plugin_version FROM providers_plugin_meta",
                )
                .map_err(|e| sql_err(&e))?;
            stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .map_err(|e| sql_err(&e))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| sql_err(&e))
        })?;
        let mut out = BTreeMap::new();
        for (raw, sha256, display_name, version) in rows {
            if let Ok(provider) = ProviderId::parse(&raw)
                && !display_name.is_empty()
                && !version.is_empty()
            {
                out.insert(
                    provider,
                    CachedPluginMeta {
                        sha256,
                        display_name,
                        version,
                    },
                );
            }
        }
        Ok(out)
    }

    /// Upsert one plugin's validated `HELLO` identity for its pinned binary digest.
    pub(crate) fn save_plugin_meta(
        ctx: &Ctx,
        provider: &ProviderId,
        sha256: &str,
        display_name: &str,
        version: &str,
    ) -> Fallible {
        let shared = shared_db(ctx)?;
        let db = shared.get(ctx)?;
        let now = now_ms();
        db.write(|tx| {
            tx.execute(
                "INSERT INTO providers_plugin_meta (provider, sha256, display_name, plugin_version, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(provider) DO UPDATE SET
                    sha256 = excluded.sha256,
                    display_name = excluded.display_name,
                    plugin_version = excluded.plugin_version,
                    updated_at_ms = excluded.updated_at_ms",
                params![provider.as_str(), sha256, display_name, version, now],
            )
            .map_err(|e| sql_err(&e))?;
            Ok(())
        })
    }
}
