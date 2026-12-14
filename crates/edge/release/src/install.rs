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

/// What [`InstallKind::classify`] needs beyond the executable's path.
pub struct Probe<'a> {
    /// A container marker was found.
    pub in_container: bool,
    /// `HOMEBREW_PREFIX`, as set in the environment.
    pub homebrew_prefix: Option<&'a str>,
    /// Whether a file exists, for the files Scoop writes next to an app.
    pub is_file: &'a dyn Fn(&Path) -> bool,
}

/// The lowercased components of `path`, separators of either kind, empty
/// components and a `\\?\` prefix dropped.
fn components(path: &str) -> Vec<String> {
    let path = path.replace('\\', "/").to_ascii_lowercase();
    let path = path.strip_prefix("//?/").unwrap_or(&path);
    path.split('/')
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

fn has_pair(parts: &[String], first: &str, second: &[&str]) -> bool {
    parts
        .windows(2)
        .any(|pair| matches!(pair, [a, b] if a == first && second.contains(&b.as_str())))
}

fn is_scoop(exe: &Path, parts: &[String], is_file: &dyn Fn(&Path) -> bool) -> bool {
    if has_pair(parts, "scoop", &["apps"]) {
        return true;
    }
    // A Scoop root anywhere (`$SCOOP`): <root>/apps/<app>/<current|version>/<exe>,
    // recognised by the two files Scoop writes into every version directory.
    let [.., apps, _, version, _] = parts else {
        return false;
    };
    let versioned = version == "current" || version.starts_with(|c: char| c.is_ascii_digit());
    let Some(dir) = exe.parent() else {
        return false;
    };
    apps == "apps"
        && versioned
        && is_file(&dir.join("manifest.json"))
        && is_file(&dir.join("install.json"))
}

fn is_homebrew(path: &str, parts: &[String], prefix: Option<&str>) -> bool {
    if parts
        .iter()
        .any(|part| part == "cellar" || part == "caskroom")
    {
        return true;
    }
    let normalized = path.replace('\\', "/").to_ascii_lowercase();
    if ["/opt/homebrew/", "/home/linuxbrew/"]
        .iter()
        .any(|start| normalized.starts_with(start))
    {
        return true;
    }
    prefix
        .filter(|prefix| prefix.starts_with('/'))
        .map(components)
        .is_some_and(|prefix| !prefix.is_empty() && parts.starts_with(&prefix))
}

impl InstallKind {
    /// Inspect the running process: its container markers, the real path of
    /// its executable and the package-manager files around it.
    #[must_use]
    pub fn detect() -> Self {
        let in_container =
            Path::new("/.dockerenv").exists() || std::env::var_os("container").is_some();
        let homebrew_prefix = std::env::var("HOMEBREW_PREFIX").ok();
        let is_file = |path: &Path| path.is_file();
        Self::classify(
            &running_exe().unwrap_or_default(),
            &Probe {
                in_container,
                homebrew_prefix: homebrew_prefix.as_deref(),
                is_file: &is_file,
            },
        )
    }

    /// The kind for an executable at `exe`. Package managers are told by the
    /// layout they install into, not by one default location.
    #[must_use]
    pub fn classify(exe: &Path, probe: &Probe<'_>) -> Self {
        if probe.in_container {
            return Self::Docker;
        }
        let path = exe.to_string_lossy();
        let parts = components(&path);
        if is_scoop(exe, &parts, probe.is_file) {
            Self::Scoop
        } else if has_pair(&parts, "winget", &["packages", "links"]) {
            Self::Winget
        } else if is_homebrew(&path, &parts, probe.homebrew_prefix) {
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
mod tests;
