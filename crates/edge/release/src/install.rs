//! How this server was installed, which decides whether it may replace its
//! own binary or must leave that to a container or a package manager.

use std::path::{Path, PathBuf};

/// The running executable. On Unix its symlinks are resolved, so a
/// Homebrew link in `/usr/local/bin` shows the cellar it points into; on
/// Windows the path stays as started, without a `\\?\` prefix.
///
/// # Errors
/// When the operating system cannot say.
pub fn running_exe() -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    if cfg!(windows) {
        Ok(exe)
    } else {
        exe.canonicalize()
    }
}

/// The way the running server was installed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallKind {
    /// An archive or an install script put the binary in place: it updates itself.
    Standalone,
    /// The container image; the image is updated, never the binary inside.
    Docker,
    /// A Scoop app directory.
    Scoop,
    /// A Homebrew cellar.
    Homebrew,
    /// A `WinGet` package directory.
    Winget,
}

impl InstallKind {
    /// Inspect the running process: its container markers and the real path
    /// of its executable.
    #[must_use]
    pub fn detect() -> Self {
        let in_container =
            Path::new("/.dockerenv").exists() || std::env::var_os("container").is_some();
        Self::classify(&running_exe().unwrap_or_default(), in_container)
    }

    /// The kind for an executable at `exe`, with `in_container` from the
    /// container markers.
    #[must_use]
    pub fn classify(exe: &Path, in_container: bool) -> Self {
        if in_container {
            return Self::Docker;
        }
        let path = exe
            .to_string_lossy()
            .replace('\\', "/")
            .to_ascii_lowercase();
        let path = path.strip_prefix("//?/").unwrap_or(&path);
        if path.contains("/scoop/apps/") {
            Self::Scoop
        } else if path.contains("/microsoft/winget/packages/")
            || path.contains("/microsoft/winget/links/")
        {
            Self::Winget
        } else if ["/opt/homebrew/", "/usr/local/cellar/", "/home/linuxbrew/"]
            .iter()
            .any(|prefix| path.starts_with(prefix))
        {
            Self::Homebrew
        } else {
            Self::Standalone
        }
    }

    /// The wire name: `standalone`, `docker`, `scoop`, `homebrew` or `winget`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standalone => "standalone",
            Self::Docker => "docker",
            Self::Scoop => "scoop",
            Self::Homebrew => "homebrew",
            Self::Winget => "winget",
        }
    }

    /// Whether `timbre update` may replace the binary itself.
    #[must_use]
    pub const fn self_updates(self) -> bool {
        matches!(self, Self::Standalone)
    }

    /// The command that updates the server for this kind of install.
    #[must_use]
    pub const fn server_command(self) -> &'static str {
        match self {
            Self::Standalone => "timbre update",
            Self::Docker => "docker compose pull && docker compose up -d",
            Self::Scoop => "scoop update timbre",
            Self::Homebrew => "brew upgrade timbre",
            Self::Winget => "winget upgrade timbre",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::InstallKind;
    use std::path::Path;

    #[test]
    fn package_managers_and_containers_are_told_apart_from_standalone_installs() {
        let cases = [
            (
                "C:\\Users\\a\\scoop\\apps\\timbre\\current\\timbre.exe",
                false,
                InstallKind::Scoop,
            ),
            (
                "\\\\?\\C:\\Users\\a\\scoop\\apps\\timbre\\0.1.3\\timbre.exe",
                false,
                InstallKind::Scoop,
            ),
            (
                "C:\\Users\\a\\AppData\\Local\\Microsoft\\WinGet\\Packages\\Timbre_x\\timbre.exe",
                false,
                InstallKind::Winget,
            ),
            (
                "/opt/homebrew/Cellar/timbre/0.1.3/bin/timbre",
                false,
                InstallKind::Homebrew,
            ),
            (
                "/usr/local/Cellar/timbre/0.1.3/bin/timbre",
                false,
                InstallKind::Homebrew,
            ),
            (
                "/home/linuxbrew/.linuxbrew/Cellar/timbre/0.1.3/bin/timbre",
                false,
                InstallKind::Homebrew,
            ),
            ("/usr/local/bin/timbre", true, InstallKind::Docker),
            ("/usr/local/bin/timbre", false, InstallKind::Standalone),
            (
                "C:\\Users\\a\\AppData\\Local\\timbre\\bin\\timbre.exe",
                false,
                InstallKind::Standalone,
            ),
            ("/home/a/scoopy/apps/timbre", false, InstallKind::Standalone),
        ];
        for (path, in_container, expected) in cases {
            assert_eq!(
                InstallKind::classify(Path::new(path), in_container),
                expected,
                "{path}"
            );
        }
        for kind in [
            InstallKind::Docker,
            InstallKind::Scoop,
            InstallKind::Homebrew,
            InstallKind::Winget,
        ] {
            assert!(
                !kind.self_updates(),
                "{kind:?} must never replace its own binary"
            );
        }
        assert!(InstallKind::Standalone.self_updates());
    }
}
