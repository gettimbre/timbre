//! Symlink-safe, `0o700` persistent disk storage for verified enriched cover
//! art originals (`<data_dir>/enriched_art/<hash>.jpg`).

use crate::failures::{LibraryFailure, io};
use crate::media::IMAGE_LIMITS;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use timbre_edge_image::content_hash;
use timbre_kernel::Fallible;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Resolve `<data_dir>/enriched_art`, creating it with `0o700` on Unix and
/// rejecting symlinks or reparse points.
pub(crate) fn enriched_dir(db_path: &Path) -> Fallible<PathBuf> {
    let parent = db_path
        .canonicalize()
        .map_err(io)?
        .parent()
        .ok_or_else(|| LibraryFailure::NotConfigured.boxed())?
        .to_path_buf();
    let dir = parent.join("enriched_art");
    let created = match fs::create_dir(&dir) {
        Ok(()) => true,
        Err(err) if err.kind() == ErrorKind::AlreadyExists => false,
        Err(err) => return Err(io(err)),
    };
    let meta = fs::symlink_metadata(&dir).map_err(io)?;
    if !meta.file_type().is_dir()
        || meta.file_type().is_symlink()
        || is_reparse_point(&meta)
        || dir.canonicalize().map_err(io)? != dir
    {
        return Err(LibraryFailure::NotConfigured.boxed());
    }
    #[cfg(unix)]
    if created {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).map_err(io)?;
    }
    #[cfg(not(unix))]
    let _ = created;
    Ok(dir)
}

/// Atomically persist `bytes` under `<data_dir>/enriched_art/<hash>.jpg` and
/// return the canonical safe filename.
pub(crate) fn write_original(db_path: &Path, hash: &str, bytes: &[u8]) -> Fallible<String> {
    let dir = enriched_dir(db_path)?;
    let file_name = format!("{hash}.jpg");
    if !is_safe_file_name(&file_name) {
        return Err(LibraryFailure::InvalidInput("Invalid artwork hash.").boxed());
    }
    let target = dir.join(&file_name);
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp = dir.join(format!(".enrich-{}-{seq}.tmp", std::process::id()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts.open(&temp).map_err(io)?;
    let res = file.write_all(bytes);
    drop(file);
    let res = res.and_then(|()| fs::rename(&temp, &target));
    if let Err(err) = res {
        let _ = fs::remove_file(&temp);
        return Err(io(err));
    }
    Ok(file_name)
}

/// Read an enriched original from `<data_dir>/enriched_art/<file_name>` and
/// verify its `XXH3-128` hash matches `expected_hash`.
pub(crate) fn read_original(
    db_path: &Path,
    file_name: &str,
    expected_hash: &str,
) -> Fallible<Option<Vec<u8>>> {
    if !is_safe_file_name(file_name) {
        return Ok(None);
    }
    let dir = enriched_dir(db_path)?;
    let path = dir.join(file_name);
    let meta = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(io(err)),
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() || is_reparse_point(&meta) {
        return Ok(None);
    }
    let file = match OpenOptions::new().read(true).open(&path) {
        Ok(f) => f,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(io(err)),
    };
    let opened = file.metadata().map_err(io)?;
    if !opened.file_type().is_file() || is_reparse_point(&opened) {
        return Ok(None);
    }
    let cap = u64::try_from(IMAGE_LIMITS.max_bytes).unwrap_or(u64::MAX);
    let mut bytes = Vec::new();
    file.take(cap.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(io)?;
    if bytes.len() > IMAGE_LIMITS.max_bytes {
        return Ok(None);
    }
    if format!("{:032x}", content_hash(&bytes)) != expected_hash {
        return Ok(None);
    }
    Ok(Some(bytes))
}

/// Check whether an enriched original exists and passes safety checks.
pub(crate) fn exists_on_disk(db_path: &Path, file_name: &str) -> bool {
    if !is_safe_file_name(file_name) {
        return false;
    }
    let Ok(dir) = enriched_dir(db_path) else {
        return false;
    };
    let path = dir.join(file_name);
    fs::symlink_metadata(&path).is_ok_and(|meta| {
        meta.file_type().is_file() && !meta.file_type().is_symlink() && !is_reparse_point(&meta)
    })
}

/// Best-effort removal of an evicted enriched artwork file.
pub(crate) fn remove_file(db_path: &Path, file_name: &str) {
    if !is_safe_file_name(file_name) {
        return;
    }
    if let Ok(dir) = enriched_dir(db_path) {
        let _ = fs::remove_file(dir.join(file_name));
    }
}

pub(crate) fn is_safe_file_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".jpg") else {
        return false;
    };
    stem.len() == 32
        && stem
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

#[cfg(windows)]
fn is_reparse_point(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt as _;
    (meta.file_attributes() & 0x0400) != 0
}

#[cfg(not(windows))]
const fn is_reparse_point(_meta: &fs::Metadata) -> bool {
    false
}
