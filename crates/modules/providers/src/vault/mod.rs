//! Encrypted SQLite credential vault (`providers_account` / `providers_secret`).
//!
//! Security invariants:
//! - Every linked account receives a fresh host-generated random 128-bit hex
//!   `account_id` at `save_link` time so re-linking or unlinking can never be
//!   raced or resurrected by a stale plugin `CREDENTIALS_UPDATED` notice.
//! - Ciphertexts are authenticated with domain-separated, length-prefixed AAD
//!   binding `(kind, owner, provider, account_id, version)`.
//! - `cas_update_credential` updates only an existing `(provider, account_id)`
//!   row with a strictly increasing generation.

mod aad;
mod keyfile;
mod plugin_meta;
mod settings;

pub(crate) use plugin_meta::CachedPluginMeta;
pub(crate) use settings::StoredSettings;

use crate::accounts::AccountSummary;
use crate::config::shared_db;
use crate::failures::ProvidersFailure;
use crate::log_events;
use aad::{SecretKind, build_aad};
use keyfile::KeyStore;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use timbre_edge_crypto::{Digest, hmac_sha256, open, random_bytes, seal};
use timbre_edge_plugin::PluginAccount;
use timbre_edge_sqlite::rusqlite::{OptionalExtension as _, params};
use timbre_kernel::entity::ProviderId;
use timbre_kernel::identity::UserName;
use timbre_kernel::{Ctx, Fallible, Secret, log};

/// Encrypted credential store backed by `providers_account` and `providers.key`.
#[derive(Default)]
pub(crate) struct Vault {
    keys: KeyStore,
}

impl Vault {
    /// Key for account-scoped artwork ids. It is derived from the vault key
    /// so ids survive restarts; `None` until the key has been loaded, which
    /// any request on a linked account has done.
    pub(crate) fn art_secret(&self) -> Option<Digest> {
        let key = self.keys.loaded()?;
        Some(hmac_sha256(
            key.to_hex().expose().as_bytes(),
            b"timbre.providers.art.v1",
        ))
    }

    /// Inspect the key file and load linked account summaries into memory at
    /// startup. Never crashes boot when `providers.key` is lost: instead logs
    /// `providers.vault_key_lost` and returns an empty list so all accounts
    /// report `relink_required` until the key is restored or accounts unlinked.
    pub(crate) fn load_boot_summaries(
        &self,
        ctx: &Ctx,
        key_path: &Path,
    ) -> Fallible<Vec<(UserName, ProviderId, AccountSummary)>> {
        let shared = shared_db(ctx)?;
        let db = shared.get(ctx)?;
        let has_rows = db.read(|sql| {
            let accounts: bool = sql
                .query_row("SELECT EXISTS(SELECT 1 FROM providers_account)", [], |r| {
                    r.get(0)
                })
                .map_err(|e| sql_err(&e))?;
            if accounts {
                return Ok(true);
            }
            let secrets: bool = sql
                .query_row("SELECT EXISTS(SELECT 1 FROM providers_secret)", [], |r| {
                    r.get(0)
                })
                .map_err(|e| sql_err(&e))?;
            Ok(secrets)
        })?;
        if !self.keys.probe_on_boot(ctx, key_path, has_rows) {
            return Ok(Vec::new());
        }
        if !has_rows {
            return Ok(Vec::new());
        }
        db.read(|sql| {
            let mut stmt = sql
                .prepare("SELECT user, provider, display FROM providers_account")
                .map_err(|e| sql_err(&e))?;
            let rows = stmt
                .query_map([], |row| {
                    let user: String = row.get(0)?;
                    let provider: String = row.get(1)?;
                    let display: Option<String> = row.get(2)?;
                    Ok((user, provider, display))
                })
                .map_err(|e| sql_err(&e))?;
            let mut out = Vec::new();
            for row in rows {
                let (user_raw, prov_raw, display) = row.map_err(|e| sql_err(&e))?;
                if let (Some(user), Ok(provider)) = (
                    UserName::parse_canonical(&user_raw),
                    ProviderId::parse(&prov_raw),
                ) {
                    out.push((user, provider, AccountSummary { display }));
                }
            }
            Ok(out)
        })
    }

    /// Seal and store a newly linked account for `(user, provider)`, minting a
    /// fresh host-generated random `account_id` at `version = 1`.
    pub(crate) fn save_link(
        &self,
        ctx: &Ctx,
        key_path: &Path,
        user: &UserName,
        provider: &ProviderId,
        display: Option<&str>,
        credential: &Secret<String>,
    ) -> Fallible {
        let shared = shared_db(ctx)?;
        let db = shared.get(ctx)?;
        let has_rows = db.read(|sql| {
            let exists: bool = sql
                .query_row("SELECT EXISTS(SELECT 1 FROM providers_account)", [], |r| {
                    r.get(0)
                })
                .map_err(|e| sql_err(&e))?;
            Ok(exists)
        })?;
        let key = self.keys.get_or_create(ctx, key_path, has_rows)?;
        let account_id = random_account_id()?;
        let version: u64 = 1;
        let aad = build_aad(
            SecretKind::User,
            user.as_str(),
            provider.as_str(),
            &account_id,
            version,
        );
        let blob = seal(&key, &aad, credential.expose().as_bytes())?;
        let now = now_ms();
        let ver_i64 = i64::try_from(version).unwrap_or(1);

        db.write(|tx| {
            tx.execute(
                "INSERT INTO providers_account (user, provider, account_id, display, version, credential_blob, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(user, provider) DO UPDATE SET
                    account_id = excluded.account_id,
                    display = excluded.display,
                    version = excluded.version,
                    credential_blob = excluded.credential_blob,
                    updated_at_ms = excluded.updated_at_ms",
                params![
                    user.as_str(),
                    provider.as_str(),
                    account_id,
                    display,
                    ver_i64,
                    blob,
                    now
                ],
            )
            .map_err(|e| sql_err(&e))?;
            Ok(())
        })
    }

    /// Decrypt `(user, provider)`'s stored credential for an outgoing plugin RPC.
    ///
    /// Returns `Ok(None)` when the user has not linked this provider. Returns
    /// `providers.relink_required` (`409`) if the stored blob fails AEAD
    /// authentication or `providers.vault_unavailable` if the key is missing.
    pub(crate) fn load_credential(
        &self,
        ctx: &Ctx,
        key_path: &Path,
        user: &UserName,
        provider: &ProviderId,
    ) -> Fallible<Option<PluginAccount>> {
        let shared = shared_db(ctx)?;
        let db = shared.get(ctx)?;
        let row: Option<(String, i64, Vec<u8>)> = db.read(|sql| {
            sql.query_row(
                "SELECT account_id, version, credential_blob FROM providers_account WHERE user = ?1 AND provider = ?2",
                params![user.as_str(), provider.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(|e| sql_err(&e))
        })?;
        let Some((account_id, ver_i64, blob)) = row else {
            return Ok(None);
        };
        let Ok(version) = u64::try_from(ver_i64) else {
            return Err(ProvidersFailure::RelinkRequired(provider.as_str().to_owned()).boxed());
        };
        let key = self.keys.get_for_read(ctx, key_path)?;
        let aad = build_aad(
            SecretKind::User,
            user.as_str(),
            provider.as_str(),
            &account_id,
            version,
        );
        let plain = open(&key, &aad, &blob)
            .map_err(|_| ProvidersFailure::RelinkRequired(provider.as_str().to_owned()).boxed())?;
        let text = std::str::from_utf8(plain.expose())
            .map_err(|_| ProvidersFailure::RelinkRequired(provider.as_str().to_owned()).boxed())?;
        Ok(Some(PluginAccount {
            account: account_id,
            generation: version,
            credential: Secret::new(text.to_owned()),
        }))
    }

    /// Host-bound compare-and-swap persistence for plugin-initiated
    /// `CREDENTIALS_UPDATED` frames.
    ///
    /// Looks up the owning user strictly by `(provider, account_id)` from
    /// SQLite (never trusting a plugin-supplied username), refuses to resurrect
    /// an unlinked row, and requires `generation > current_version`.
    pub(crate) fn cas_update_credential(
        &self,
        ctx: &Ctx,
        key_path: &Path,
        provider: &ProviderId,
        account_id: &str,
        generation: u64,
        credential: &Secret<String>,
    ) -> Fallible<bool> {
        let shared = shared_db(ctx)?;
        let db = shared.get(ctx)?;
        let existing: Option<(String, i64)> = db.read(|sql| {
            sql.query_row(
                "SELECT user, version FROM providers_account WHERE provider = ?1 AND account_id = ?2",
                params![provider.as_str(), account_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| sql_err(&e))
        })?;
        let Some((owner, current_i64)) = existing else {
            log!(
                ctx,
                debug,
                log_events::CREDENTIALS_UPDATE_IGNORED,
                provider = provider.as_str(),
                reason = "unlinked"
            );
            return Ok(false);
        };
        let Ok(current) = u64::try_from(current_i64) else {
            return Ok(false);
        };
        if generation <= current {
            log!(
                ctx,
                debug,
                log_events::CREDENTIALS_UPDATE_IGNORED,
                provider = provider.as_str(),
                reason = "stale_generation"
            );
            return Ok(false);
        }
        let Ok(new_ver_i64) = i64::try_from(generation) else {
            return Ok(false);
        };
        let key = self.keys.get_for_read(ctx, key_path)?;
        let aad = build_aad(
            SecretKind::User,
            &owner,
            provider.as_str(),
            account_id,
            generation,
        );
        let blob = seal(&key, &aad, credential.expose().as_bytes())?;
        let now = now_ms();

        let updated = db.write(|tx| {
            let changed = tx
                .execute(
                    "UPDATE providers_account
                     SET version = ?1, credential_blob = ?2, updated_at_ms = ?3
                     WHERE provider = ?4 AND account_id = ?5 AND version = ?6",
                    params![
                        new_ver_i64,
                        blob,
                        now,
                        provider.as_str(),
                        account_id,
                        current_i64
                    ],
                )
                .map_err(|e| sql_err(&e))?;
            Ok(changed > 0)
        })?;
        if updated {
            log!(
                ctx,
                info,
                log_events::CREDENTIALS_UPDATED,
                provider = provider.as_str(),
                generation = generation
            );
        } else {
            log!(
                ctx,
                debug,
                log_events::CREDENTIALS_UPDATE_IGNORED,
                provider = provider.as_str(),
                reason = "cas_lost"
            );
        }
        Ok(updated)
    }

    /// Delete `(user, provider)`'s encrypted credential row in one committed
    /// transaction. Returns `true` if a row was removed.
    pub(crate) fn unlink(ctx: &Ctx, user: &UserName, provider: &ProviderId) -> Fallible<bool> {
        let shared = shared_db(ctx)?;
        let db = shared.get(ctx)?;
        db.write(|tx| {
            let changed = tx
                .execute(
                    "DELETE FROM providers_account WHERE user = ?1 AND provider = ?2",
                    params![user.as_str(), provider.as_str()],
                )
                .map_err(|e| sql_err(&e))?;
            Ok(changed > 0)
        })
    }

    /// Delete every encrypted provider account owned by `user` (`UserRemoved`).
    pub(crate) fn purge_user(ctx: &Ctx, user: &UserName) -> Fallible<usize> {
        let shared = shared_db(ctx)?;
        let db = shared.get(ctx)?;
        db.write(|tx| {
            tx.execute(
                "DELETE FROM providers_account WHERE user = ?1",
                params![user.as_str()],
            )
            .map_err(|e| sql_err(&e))
        })
    }

    #[cfg(test)]
    pub(crate) fn clear_key_for_test(&self) {
        self.keys.clear_for_test();
    }
}

fn random_account_id() -> Fallible<String> {
    let bytes: [u8; 16] = random_bytes()?;
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

fn now_ms() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    i64::try_from(millis).unwrap_or(i64::MAX)
}

fn sql_err(err: &timbre_edge_sqlite::rusqlite::Error) -> Box<dyn timbre_kernel::Failure> {
    ProvidersFailure::Internal(format!("sqlite error: {err}")).boxed()
}
