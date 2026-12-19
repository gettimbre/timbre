//! Plugin binary discovery, SHA-256 hashing, and atomic `[providers.plugins.*]`
//! synchronization in `timbre.toml`.

use crate::failures::ReleaseFailure;
use crate::pins::write_atomic;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use timbre_kernel::Fallible;

fn failed(reason: impl Into<String>) -> Box<dyn timbre_kernel::Failure> {
    ReleaseFailure::Pins(reason.into()).boxed()
}

/// Compute the lowercase hex SHA-256 digest of a file on disk.
///
/// # Errors
/// Returns `release.pins_failed` if the file cannot be read.
pub fn sha256_file(path: &Path) -> Fallible<String> {
    let bytes = std::fs::read(path)
        .map_err(|err| failed(format!("cannot read {}: {err}", path.display())))?;
    let digest = timbre_edge_crypto::sha256(&bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest.as_bytes() {
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

/// Scan `dirs` in order for `provider-<id>` executables (first directory wins
/// when duplicate plugin ids exist across directories).
#[must_use]
pub fn discover_plugin_binaries(dirs: &[PathBuf]) -> Vec<(String, PathBuf)> {
    let mut found: BTreeMap<String, PathBuf> = BTreeMap::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some(id) = plugin_id_from_filename(name) else {
                continue;
            };
            if !is_executable(&meta) {
                continue;
            }
            found.entry(id).or_insert(path);
        }
    }
    found.into_iter().collect()
}

fn plugin_id_from_filename(name: &str) -> Option<String> {
    let stem = if cfg!(windows) {
        name.strip_suffix(".exe")?
    } else {
        name.strip_suffix(".exe").unwrap_or(name)
    };
    let id = stem.strip_prefix("provider-")?;
    if id.is_empty()
        || id.contains('.')
        || !id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        return None;
    }
    Some(id.to_owned())
}

#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &std::fs::Metadata) -> bool {
    true
}

/// Summary of a [`sync_plugins_in_toml`] operation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncOutcome {
    /// Newly added plugin IDs.
    pub added: Vec<String>,
    /// Existing plugin IDs whose `binary` or `sha256` changed.
    pub updated: Vec<String>,
    /// Existing plugin IDs that were already pinned identically.
    pub unchanged: Vec<String>,
}

/// Synchronize `[providers.plugins.<id>]` entries in `config_path` with every
/// discovered `(id, binary_path)` pair, pinning each binary's SHA-256 digest.
///
/// # Errors
/// Returns `release.pins_failed` if `config_path` cannot be read, parsed,
/// hashed, or written atomically.
pub fn sync_plugins_in_toml(
    config_path: &Path,
    discovered: &[(String, PathBuf)],
    dry_run: bool,
) -> Fallible<SyncOutcome> {
    let text = std::fs::read_to_string(config_path)
        .map_err(|err| failed(format!("{}: {err}", config_path.display())))?;
    let mut doc = text.parse::<toml::Table>().map_err(|err| {
        failed(format!(
            "{} is not valid TOML: {err}",
            config_path.display()
        ))
    })?;

    let providers = ensure_table(&mut doc, "providers")?;
    let plugins = ensure_table(providers, "plugins")?;

    let mut outcome = SyncOutcome::default();
    let mut seen = BTreeSet::new();

    for (id, binary_path) in discovered {
        if !seen.insert(id.clone()) {
            continue;
        }
        let digest = sha256_file(binary_path)?;
        let binary_str = binary_path.to_string_lossy().into_owned();
        if let Some(existing) = plugins.get_mut(id).and_then(toml::Value::as_table_mut) {
            let same_bin =
                existing.get("binary").and_then(toml::Value::as_str) == Some(binary_str.as_str());
            let same_sha = existing
                .get("sha256")
                .and_then(toml::Value::as_str)
                .is_some_and(|s| s.eq_ignore_ascii_case(&digest));
            if same_bin && same_sha {
                outcome.unchanged.push(id.clone());
            } else {
                existing.insert("binary".to_owned(), toml::Value::String(binary_str));
                existing.insert("sha256".to_owned(), toml::Value::String(digest));
                outcome.updated.push(id.clone());
            }
        } else {
            let mut entry = toml::Table::new();
            entry.insert("enabled".to_owned(), toml::Value::Boolean(true));
            entry.insert("binary".to_owned(), toml::Value::String(binary_str));
            entry.insert("sha256".to_owned(), toml::Value::String(digest));
            plugins.insert(id.clone(), toml::Value::Table(entry));
            outcome.added.push(id.clone());
        }
    }

    if !dry_run && (!outcome.added.is_empty() || !outcome.updated.is_empty()) {
        let rendered = toml::to_string_pretty(&doc)
            .map_err(|err| failed(format!("failed to render TOML: {err}")))?;
        let _: toml::Table = rendered
            .parse()
            .map_err(|err| failed(format!("rendered TOML failed validation: {err}")))?;
        write_atomic(config_path, rendered.as_bytes())?;
    }

    Ok(outcome)
}

/// Set `enabled = true|false` for `[providers.plugins.<id>]` in `config_path`.
/// Returns `Ok(true)` if the plugin exists (and was updated), `Ok(false)` if
/// no such plugin is configured.
///
/// # Errors
/// Returns `release.pins_failed` if the config cannot be read, parsed, or saved.
pub fn set_plugin_enabled_in_toml(config_path: &Path, id: &str, enabled: bool) -> Fallible<bool> {
    let text = std::fs::read_to_string(config_path)
        .map_err(|err| failed(format!("{}: {err}", config_path.display())))?;
    let mut doc = text.parse::<toml::Table>().map_err(|err| {
        failed(format!(
            "{} is not valid TOML: {err}",
            config_path.display()
        ))
    })?;
    let Some(entry) = doc
        .get_mut("providers")
        .and_then(toml::Value::as_table_mut)
        .and_then(|p| p.get_mut("plugins"))
        .and_then(toml::Value::as_table_mut)
        .and_then(|p| p.get_mut(id))
        .and_then(toml::Value::as_table_mut)
    else {
        return Ok(false);
    };
    entry.insert("enabled".to_owned(), toml::Value::Boolean(enabled));
    let rendered = toml::to_string_pretty(&doc)
        .map_err(|err| failed(format!("failed to render TOML: {err}")))?;
    write_atomic(config_path, rendered.as_bytes())?;
    Ok(true)
}

fn ensure_table<'a>(parent: &'a mut toml::Table, key: &str) -> Fallible<&'a mut toml::Table> {
    if !parent.contains_key(key) {
        parent.insert(key.to_owned(), toml::Value::Table(toml::Table::new()));
    }
    parent
        .get_mut(key)
        .and_then(toml::Value::as_table_mut)
        .ok_or_else(|| failed(format!("`{key}` in timbre.toml is not a table")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_adds_updates_and_toggles_plugins_atomically() {
        let dir = std::env::temp_dir().join(format!("timbre-plugin-toml-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let bin = dir.join("provider-demo");
        std::fs::write(&bin, b"binary-v1").expect("bin");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        let cfg = dir.join("timbre.toml");
        std::fs::write(&cfg, "[server]\ndata_dir = \"data\"\n").expect("cfg");

        let found = discover_plugin_binaries(std::slice::from_ref(&dir));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, "demo");

        let first = sync_plugins_in_toml(&cfg, &found, false).expect("sync 1");
        assert_eq!(first.added, vec!["demo"]);
        assert_eq!(first.updated, Vec::<String>::new());

        let second = sync_plugins_in_toml(&cfg, &found, false).expect("sync 2");
        assert_eq!(second.unchanged, vec!["demo"]);

        std::fs::write(&bin, b"binary-v2").expect("bin v2");
        let third = sync_plugins_in_toml(&cfg, &found, false).expect("sync 3");
        assert_eq!(third.updated, vec!["demo"]);

        assert!(set_plugin_enabled_in_toml(&cfg, "demo", false).expect("disable"));
        let text = std::fs::read_to_string(&cfg).expect("read cfg");
        assert!(text.contains("enabled = false"));
        assert!(!set_plugin_enabled_in_toml(&cfg, "missing", true).expect("missing"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
