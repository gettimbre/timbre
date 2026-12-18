//! Replacing a file that may be a running executable.
//!
//! The new bytes are staged under a name of their own, then put in place
//! while an exclusive lock on `<name>.lock` keeps a second updater out.
//! On Unix the current file is hard-linked to `<name>.old` and the staged
//! one renamed over it, so the target exists at every instant. Windows will
//! not overwrite the image of a running process but will rename it, so
//! there the current file is renamed to `<name>.old` first; a crash between
//! the two renames leaves no target, and the next update or start puts the
//! newest `.old` back. The `.old` file goes away at a later start, once
//! nothing runs from it.

use crate::failures::ReleaseFailure;
use crate::log_events::{REPLACED, RESTORED, STALE_REMOVED};
use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use timbre_kernel::{Ctx, Fallible, log};

/// `.old` names tried when an earlier one is still held by a running process.
const OLD_SLOTS: u32 = 10;

/// A finished replacement, which can still be undone.
#[derive(Debug)]
pub struct Replaced {
    target: PathBuf,
    old: Option<PathBuf>,
}

impl Replaced {
    /// Where the previous file now is, if there was one.
    #[must_use]
    pub fn old(&self) -> Option<&Path> {
        self.old.as_deref()
    }

    /// Put the previous file back.
    ///
    /// # Errors
    /// `release.install_failed` when the rename fails.
    pub fn undo(self) -> Fallible {
        match &self.old {
            Some(old) => std::fs::rename(old, &self.target)
                .map_err(|error| install_error(&self.target, "restore", &error)),
            None => std::fs::remove_file(&self.target)
                .map_err(|error| install_error(&self.target, "remove", &error)),
        }
    }
}

fn install_error(
    path: &Path,
    what: &str,
    error: &std::io::Error,
) -> Box<dyn timbre_kernel::Failure> {
    ReleaseFailure::Install(format!("could not {what} {}: {error}", path.display())).boxed()
}

fn file_name(target: &Path) -> Fallible<&str> {
    target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            ReleaseFailure::Install(format!("{} has no usable file name", target.display())).boxed()
        })
}

pub(crate) fn sibling(target: &Path, suffix: &str) -> Fallible<PathBuf> {
    let name = file_name(target)?;
    Ok(target.with_file_name(format!("{name}{suffix}")))
}

fn old_slots(target: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    (0..OLD_SLOTS).filter_map(move |slot| {
        let suffix = if slot == 0 {
            ".old".to_owned()
        } else {
            format!(".{slot}.old")
        };
        sibling(target, &suffix).ok()
    })
}

/// The exclusive hold on one target, released when dropped. The lock file
/// stays: removing it would let a waiter lock a file nobody else sees.
/// Unlock explicitly before closing so a sibling thread mid-`fork` before
/// `exec` cannot keep the `flock` alive past drop.
struct SwapLock {
    file: File,
}

impl Drop for SwapLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Take the update lock of `target`, failing at once when another update
/// of the same file holds it.
fn lock(target: &Path) -> Fallible<SwapLock> {
    let path = sibling(target, ".lock")?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|error| install_error(&path, "open", &error))?;
    match file.try_lock() {
        Ok(()) => Ok(SwapLock { file }),
        Err(std::fs::TryLockError::WouldBlock) => Err(ReleaseFailure::Install(format!(
            "another update of {} is running",
            target.display()
        ))
        .boxed()),
        Err(std::fs::TryLockError::Error(error)) => Err(install_error(&path, "lock", &error)),
    }
}

/// A staged name no other updater uses: `<name>.<pid>-<nanos>-<n>.new`.
fn staged_name(target: &Path) -> Fallible<PathBuf> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    sibling(
        target,
        &format!(".{}-{nanos}-{count}.new", std::process::id()),
    )
}

/// Write `bytes` to `target`, keeping the file it replaces as `<name>.old`
/// (or `<name>.<n>.old` while an older `.old` is still in use). The new file
/// gets the old one's owner and permissions, or `0755` on Unix when there
/// was none.
///
/// # Errors
/// `release.install_failed` when another update holds the lock, or staging
/// or either step of the swap fails; a failed swap puts the previous file
/// back first.
pub fn replace_file(ctx: &Ctx, target: &Path, bytes: &[u8]) -> Fallible<Replaced> {
    let _lock = lock(target)?;
    restore_missing(ctx, target)?;
    let staged = staged_name(target)?;
    stage(target, &staged, bytes).inspect_err(|_| {
        let _ = std::fs::remove_file(&staged);
    })?;
    let old = match std::fs::symlink_metadata(target) {
        Ok(_) => {
            let old = free_old_slot(target)?;
            if let Err(error) = keep_old(target, &old) {
                let _ = std::fs::remove_file(&staged);
                return Err(install_error(target, "keep a copy of", &error));
            }
            Some(old)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(install_error(target, "read", &error)),
    };
    if let Err(error) = std::fs::rename(&staged, target) {
        if let Some(old) = &old {
            put_back(target, old);
        }
        let _ = std::fs::remove_file(&staged);
        return Err(install_error(target, "install", &error));
    }
    log!(
        ctx,
        info,
        REPLACED,
        path = target.display().to_string(),
        kept_old = old.is_some(),
    );
    Ok(Replaced {
        target: target.to_path_buf(),
        old,
    })
}

/// Keep the current file as `old` while it stays in place.
#[cfg(unix)]
fn keep_old(target: &Path, old: &Path) -> std::io::Result<()> {
    std::fs::hard_link(target, old)
}

/// Move the current file aside: a running image cannot be overwritten.
#[cfg(not(unix))]
fn keep_old(target: &Path, old: &Path) -> std::io::Result<()> {
    std::fs::rename(target, old)
}

/// Undo [`keep_old`] after the staged file could not be put in place.
#[cfg(unix)]
fn put_back(_target: &Path, old: &Path) {
    let _ = std::fs::remove_file(old);
}

#[cfg(not(unix))]
fn put_back(target: &Path, old: &Path) {
    let _ = std::fs::rename(old, target);
}

fn stage(target: &Path, staged: &Path, bytes: &[u8]) -> Fallible {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(staged)
        .map_err(|error| install_error(staged, "create", &error))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| install_error(staged, "write", &error))?;
    match std::fs::metadata(target) {
        Ok(original) => crate::owner::keep(&file, &original).map_err(|error| {
            install_error(staged, "give the owner and mode of the old file to", &error)
        }),
        #[cfg(unix)]
        Err(_) => {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(std::fs::Permissions::from_mode(0o755))
                .map_err(|error| install_error(staged, "set permissions on", &error))
        }
        #[cfg(not(unix))]
        Err(_) => Ok(()),
    }
}

/// The first `.old` name that is free or can be freed.
fn free_old_slot(target: &Path) -> Fallible<PathBuf> {
    for candidate in old_slots(target) {
        match std::fs::remove_file(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(candidate),
            Err(_) => {}
        }
    }
    Err(ReleaseFailure::Install(format!(
        "every .old slot next to {} is in use",
        target.display()
    ))
    .boxed())
}

/// When `target` is gone but an update left `.old` copies of it, rename the
/// newest one back: a swap that stopped between its two renames.
fn restore_missing(ctx: &Ctx, target: &Path) -> Fallible {
    match std::fs::symlink_metadata(target) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        _ => return Ok(()),
    }
    let newest = old_slots(target)
        .filter_map(|old| {
            let modified = std::fs::symlink_metadata(&old)
                .ok()
                .filter(std::fs::Metadata::is_file)?
                .modified()
                .ok()?;
            Some((modified, old))
        })
        .max_by_key(|(modified, _)| *modified);
    let Some((_, old)) = newest else {
        return Ok(());
    };
    std::fs::rename(&old, target).map_err(|error| install_error(target, "restore", &error))?;
    log!(
        ctx,
        warn,
        RESTORED,
        path = target.display().to_string(),
        from = old.display().to_string(),
    );
    Ok(())
}

/// Leftovers of an earlier update next to `target`: staged `.new` files and
/// `.old` copies.
fn stale(target: &Path) -> Vec<PathBuf> {
    let Ok(name) = file_name(target) else {
        return Vec::new();
    };
    let staged_prefix = format!("{name}.");
    let mut found: Vec<PathBuf> = old_slots(target).collect();
    let dir = target
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if let Ok(entries) = std::fs::read_dir(dir) {
        found.extend(entries.filter_map(Result::ok).filter_map(|entry| {
            let entry_name = entry.file_name();
            let middle = entry_name
                .to_str()?
                .strip_prefix(&staged_prefix)?
                .strip_suffix(".new")?;
            let ours = middle.is_empty() || middle.bytes().all(|b| b.is_ascii_digit() || b == b'-');
            ours.then(|| target.with_file_name(entry_name))
        }));
    }
    found.push(target.with_file_name(format!("{name}.new")));
    found
}

/// Put back a target an interrupted swap left missing, then remove the
/// `.old` and `.new` files an earlier update left next to `target`. A file
/// still in use stays for a later start, and nothing is touched while an
/// update of `target` runs. Returns how many files were removed.
pub fn cleanup_stale(ctx: &Ctx, target: &Path) -> usize {
    let present = |path: &PathBuf| std::fs::symlink_metadata(path).is_ok();
    let leftovers: Vec<PathBuf> = stale(target).into_iter().filter(present).collect();
    if leftovers.is_empty() {
        return 0;
    }
    let Ok(_lock) = lock(target) else {
        return 0;
    };
    if restore_missing(ctx, target).is_err() {
        return 0;
    }
    let mut removed = 0;
    for candidate in stale(target) {
        let is_file = std::fs::symlink_metadata(&candidate).is_ok_and(|meta| meta.is_file());
        if is_file && std::fs::remove_file(&candidate).is_ok() {
            removed += 1;
            log!(
                ctx,
                info,
                STALE_REMOVED,
                path = candidate.display().to_string()
            );
        }
    }
    removed
}

#[cfg(test)]
mod tests;
