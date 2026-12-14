//! Atomic loading, creation, and graceful lost-key degradation for the
//! provider vault AEAD key (`providers.key`).
//!
//! New key files are written and flushed into a sibling temporary file created
//! with `create_new(true)` and Unix mode `0o600`, then published atomically via
//! `hard_link`. If `providers.key` is missing or unreadable while encrypted rows
//! already exist in SQLite, the vault enters a degraded relink-required state
//! with one loud error log instead of crashing boot or overwriting the path.

use crate::failures::ProvidersFailure;
use crate::log_events;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use timbre_edge_crypto::{AeadKey, ZeroizingBytes, random_bytes};
use timbre_kernel::{Ctx, Fallible, log};

const MAX_KEY_FILE_BYTES: u64 = 1024;
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
enum KeyState {
    Unloaded,
    Ready(AeadKey),
    Degraded,
}

/// Process-local lazy holder for the provider vault AEAD key.
pub(crate) struct KeyStore {
    state: Mutex<KeyState>,
    warned_lost: AtomicBool,
    warned_permissive: AtomicBool,
}

impl Default for KeyStore {
    fn default() -> Self {
        Self {
            state: Mutex::new(KeyState::Unloaded),
            warned_lost: AtomicBool::new(false),
            warned_permissive: AtomicBool::new(false),
        }
    }
}

impl KeyStore {
    /// Probe the key file at boot without crashing if it is missing or corrupt.
    ///
    /// Returns `true` when existing encrypted rows can be decrypted (either the
    /// key loaded cleanly or no rows exist yet); returns `false` when the vault
    /// entered degraded mode (`providers.vault_key_lost`).
    pub(crate) fn probe_on_boot(&self, ctx: &Ctx, path: &Path, has_existing_rows: bool) -> bool {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match std::fs::symlink_metadata(path) {
            Ok(meta) => match read_existing_key(ctx, path, &meta, &self.warned_permissive) {
                Ok(key) => {
                    *guard = KeyState::Ready(key);
                    true
                }
                Err(err) => {
                    *guard = KeyState::Degraded;
                    self.log_lost_once(ctx, path, err.public_message());
                    false
                }
            },
            Err(err) if err.kind() == ErrorKind::NotFound => {
                if has_existing_rows {
                    *guard = KeyState::Degraded;
                    self.log_lost_once(
                        ctx,
                        path,
                        "key file missing while encrypted provider accounts exist",
                    );
                    false
                } else {
                    *guard = KeyState::Unloaded;
                    true
                }
            }
            Err(err) => {
                *guard = KeyState::Degraded;
                self.log_lost_once(ctx, path, &err.to_string());
                false
            }
        }
    }

    /// Return the active AEAD key for reading an existing encrypted row.
    pub(crate) fn get_for_read(&self, ctx: &Ctx, path: &Path) -> Fallible<AeadKey> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match &*guard {
            KeyState::Ready(key) => return Ok(key.clone()),
            KeyState::Degraded => return Err(key_unavailable()),
            KeyState::Unloaded => {}
        }
        let loaded = std::fs::symlink_metadata(path)
            .map_err(|err| err.to_string())
            .and_then(|meta| {
                read_existing_key(ctx, path, &meta, &self.warned_permissive)
                    .map_err(|err| err.public_message().to_owned())
            });
        match loaded {
            Ok(key) => {
                *guard = KeyState::Ready(key.clone());
                Ok(key)
            }
            Err(reason) => {
                *guard = KeyState::Degraded;
                self.log_lost_once(ctx, path, &reason);
                Err(key_unavailable())
            }
        }
    }

    /// Return the active AEAD key for sealing a new credential, atomically
    /// creating `path` (`0o600` + `hard_link`) only when no encrypted rows
    /// already exist (`has_existing_rows == false`).
    pub(crate) fn get_or_create(
        &self,
        ctx: &Ctx,
        path: &Path,
        has_existing_rows: bool,
    ) -> Fallible<AeadKey> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match &*guard {
            KeyState::Ready(key) => return Ok(key.clone()),
            KeyState::Degraded if has_existing_rows => return Err(key_unavailable()),
            KeyState::Degraded | KeyState::Unloaded => {}
        }
        check_parent_dir_mode(ctx, path, &self.warned_permissive);
        let key = match std::fs::symlink_metadata(path) {
            Ok(meta) => read_existing_key(ctx, path, &meta, &self.warned_permissive)?,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                if has_existing_rows {
                    *guard = KeyState::Degraded;
                    self.log_lost_once(ctx, path, "key file missing while accounts exist");
                    return Err(key_unavailable());
                }
                create_or_read_race(ctx, path, &self.warned_permissive)?
            }
            Err(err) => return Err(vault_io(path, &err)),
        };
        *guard = KeyState::Ready(key.clone());
        Ok(key)
    }

    /// The key if it is already loaded, without touching the disk.
    pub(crate) fn loaded(&self) -> Option<AeadKey> {
        match &*self.state.lock().unwrap_or_else(PoisonError::into_inner) {
            KeyState::Ready(key) => Some(key.clone()),
            KeyState::Unloaded | KeyState::Degraded => None,
        }
    }

    /// Reset in-memory cached state (used in tests simulating missing/rotated key).
    #[cfg(test)]
    pub(crate) fn clear_for_test(&self) {
        *self.state.lock().unwrap_or_else(PoisonError::into_inner) = KeyState::Unloaded;
    }

    fn log_lost_once(&self, ctx: &Ctx, path: &Path, reason: &str) {
        if !self.warned_lost.swap(true, Ordering::Relaxed) {
            log!(
                ctx,
                error,
                log_events::VAULT_KEY_LOST,
                path = path.display().to_string(),
                reason = reason
            );
        }
    }
}

fn create_or_read_race(
    ctx: &Ctx,
    path: &Path,
    warned_permissive: &AtomicBool,
) -> Fallible<AeadKey> {
    prepare_parent_dir(path)?;
    let key = AeadKey::generate()?;
    let tmp = sibling_temp(path, "key-tmp")?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp).map_err(|err| vault_io(&tmp, &err))?;
    let hex = key.to_hex();
    let write_res = file
        .write_all(hex.expose().as_bytes())
        .and_then(|()| file.write_all(b"\n"))
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(vault_io(&tmp, &err));
    }

    let link_res = std::fs::hard_link(&tmp, path);
    let _ = std::fs::remove_file(&tmp);
    match link_res {
        Ok(()) => {
            log!(
                ctx,
                info,
                log_events::VAULT_KEY_CREATED,
                path = path.display().to_string()
            );
            Ok(key)
        }
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {
            let meta = std::fs::symlink_metadata(path).map_err(|e| vault_io(path, &e))?;
            read_existing_key(ctx, path, &meta, warned_permissive)
        }
        Err(err) => Err(vault_io(path, &err)),
    }
}

fn read_existing_key(
    ctx: &Ctx,
    path: &Path,
    meta: &std::fs::Metadata,
    warned_permissive: &AtomicBool,
) -> Fallible<AeadKey> {
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(
            ProvidersFailure::VaultUnavailable("vault key path is not a regular file").boxed(),
        );
    }
    let file = open_regular_nofollow(path)?;
    let opened_meta = file.metadata().map_err(|err| vault_io(path, &err))?;
    if !opened_meta.file_type().is_file()
        || is_windows_reparse_point(&opened_meta)
        || !same_inode(meta, &opened_meta)
    {
        return Err(
            ProvidersFailure::VaultUnavailable("vault key file failed identity check").boxed(),
        );
    }
    check_unix_mode(ctx, path, &opened_meta, warned_permissive);

    let mut raw = Vec::new();
    let read_res = file.take(MAX_KEY_FILE_BYTES + 1).read_to_end(&mut raw);
    let raw = ZeroizingBytes::new(raw);
    read_res.map_err(|err| vault_io(path, &err))?;
    if u64::try_from(raw.expose().len()).unwrap_or(u64::MAX) > MAX_KEY_FILE_BYTES {
        return Err(ProvidersFailure::VaultUnavailable("vault key file is too large").boxed());
    }
    let text = std::str::from_utf8(raw.expose())
        .map_err(|_| ProvidersFailure::VaultUnavailable("vault key file is not UTF-8").boxed())?;
    AeadKey::from_hex(text.trim())
        .map_err(|_| ProvidersFailure::VaultUnavailable("vault key file is malformed").boxed())
}

fn open_regular_nofollow(path: &Path) -> Fallible<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "x86", target_arch = "riscv64")
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(0o000_4000 | 0o040_0000);
    }
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(0o000_4000 | 0o010_0000);
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(0x0004 | 0x0100);
    }
    opts.open(path).map_err(|err| vault_io(path, &err))
}

fn sibling_temp(path: &Path, tag: &str) -> Fallible<PathBuf> {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let rand = random_bytes::<8>()?;
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".{tag}-{}-{seq}-", std::process::id()));
    for byte in rand {
        name.push(format!("{byte:02x}"));
    }
    Ok(PathBuf::from(name))
}

fn prepare_parent_dir(path: &Path) -> Fallible {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(parent).map_err(|err| vault_io(parent, &err))
}

#[cfg(unix)]
fn check_parent_dir_mode(ctx: &Ctx, path: &Path, warned: &AtomicBool) {
    use std::os::unix::fs::PermissionsExt as _;
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return;
    };
    let Ok(meta) = std::fs::metadata(parent) else {
        return;
    };
    let mode = meta.permissions().mode();
    if mode & 0o022 != 0 && !warned.swap(true, Ordering::Relaxed) {
        log!(
            ctx,
            warn,
            log_events::VAULT_KEY_PERMISSIVE,
            path = parent.display().to_string(),
            mode = format!("{:04o}", mode & 0o7777)
        );
    }
}

#[cfg(not(unix))]
fn check_parent_dir_mode(_ctx: &Ctx, _path: &Path, _warned: &AtomicBool) {}

#[cfg(unix)]
fn check_unix_mode(ctx: &Ctx, path: &Path, meta: &std::fs::Metadata, warned: &AtomicBool) {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = meta.permissions().mode();
    if mode & 0o077 != 0 && !warned.swap(true, Ordering::Relaxed) {
        log!(
            ctx,
            warn,
            log_events::VAULT_KEY_PERMISSIVE,
            path = path.display().to_string(),
            mode = format!("{:04o}", mode & 0o7777)
        );
    }
}

#[cfg(not(unix))]
fn check_unix_mode(_ctx: &Ctx, _path: &Path, _meta: &std::fs::Metadata, _warned: &AtomicBool) {}

#[cfg(unix)]
fn same_inode(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(not(unix))]
fn same_inode(_a: &std::fs::Metadata, _b: &std::fs::Metadata) -> bool {
    true
}

#[cfg(windows)]
fn is_windows_reparse_point(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt as _;
    (meta.file_attributes() & 0x0400) != 0
}

#[cfg(not(windows))]
const fn is_windows_reparse_point(_meta: &std::fs::Metadata) -> bool {
    false
}

fn key_unavailable() -> Box<dyn timbre_kernel::Failure> {
    ProvidersFailure::VaultUnavailable(
        "vault key is missing or unreadable; restore providers.key or re-link accounts",
    )
    .boxed()
}

fn vault_io(path: &Path, err: &std::io::Error) -> Box<dyn timbre_kernel::Failure> {
    ProvidersFailure::VaultIo(format!("{}: {err}", path.display())).boxed()
}
