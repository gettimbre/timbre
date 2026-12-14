//! Replacing a file that may be a running executable.
//!
//! Windows will not overwrite or delete the image of a running process but
//! will rename it, so the new file is staged as `<name>.new`, the current one
//! renamed to `<name>.old` and the staged one renamed into place. The `.old`
//! file goes away at a later start, once nothing runs from it.

use crate::failures::ReleaseFailure;
use crate::log_events::{REPLACED, STALE_REMOVED};
use std::io::Write as _;
use std::path::{Path, PathBuf};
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

fn sibling(target: &Path, suffix: &str) -> Fallible<PathBuf> {
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            ReleaseFailure::Install(format!("{} has no usable file name", target.display())).boxed()
        })?;
    Ok(target.with_file_name(format!("{name}{suffix}")))
}

/// Write `bytes` to `target`, keeping the file it replaces as `<name>.old`
/// (or `<name>.<n>.old` while an older `.old` is still in use). The new file
/// gets the old one's permissions, or `0755` on Unix when there was none.
///
/// # Errors
/// `release.install_failed` when staging or either rename fails; a failed
/// second rename puts the previous file back first.
pub fn replace_file(ctx: &Ctx, target: &Path, bytes: &[u8]) -> Fallible<Replaced> {
    let staged = sibling(target, ".new")?;
    stage(target, &staged, bytes).inspect_err(|_| {
        let _ = std::fs::remove_file(&staged);
    })?;
    let old = match std::fs::symlink_metadata(target) {
        Ok(_) => {
            let old = free_old_slot(target)?;
            if let Err(error) = std::fs::rename(target, &old) {
                let _ = std::fs::remove_file(&staged);
                return Err(install_error(target, "move aside", &error));
            }
            Some(old)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(install_error(target, "read", &error)),
    };
    if let Err(error) = std::fs::rename(&staged, target) {
        if let Some(old) = &old {
            let _ = std::fs::rename(old, target);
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

fn stage(target: &Path, staged: &Path, bytes: &[u8]) -> Fallible {
    let _ = std::fs::remove_file(staged);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(staged)
        .map_err(|error| install_error(staged, "create", &error))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| install_error(staged, "write", &error))?;
    drop(file);
    let permissions = match std::fs::metadata(target) {
        Ok(metadata) => Some(metadata.permissions()),
        Err(_) => default_permissions(),
    };
    if let Some(permissions) = permissions {
        std::fs::set_permissions(staged, permissions)
            .map_err(|error| install_error(staged, "set permissions on", &error))?;
    }
    Ok(())
}

#[cfg(unix)]
fn default_permissions() -> Option<std::fs::Permissions> {
    use std::os::unix::fs::PermissionsExt as _;
    Some(std::fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn default_permissions() -> Option<std::fs::Permissions> {
    None
}

/// The first `.old` name that is free or can be freed.
fn free_old_slot(target: &Path) -> Fallible<PathBuf> {
    for slot in 0..OLD_SLOTS {
        let suffix = if slot == 0 {
            ".old".to_owned()
        } else {
            format!(".{slot}.old")
        };
        let candidate = sibling(target, &suffix)?;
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

/// Remove `<name>.old`, `<name>.<n>.old` and `<name>.new` left next to
/// `target` by an earlier update. A file still in use stays for a later
/// start. Returns how many were removed.
pub fn cleanup_stale(ctx: &Ctx, target: &Path) -> usize {
    let Ok(staged) = sibling(target, ".new") else {
        return 0;
    };
    let mut candidates = vec![staged];
    candidates.extend((0..OLD_SLOTS).filter_map(|slot| {
        let suffix = if slot == 0 {
            ".old".to_owned()
        } else {
            format!(".{slot}.old")
        };
        sibling(target, &suffix).ok()
    }));
    let mut removed = 0;
    for candidate in candidates {
        if std::fs::remove_file(&candidate).is_ok() {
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
