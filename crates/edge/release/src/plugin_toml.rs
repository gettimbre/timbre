//! Plugin binary discovery, SHA-256 hashing, and comment-preserving atomic
//! `[providers.plugins.*]` synchronization in `timbre.toml`.

use crate::failures::ReleaseFailure;
use crate::pins::write_atomic;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use timbre_kernel::Fallible;
use timbre_kernel::entity::is_valid_provider_id;
use toml_edit::{DocumentMut, Item, Table, value};

const BACKUP_SUFFIXES: &[&str] = &[
    "_old", "_bak", "_backup", "_orig", "_tmp", "_prev", "_copy", "_new",
];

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

/// Result of scanning plugin directories for `provider-*` executables.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscoveryReport {
    /// Valid `(provider_id, canonical_binary_path)` pairs (first directory wins).
    pub found: Vec<(String, PathBuf)>,
    /// Files starting with `provider-` that were ignored because their filename
    /// carries an invalid provider ID, a backup suffix, or is not executable.
    pub skipped: Vec<(String, PathBuf)>,
}

/// Scan `dirs` in order for valid `provider-<id>` executables (first directory
/// wins when duplicate plugin IDs exist across directories).
#[must_use]
pub fn discover_plugin_binaries(dirs: &[PathBuf]) -> Vec<(String, PathBuf)> {
    discover_plugin_binaries_detailed(dirs).found
}

/// Scan `dirs` in order for `provider-<id>` executables, separating valid
/// plugins from skipped backup/invalid filenames.
#[must_use]
pub fn discover_plugin_binaries_detailed(dirs: &[PathBuf]) -> DiscoveryReport {
    let mut found: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut skipped: Vec<(String, PathBuf)> = Vec::new();
    let mut seen_skipped: BTreeSet<PathBuf> = BTreeSet::new();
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
            let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
                continue;
            };
            if !name.starts_with("provider-") {
                continue;
            }
            let canonical = std::fs::canonicalize(&path).unwrap_or(path);
            let Some(id) = plugin_id_from_filename(&name) else {
                if seen_skipped.insert(canonical.clone()) {
                    skipped.push((name, canonical));
                }
                continue;
            };
            if !is_executable(&meta) {
                if seen_skipped.insert(canonical.clone()) {
                    skipped.push((name, canonical));
                }
                continue;
            }
            found.entry(id).or_insert(canonical);
        }
    }
    skipped.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    DiscoveryReport {
        found: found.into_iter().collect(),
        skipped,
    }
}

fn plugin_id_from_filename(name: &str) -> Option<String> {
    let stem = if cfg!(windows) {
        name.strip_suffix(".exe")?
    } else {
        name.strip_suffix(".exe").unwrap_or(name)
    };
    let id = stem.strip_prefix("provider-")?;
    if !is_valid_provider_id(id) || is_backup_suffix(id) {
        return None;
    }
    Some(id.to_owned())
}

fn is_backup_suffix(id: &str) -> bool {
    BACKUP_SUFFIXES.iter().any(|suffix| id.ends_with(suffix))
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

/// Render an updated `timbre.toml` document with `[providers.plugins.<id>]`
/// synchronized against `discovered`, preserving comments and section ordering.
///
/// # Errors
/// Returns `release.pins_failed` if any discovered ID is invalid, `text` is not
/// valid TOML, a binary cannot be hashed, or the rendered document is invalid.
pub fn render_synced_plugins_toml(
    text: &str,
    discovered: &[(String, PathBuf)],
) -> Fallible<(String, SyncOutcome)> {
    let mut doc = text
        .parse::<DocumentMut>()
        .map_err(|err| failed(format!("config is not valid TOML: {err}")))?;

    let providers = ensure_implicit_table(doc.as_table_mut(), "providers")?;
    let plugins = ensure_implicit_table(providers, "plugins")?;

    let mut outcome = SyncOutcome::default();
    let mut seen = BTreeSet::new();

    for (id, raw_path) in discovered {
        if !is_valid_provider_id(id) || is_backup_suffix(id) {
            return Err(failed(format!(
                "refusing to write invalid or backup plugin id `{id}` into timbre.toml"
            )));
        }
        if !seen.insert(id.clone()) {
            continue;
        }
        let binary_path = std::fs::canonicalize(raw_path).unwrap_or_else(|_| raw_path.clone());
        let digest = sha256_file(&binary_path)?;
        let binary_str = binary_path.to_string_lossy().into_owned();
        if let Some(item) = plugins.get_mut(id) {
            if let Some(existing) = item.as_table_like_mut() {
                let same_bin =
                    existing.get("binary").and_then(Item::as_str) == Some(binary_str.as_str());
                let same_sha = existing
                    .get("sha256")
                    .and_then(Item::as_str)
                    .is_some_and(|s| s.eq_ignore_ascii_case(&digest));
                if same_bin && same_sha {
                    outcome.unchanged.push(id.clone());
                } else {
                    existing.insert("binary", value(binary_str));
                    existing.insert("sha256", value(digest));
                    outcome.updated.push(id.clone());
                }
            } else {
                return Err(failed(format!(
                    "`providers.plugins.{id}` in timbre.toml is not a table"
                )));
            }
        } else {
            let mut entry = Table::new();
            entry.insert("enabled", value(true));
            entry.insert("binary", value(binary_str));
            entry.insert("sha256", value(digest));
            plugins.insert(id, Item::Table(entry));
            outcome.added.push(id.clone());
        }
    }

    let rendered = doc.to_string();
    let _: toml::Table = rendered
        .parse()
        .map_err(|err| failed(format!("rendered TOML failed validation: {err}")))?;
    Ok((rendered, outcome))
}

/// Synchronize `[providers.plugins.<id>]` entries in `config_path` with every
/// discovered `(id, binary_path)` pair, pinning each binary's SHA-256 digest
/// while preserving comments and section ordering.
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
    let (rendered, outcome) = render_synced_plugins_toml(&text, discovered)?;
    if !dry_run && (!outcome.added.is_empty() || !outcome.updated.is_empty()) {
        write_atomic(config_path, rendered.as_bytes())?;
    }
    Ok(outcome)
}

/// Set `enabled = true|false` for `[providers.plugins.<id>]` in `config_path`
/// while preserving comments and section ordering.
/// Returns `Ok(true)` if the plugin exists (and was updated), `Ok(false)` if
/// no such plugin is configured.
///
/// # Errors
/// Returns `release.pins_failed` if the config cannot be read, parsed, or saved.
pub fn set_plugin_enabled_in_toml(config_path: &Path, id: &str, enabled: bool) -> Fallible<bool> {
    let text = std::fs::read_to_string(config_path)
        .map_err(|err| failed(format!("{}: {err}", config_path.display())))?;
    let mut doc = text.parse::<DocumentMut>().map_err(|err| {
        failed(format!(
            "{} is not valid TOML: {err}",
            config_path.display()
        ))
    })?;
    let Some(entry) = doc
        .get_mut("providers")
        .and_then(Item::as_table_like_mut)
        .and_then(|p| p.get_mut("plugins"))
        .and_then(Item::as_table_like_mut)
        .and_then(|p| p.get_mut(id))
        .and_then(Item::as_table_like_mut)
    else {
        return Ok(false);
    };
    entry.insert("enabled", value(enabled));
    let rendered = doc.to_string();
    let _: toml::Table = rendered
        .parse()
        .map_err(|err| failed(format!("rendered TOML failed validation: {err}")))?;
    write_atomic(config_path, rendered.as_bytes())?;
    Ok(true)
}

fn ensure_implicit_table<'a>(parent: &'a mut Table, key: &str) -> Fallible<&'a mut Table> {
    if !parent.contains_key(key) {
        let mut table = Table::new();
        table.set_implicit(true);
        parent.insert(key, Item::Table(table));
    }
    parent
        .get_mut(key)
        .and_then(Item::as_table_mut)
        .ok_or_else(|| failed(format!("`{key}` in timbre.toml is not a table")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_exec(path: &Path, body: &[u8]) {
        std::fs::write(path, body).expect("bin");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
    }

    #[test]
    fn sync_preserves_comments_order_and_skips_backup_or_invalid_plugins() {
        let dir = std::env::temp_dir().join(format!("timbre-plugin-toml-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let bin = dir.join("provider-demo");
        make_exec(&bin, b"binary-v1");
        make_exec(&dir.join("provider-ytm-old"), b"backup-dash");
        make_exec(&dir.join("provider-ytm_old"), b"backup-under");
        make_exec(&dir.join("provider-ytm_bak"), b"backup-bak");
        make_exec(&dir.join("provider-123bad"), b"bad-digit");

        let cfg = dir.join("timbre.toml");
        let initial = "# Top operator comment\n[server]\ndata_dir = \"data\" # keep inline\n\n# Library section stays second\n[library]\nroots = []\n";
        std::fs::write(&cfg, initial).expect("cfg");

        let report = discover_plugin_binaries_detailed(std::slice::from_ref(&dir));
        assert_eq!(report.found.len(), 1);
        assert_eq!(report.found[0].0, "demo");
        assert_eq!(report.skipped.len(), 4);

        let first = sync_plugins_in_toml(&cfg, &report.found, false).expect("sync 1");
        assert_eq!(first.added, vec!["demo"]);
        let after_add = std::fs::read_to_string(&cfg).expect("read");
        assert!(after_add.contains("# Top operator comment"));
        assert!(after_add.contains("# keep inline"));
        assert!(after_add.contains("# Library section stays second"));
        assert!(after_add.find("[server]").unwrap() < after_add.find("[library]").unwrap());

        let second = sync_plugins_in_toml(&cfg, &report.found, false).expect("sync 2");
        assert_eq!(second.unchanged, vec!["demo"]);

        make_exec(&bin, b"binary-v2");
        let third = sync_plugins_in_toml(&cfg, &report.found, false).expect("sync 3");
        assert_eq!(third.updated, vec!["demo"]);

        assert!(set_plugin_enabled_in_toml(&cfg, "demo", false).expect("disable"));
        let after_toggle = std::fs::read_to_string(&cfg).expect("read cfg");
        assert!(after_toggle.contains("# Top operator comment"));
        assert!(after_toggle.contains("# keep inline"));
        assert!(after_toggle.contains("enabled = false"));
        assert!(!set_plugin_enabled_in_toml(&cfg, "missing", true).expect("missing"));

        let bad = render_synced_plugins_toml(initial, &[("ytm-old".to_owned(), bin)]);
        assert!(bad.is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
