//! Configuration: one TOML file plus environment overrides, read once at startup.
//!
//! [`Config::load`] finds the file (the explicit argument, then `TIMBRE_CONFIG`,
//! then `./timbre.toml`) and keeps its value tree; [`Config::section`] hands a
//! module its own typed section with `TIMBRE_<SECTION>__<KEY>` overrides
//! applied over the file over the section's defaults.

#![warn(missing_docs)]

mod discovery;
pub mod failures;
mod io;
mod redact;

pub use discovery::{default_config_path, default_data_dir, search_paths};

#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzzing;

use crate::failures::ConfigFailure;
use redact::hide_value;

use serde::de::DeserializeOwned;
use std::path::{Path, PathBuf};
use timbre_kernel::Fallible;

/// Re-export of the `serde` crate: modules derive `Deserialize` for their
/// section structs through `timbre_edge_config::serde`, so the external
/// crate stays an edge-only dependency and the derive's paths agree with
/// the version this crate deserializes with (`#[serde(crate = "...")]`).
pub use ::serde;

/// The environment variable naming the config file when no path was given.
pub const CONFIG_ENV: &str = "TIMBRE_CONFIG";
/// The file used when neither an argument nor `CONFIG_ENV` names one.
pub const DEFAULT_FILE: &str = "timbre.toml";

/// A parsed config document, plus where it came from.
pub struct Config {
    path: Option<PathBuf>,
    source: &'static str,
    document: toml::Table,
    use_env: bool,
    world_writable: bool,
    mode_octal: Option<String>,
}

/// The binary's `[server]` section.
#[derive(serde::Deserialize)]
#[serde(crate = "crate::serde", default)]
pub struct ServerSection {
    /// Where the database and caches live; default `data`.
    pub data_dir: String,
    /// Async worker threads; `0` (the default) means one per core, at most 4.
    pub workers: usize,
}

impl Default for ServerSection {
    fn default() -> Self {
        ServerSection {
            data_dir: "data".to_owned(),
            workers: 0,
        }
    }
}

/// The binary's `[log]` section; `TIMBRE_LOG` still wins over `filter`.
#[derive(serde::Deserialize, Default)]
#[serde(crate = "crate::serde", default)]
pub struct LogSection {
    /// The filter specification, `warn,hello=debug` style.
    pub filter: Option<String>,
}

impl Config {
    /// Read the config. `explicit` wins over `TIMBRE_CONFIG`, which wins over
    /// `./timbre.toml`, then `$XDG_CONFIG_HOME/timbre/timbre.toml`, then
    /// `~/.config/timbre/timbre.toml`, then `$XDG_DATA_HOME/timbre/timbre.toml`.
    /// When no explicit path was given and no file exists, returns an empty
    /// document so every section falls back to its defaults.
    ///
    /// # Errors
    ///
    /// `config.invalid` when an explicit `--config` path does not exist, or
    /// when the chosen file exists but cannot be read or parsed; the failure
    /// names the file and, for a parse error, the line and column.
    pub fn load(explicit: Option<&Path>) -> Fallible<Config> {
        if let Some(p) = explicit {
            return Self::load_explicit(p);
        }
        if let Some(env) = std::env::var_os(CONFIG_ENV).filter(|v| !v.is_empty()) {
            return Self::load_candidate("env", Path::new(&env), false);
        }
        for (source, candidate) in discovery::search_paths() {
            if let Err(err) = std::fs::symlink_metadata(&candidate)
                && err.kind() == std::io::ErrorKind::NotFound
            {
                continue;
            }
            let implicit_cwd = source == "cwd";
            return Self::load_existing(source, &candidate, implicit_cwd);
        }
        Ok(Self::empty())
    }

    fn load_explicit(path: &Path) -> Fallible<Config> {
        if let Err(err) = std::fs::symlink_metadata(path)
            && err.kind() == std::io::ErrorKind::NotFound
        {
            return Err(Box::new(ConfigFailure::Invalid {
                file: path.display().to_string(),
                line: None,
                col: None,
                reason: format!("config file not found: {}", path.display()),
            }));
        }
        Self::load_existing("explicit", path, false)
    }

    fn load_candidate(source: &'static str, path: &Path, implicit_cwd: bool) -> Fallible<Config> {
        if let Err(err) = std::fs::symlink_metadata(path)
            && err.kind() == std::io::ErrorKind::NotFound
        {
            return Ok(Self::empty());
        }
        Self::load_existing(source, path, implicit_cwd)
    }

    fn load_existing(source: &'static str, path: &Path, implicit_cwd: bool) -> Fallible<Config> {
        let read = io::read_config_file(path, implicit_cwd)?;
        let document = parse_document(&path.display().to_string(), &read.text)?;
        Ok(Config {
            path: Some(path.to_path_buf()),
            source,
            document,
            use_env: true,
            world_writable: read.world_writable,
            mode_octal: read.mode_octal,
        })
    }

    /// Return an empty configuration backed solely by defaults and environment
    /// overrides (never reading `./timbre.toml`).
    #[must_use]
    pub fn empty() -> Config {
        Config {
            path: None,
            source: "none",
            document: toml::Table::new(),
            use_env: true,
            world_writable: false,
            mode_octal: None,
        }
    }

    /// Load a configuration strictly from `path` without applying `TIMBRE_*`
    /// environment variable overrides.
    ///
    /// # Errors
    /// `config.invalid` if `path` cannot be read or parsed as TOML.
    pub fn load_file_only(path: &Path) -> Fallible<Config> {
        let read = io::read_config_file(path, false)?;
        let document = parse_document(&path.display().to_string(), &read.text)?;
        Ok(Config {
            path: Some(path.to_path_buf()),
            source: "explicit",
            document,
            use_env: false,
            world_writable: read.world_writable,
            mode_octal: read.mode_octal,
        })
    }

    /// Parse a configuration directly from TOML text without applying
    /// `TIMBRE_*` environment overrides.
    ///
    /// # Errors
    /// `config.invalid` when `text` is not valid TOML.
    pub fn parse_str_without_env(name: &str, text: &str) -> Fallible<Config> {
        let document = parse_document(name, text)?;
        Ok(Config {
            path: None,
            source: "inline",
            document,
            use_env: false,
            world_writable: false,
            mode_octal: None,
        })
    }

    /// The file the document was read from, `None` when there was none.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// How the configuration file was discovered (`explicit`, `env`, `cwd`,
    /// `xdg_config`, `user_config`, `xdg_data`, or `none`).
    #[must_use]
    pub const fn source(&self) -> &'static str {
        self.source
    }

    /// Render a redacted TOML summary suitable for bug reports, scrubbing
    /// secrets, env tables, proxy URLs, and home directory paths.
    #[must_use]
    pub fn redacted_toml(&self) -> String {
        discovery::render_redacted_toml(&self.document)
    }

    /// Whether the loaded configuration file was world-writable on Unix.
    #[must_use]
    pub const fn is_world_writable(&self) -> bool {
        self.world_writable
    }

    /// Unix octal mode string captured on the opened file handle, if known.
    #[must_use]
    pub fn mode_octal(&self) -> Option<&str> {
        self.mode_octal.as_deref()
    }

    /// The `name` section as `T`. Precedence is environment (when enabled),
    /// then file, then the section's defaults; `T` should derive `Default` and
    /// carry `#[serde(default)]`, so keys absent from both sources fall back.
    ///
    /// # Errors
    ///
    /// `config.invalid` when the section is not a table, an override variable
    /// has an empty key, or the merged table does not deserialize into `T`.
    pub fn section<T: DeserializeOwned + Default>(&self, name: &str) -> Fallible<T> {
        if self.use_env {
            self.section_with(name, std::env::vars_os().filter_map(unicode_vars))
        } else {
            self.section_with(name, std::iter::empty())
        }
    }

    /// `section` with the environment handed in, so the merge is testable
    /// without mutating the process environment.
    fn section_with<T: DeserializeOwned + Default>(
        &self,
        name: &str,
        overrides: impl IntoIterator<Item = (String, String)>,
    ) -> Fallible<T> {
        let mut table = match self.document.get(name) {
            Some(toml::Value::Table(table)) => table.clone(),
            Some(
                toml::Value::String(_)
                | toml::Value::Integer(_)
                | toml::Value::Float(_)
                | toml::Value::Boolean(_)
                | toml::Value::Datetime(_)
                | toml::Value::Array(_),
            ) => {
                return Err(Box::new(ConfigFailure::Invalid {
                    file: self.file_name(),
                    line: None,
                    col: None,
                    reason: format!("the section `{name}` is not a table"),
                }));
            }
            None => toml::Table::new(),
        };
        let prefix = format!("TIMBRE_{}__", name.to_ascii_uppercase());
        for (key, value) in overrides {
            let Some(tail) = key.strip_prefix(prefix.as_str()) else {
                continue;
            };
            let field = tail.to_ascii_lowercase();
            if field.is_empty() {
                return Err(Box::new(ConfigFailure::Invalid {
                    file: self.file_name(),
                    line: None,
                    col: None,
                    reason: format!("`{key}` names no key in the `{name}` section"),
                }));
            }
            // A value that parses as a TOML value expression is structured
            // (arrays, tables and numbers override cleanly); anything else is
            // taken as a string.
            let parsed = value
                .parse::<toml::Value>()
                .unwrap_or(toml::Value::String(value));
            table.insert(field, parsed);
        }
        toml::Value::Table(table).try_into().map_err(|error| {
            // `{error}` is the parser's message plus the key chain (`in
            // \`data_dir\``); the key stays, the offending literal goes.
            let reason = format!("the section `{name}` is malformed: {error}");
            Box::new(ConfigFailure::Invalid {
                file: self.file_name(),
                line: None,
                col: None,
                reason: hide_value(&reason),
            }) as Box<dyn timbre_kernel::Failure>
        })
    }

    fn file_name(&self) -> String {
        self.path.as_ref().map_or_else(
            || "<no config file>".to_owned(),
            |path| path.display().to_string(),
        )
    }
}

/// A `(key, value)` pair whose Os strings are both Unicode; non-Unicode
/// environment entries are not ours to interpret.
fn unicode_vars(pair: (std::ffi::OsString, std::ffi::OsString)) -> Option<(String, String)> {
    let (key, value) = pair;
    Some((key.into_string().ok()?, value.into_string().ok()?))
}

/// The one TOML parse both `load` and the `fuzzing` seam use: a table or a
/// `config.invalid` that names the file, line, and column.
pub(crate) fn parse_document(file: &str, text: &str) -> Fallible<toml::Table> {
    toml::from_str::<toml::Table>(text).map_err(|error| {
        let (line, col) = line_col_of(text, error.span());
        Box::new(ConfigFailure::Invalid {
            file: file.to_owned(),
            line,
            col,
            // `Display` quotes the offending source line back; a config
            // value can be a secret, so only the parser's own words stay.
            reason: hide_value(error.message()),
        }) as Box<dyn timbre_kernel::Failure>
    })
}

/// The one-based `(line, col)` holding the error's span start, when known.
fn line_col_of(text: &str, span: Option<std::ops::Range<usize>>) -> (Option<usize>, Option<usize>) {
    let Some(range) = span else {
        return (None, None);
    };
    let start = range.start.min(text.len());
    let prefix = text.get(..start).unwrap_or("");
    let line = prefix.matches('\n').count() + 1;
    let last_nl = prefix.rfind('\n').map_or(0, |pos| pos + 1);
    let col = prefix.get(last_nl..).unwrap_or("").chars().count() + 1;
    (Some(line), Some(col))
}

#[cfg(test)]
mod tests;
