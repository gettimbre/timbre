//! Predictable configuration and data directory discovery across platforms.
//!
//! Lookup order when no explicit `--config` path or `TIMBRE_CONFIG` env var is
//! given:
//! 1. `./timbre.toml` (current working directory)
//! 2. `$XDG_CONFIG_HOME/timbre/timbre.toml`
//! 3. `~/.config/timbre/timbre.toml` (Unix) / `%APPDATA%\timbre\timbre.toml` (Windows)
//! 4. `$XDG_DATA_HOME/timbre/timbre.toml` / `~/.local/share/timbre/timbre.toml`
//!    (Unix) / `%LOCALAPPDATA%\timbre\timbre.toml` (Windows)

use crate::DEFAULT_FILE;
use std::ffi::OsString;
use std::path::PathBuf;

/// Environment values used to resolve default config and data locations.
#[derive(Clone, Debug, Default)]
pub(crate) struct EnvPaths {
    pub(crate) xdg_config_home: Option<OsString>,
    pub(crate) xdg_data_home: Option<OsString>,
    pub(crate) home: Option<OsString>,
    #[cfg(windows)]
    pub(crate) appdata: Option<OsString>,
    #[cfg(windows)]
    pub(crate) local_appdata: Option<OsString>,
}

impl EnvPaths {
    pub(crate) fn from_env() -> Self {
        let non_empty = |key: &str| std::env::var_os(key).filter(|v| !v.is_empty());
        Self {
            xdg_config_home: non_empty("XDG_CONFIG_HOME"),
            xdg_data_home: non_empty("XDG_DATA_HOME"),
            home: non_empty("HOME"),
            #[cfg(windows)]
            appdata: non_empty("APPDATA"),
            #[cfg(windows)]
            local_appdata: non_empty("LOCALAPPDATA"),
        }
    }
}

/// Ordered candidate config paths checked when neither `--config` nor
/// `TIMBRE_CONFIG` is set.
#[must_use]
pub fn search_paths() -> Vec<(&'static str, PathBuf)> {
    search_paths_from(&EnvPaths::from_env())
}

pub(crate) fn search_paths_from(env: &EnvPaths) -> Vec<(&'static str, PathBuf)> {
    let mut out: Vec<(&'static str, PathBuf)> = Vec::with_capacity(4);
    let mut push_unique = |source: &'static str, path: PathBuf| {
        if !out.iter().any(|(_, existing)| existing == &path) {
            out.push((source, path));
        }
    };

    push_unique("cwd", PathBuf::from(DEFAULT_FILE));

    if let Some(xdg) = &env.xdg_config_home {
        push_unique(
            "xdg_config",
            PathBuf::from(xdg).join("timbre").join(DEFAULT_FILE),
        );
    }
    #[cfg(windows)]
    if let Some(appdata) = &env.appdata {
        push_unique(
            "user_config",
            PathBuf::from(appdata).join("timbre").join(DEFAULT_FILE),
        );
    }
    #[cfg(not(windows))]
    if let Some(home) = &env.home {
        push_unique(
            "user_config",
            PathBuf::from(home)
                .join(".config")
                .join("timbre")
                .join(DEFAULT_FILE),
        );
    }

    if let Some(xdg_data) = &env.xdg_data_home {
        push_unique(
            "xdg_data",
            PathBuf::from(xdg_data).join("timbre").join(DEFAULT_FILE),
        );
    } else {
        #[cfg(windows)]
        if let Some(local) = &env.local_appdata {
            push_unique(
                "xdg_data",
                PathBuf::from(local).join("timbre").join(DEFAULT_FILE),
            );
        }
        #[cfg(not(windows))]
        if let Some(home) = &env.home {
            push_unique(
                "xdg_data",
                PathBuf::from(home)
                    .join(".local")
                    .join("share")
                    .join("timbre")
                    .join(DEFAULT_FILE),
            );
        }
    }

    out
}

/// Recommended per-user config file path (`$XDG_CONFIG_HOME/timbre/timbre.toml`
/// or `~/.config/timbre/timbre.toml`).
#[must_use]
pub fn default_config_path() -> PathBuf {
    default_config_path_from(&EnvPaths::from_env())
}

pub(crate) fn default_config_path_from(env: &EnvPaths) -> PathBuf {
    if let Some(xdg) = &env.xdg_config_home {
        return PathBuf::from(xdg).join("timbre").join(DEFAULT_FILE);
    }
    #[cfg(windows)]
    if let Some(appdata) = &env.appdata {
        return PathBuf::from(appdata).join("timbre").join(DEFAULT_FILE);
    }
    #[cfg(not(windows))]
    if let Some(home) = &env.home {
        return PathBuf::from(home)
            .join(".config")
            .join("timbre")
            .join(DEFAULT_FILE);
    }
    PathBuf::from(DEFAULT_FILE)
}

/// Recommended per-user data directory (`$XDG_DATA_HOME/timbre` or
/// `~/.local/share/timbre`).
#[must_use]
pub fn default_data_dir() -> PathBuf {
    default_data_dir_from(&EnvPaths::from_env())
}

pub(crate) fn default_data_dir_from(env: &EnvPaths) -> PathBuf {
    if let Some(xdg_data) = &env.xdg_data_home {
        return PathBuf::from(xdg_data).join("timbre");
    }
    #[cfg(windows)]
    if let Some(local) = &env.local_appdata {
        return PathBuf::from(local).join("timbre");
    }
    #[cfg(not(windows))]
    if let Some(home) = &env.home {
        return PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("timbre");
    }
    PathBuf::from("data")
}

/// Render a redacted view of `table` safe for bug reports: sensitive keys
/// (tokens, secrets, passwords, cookies, keys, proxy URLs, env values) are
/// replaced with `"[redacted]"` and home prefixes in strings are scrubbed.
pub(crate) fn render_redacted_toml(table: &toml::Table) -> String {
    let scrubbed = scrub_table(table, false);
    toml::to_string_pretty(&scrubbed).unwrap_or_else(|_| "# <config unavailable>\n".to_owned())
}

fn scrub_table(table: &toml::Table, in_env: bool) -> toml::Table {
    let mut out = toml::Table::new();
    for (key, value) in table {
        let lower = key.to_ascii_lowercase();
        let child_is_env = in_env || lower == "env";
        let sensitive = in_env || is_sensitive_key(&lower);
        let cleaned = if sensitive && !value.is_table() {
            toml::Value::String("[redacted]".to_owned())
        } else {
            scrub_value(value, child_is_env)
        };
        out.insert(key.clone(), cleaned);
    }
    out
}

fn scrub_value(value: &toml::Value, in_env: bool) -> toml::Value {
    match value {
        toml::Value::Table(t) => toml::Value::Table(scrub_table(t, in_env)),
        toml::Value::Array(arr) => {
            toml::Value::Array(arr.iter().map(|item| scrub_value(item, in_env)).collect())
        }
        toml::Value::String(s) => toml::Value::String(scrub_string(s)),
        other => other.clone(),
    }
}

fn is_sensitive_key(lower: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "secret",
        "token",
        "password",
        "passwd",
        "cookie",
        "api_key",
        "apikey",
        "auth",
        "credential",
        "proxy_url",
        "contact",
        "email",
        "key_file",
        "private_key",
    ];
    NEEDLES.iter().any(|needle| lower.contains(needle))
}

fn scrub_string(raw: &str) -> String {
    let mut out = raw.to_owned();
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
        && out.contains(&home)
    {
        out = out.replace(&home, "~");
    }
    if let Ok(user_profile) = std::env::var("USERPROFILE")
        && !user_profile.is_empty()
        && out.contains(&user_profile)
    {
        out = out.replace(&user_profile, "~");
    }
    if out.contains("://") && out.contains('@') {
        return "[redacted-url]".to_owned();
    }
    out
}
