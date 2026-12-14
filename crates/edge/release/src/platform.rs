//! The release target of this build and the names its assets carry.

use crate::failures::ReleaseFailure;
use crate::repo::Repo;
use crate::version::Version;
use timbre_kernel::Fallible;

/// The target triple the release workflows publish for this platform.
pub const TARGET: Option<&str> = if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
    Some("x86_64-pc-windows-msvc")
} else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    Some("x86_64-unknown-linux-gnu")
} else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
    Some("aarch64-unknown-linux-gnu")
} else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    Some("aarch64-apple-darwin")
} else {
    None
};

/// `<prefix>-v<version>-<target>.<zip|tar.gz>`, the archive of `repo` for
/// this platform.
///
/// # Errors
/// `release.unsupported_platform` when no archive is published for it.
pub fn archive_name(repo: Repo, version: &Version) -> Fallible<String> {
    let target = TARGET.ok_or_else(|| ReleaseFailure::Platform.boxed())?;
    let ext = if cfg!(windows) { "zip" } else { "tar.gz" };
    Ok(format!(
        "{}-{}-{target}.{ext}",
        repo.archive_prefix(),
        version.tag()
    ))
}

/// The file name of an executable called `stem` on this platform.
#[must_use]
pub fn binary_name(stem: &str) -> String {
    format!("{stem}{}", std::env::consts::EXE_SUFFIX)
}
