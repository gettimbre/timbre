//! Bounded, non-blocking configuration file reads with fail-closed symlink,
//! permission and ownership checks for implicit `./timbre.toml` pickup.

use crate::failures::ConfigFailure;
use crate::redact::hide_value;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::Path;
use timbre_kernel::Fallible;

/// Hard cap on configuration file size (1 MiB).
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;

pub(crate) struct ReadConfig {
    pub(crate) text: String,
    pub(crate) world_writable: bool,
    pub(crate) mode_octal: Option<String>,
}

pub(crate) fn read_config_file(path: &Path, implicit_cwd: bool) -> Fallible<ReadConfig> {
    if implicit_cwd {
        let pre = std::fs::symlink_metadata(path).map_err(|err| io_err(path, &err))?;
        if pre.file_type().is_symlink() || !pre.file_type().is_file() {
            return Err(refused(
                path,
                "refusing implicit ./timbre.toml symlink or non-file; pass --config explicitly",
            ));
        }
    }
    let file = open_config(path, implicit_cwd)?;
    let meta = file.metadata().map_err(|err| io_err(path, &err))?;
    if !meta.file_type().is_file() || (implicit_cwd && is_windows_reparse_point(&meta)) {
        return Err(refused(path, "configuration path is not a regular file"));
    }
    let (world_writable, mode_octal) = check_unix_safety(path, &meta, implicit_cwd)?;

    let mut raw = Vec::new();
    file.take(MAX_CONFIG_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|err| io_err(path, &err))?;
    if u64::try_from(raw.len()).unwrap_or(u64::MAX) > MAX_CONFIG_BYTES {
        return Err(refused(path, "configuration file exceeds 1 MiB cap"));
    }
    let text = String::from_utf8(raw)
        .map_err(|_| refused(path, "configuration file is not valid UTF-8"))?;
    Ok(ReadConfig {
        text,
        world_writable,
        mode_octal,
    })
}

fn open_config(path: &Path, nofollow: bool) -> Fallible<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    if nofollow {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(unix)]
    apply_unix_open_flags(&mut opts, nofollow);
    opts.open(path).map_err(|err| {
        if nofollow && is_eloop(&err) {
            refused(
                path,
                "refusing implicit ./timbre.toml symlink; pass --config explicitly",
            )
        } else {
            io_err(path, &err)
        }
    })
}

#[cfg(unix)]
fn apply_unix_open_flags(opts: &mut OpenOptions, nofollow: bool) {
    use std::os::unix::fs::OpenOptionsExt as _;
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "x86",
            target_arch = "riscv64",
            target_arch = "s390x",
            target_arch = "loongarch64"
        )
    ))]
    let (nonblock, nofollow_flag) = (0o000_4000_i32, 0o040_0000_i32);
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc64"
        )
    ))]
    let (nonblock, nofollow_flag) = (0o000_4000_i32, 0o010_0000_i32);
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    let (nonblock, nofollow_flag) = (0x0004_i32, 0x0100_i32);
    #[cfg(not(any(
        all(
            target_os = "linux",
            any(
                target_arch = "x86_64",
                target_arch = "x86",
                target_arch = "riscv64",
                target_arch = "s390x",
                target_arch = "loongarch64",
                target_arch = "aarch64",
                target_arch = "arm",
                target_arch = "powerpc64"
            )
        ),
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    )))]
    let (nonblock, nofollow_flag) = (0_i32, 0_i32);

    let flags = if nofollow {
        nonblock | nofollow_flag
    } else {
        nonblock
    };
    if flags != 0 {
        opts.custom_flags(flags);
    }
}

fn is_eloop(error: &std::io::Error) -> bool {
    #[cfg(target_os = "linux")]
    {
        error.raw_os_error() == Some(40)
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    ))]
    {
        error.raw_os_error() == Some(62)
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd"
    )))]
    {
        let _ = error;
        false
    }
}

#[cfg(unix)]
fn check_unix_safety(
    path: &Path,
    meta: &std::fs::Metadata,
    implicit_cwd: bool,
) -> Fallible<(bool, Option<String>)> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let mode = meta.permissions().mode();
    let octal = format!("{:04o}", mode & 0o7777);
    if implicit_cwd {
        if mode & 0o022 != 0 {
            return Err(refused(
                path,
                "refusing group- or world-writable implicit ./timbre.toml; tighten permissions or pass --config explicitly",
            ));
        }
        if let Ok(cwd_meta) = std::fs::metadata(".")
            && cwd_meta.permissions().mode() & 0o002 != 0
        {
            return Err(refused(
                path,
                "refusing implicit ./timbre.toml in a world-writable directory; pass --config explicitly",
            ));
        }
        if let Some(self_uid) = current_uid() {
            let file_uid = meta.uid();
            if file_uid != self_uid && file_uid != 0 {
                return Err(refused(
                    path,
                    "refusing implicit ./timbre.toml owned by another user; pass --config explicitly",
                ));
            }
        }
    }
    Ok((mode & 0o002 != 0, Some(octal)))
}

#[cfg(not(unix))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the Fallible signature of the unix implementation"
)]
fn check_unix_safety(
    _path: &Path,
    _meta: &std::fs::Metadata,
    _implicit_cwd: bool,
) -> Fallible<(bool, Option<String>)> {
    Ok((false, None))
}

#[cfg(target_os = "linux")]
fn current_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata("/proc/self").ok().map(|m| m.uid())
}

#[cfg(all(unix, not(target_os = "linux")))]
fn current_uid() -> Option<u32> {
    None
}

#[cfg(windows)]
fn is_windows_reparse_point(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt as _;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

#[cfg(not(windows))]
const fn is_windows_reparse_point(_meta: &std::fs::Metadata) -> bool {
    false
}

fn io_err(path: &Path, error: &std::io::Error) -> Box<dyn timbre_kernel::Failure> {
    Box::new(ConfigFailure::Invalid {
        file: path.display().to_string(),
        line: None,
        col: None,
        reason: hide_value(&error.to_string()),
    })
}

fn refused(path: &Path, reason: &str) -> Box<dyn timbre_kernel::Failure> {
    Box::new(ConfigFailure::Invalid {
        file: path.display().to_string(),
        line: None,
        col: None,
        reason: reason.to_owned(),
    })
}
