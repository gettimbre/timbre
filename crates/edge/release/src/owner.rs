//! Giving a file written to replace another the replaced file's owner and
//! mode, so an update run with `sudo` does not leave a root-owned config or
//! plugin binary the service user can no longer read.
//!
//! Windows keeps whatever the directory grants by inheritance; copying the
//! DACL needs the security API, which this workspace reaches only through
//! `unsafe`.

use std::fs::{File, Metadata};

/// Give `file` the owner, group and mode of `original`.
///
/// # Errors
/// When the owner cannot be changed (an unprivileged user cannot hand a
/// file to someone else) or the mode cannot be set.
#[cfg(unix)]
pub(crate) fn keep(file: &File, original: &Metadata) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    let current = file.metadata()?;
    if (current.uid(), current.gid()) != (original.uid(), original.gid()) {
        std::os::unix::fs::fchown(file, Some(original.uid()), Some(original.gid()))?;
    }
    // After the chown, which clears the set-id bits.
    file.set_permissions(original.permissions())
}

/// Give `file` the permissions of `original`.
///
/// # Errors
/// When they cannot be set.
#[cfg(not(unix))]
pub(crate) fn keep(file: &File, original: &Metadata) -> std::io::Result<()> {
    file.set_permissions(original.permissions())
}
