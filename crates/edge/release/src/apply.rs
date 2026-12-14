//! The update steps shared by the server and the plugins: fetch a release's
//! checksum file and archive, verify, unpack, swap.

use crate::archive::{Entry, Format, unpack};
use crate::failures::ReleaseFailure;
use crate::github::ReleaseClient;
use crate::pins::{rewrite_pins, write_atomic};
use crate::platform::{archive_name, binary_name};
use crate::repo::Repo;
use crate::sums::{SUMS_FILE, Sums, hex};
use crate::swap::{Replaced, replace_file};
use crate::version::Version;
use std::path::{Path, PathBuf};
use timbre_edge_crypto::sha256;
use timbre_kernel::{Ctx, Fallible};

/// The unpacked archive of `repo` `version` for this platform. The archive
/// is checked against the release's `SHA256SUMS.txt` before a single entry
/// is read.
///
/// # Errors
/// Any lookup, checksum or archive failure.
pub fn fetch_verified(
    ctx: &Ctx,
    client: &ReleaseClient,
    repo: Repo,
    version: &Version,
) -> Fallible<Vec<Entry>> {
    let name = archive_name(repo, version)?;
    let sums = client.download(ctx, repo, version, SUMS_FILE)?;
    let sums = std::str::from_utf8(&sums)
        .map_err(|_| ReleaseFailure::Sums(format!("{SUMS_FILE} is not UTF-8")).boxed())?;
    let sums = Sums::parse(sums)?;
    if !sums.names().any(|listed| listed == name) {
        return Err(ReleaseFailure::Sums(format!("{name} is not listed in {SUMS_FILE}")).boxed());
    }
    let archive = client.download(ctx, repo, version, &name)?;
    sums.verify(ctx, &name, &archive)?;
    let format = Format::of(&name)
        .ok_or_else(|| ReleaseFailure::Archive(format!("{name} is no known archive")).boxed())?;
    unpack(format, &archive)
}

/// Replace the server executable at `exe` with the one in `entries`.
///
/// # Errors
/// `release.archive_refused` when the archive holds no server binary, any
/// swap failure.
pub fn install_server(ctx: &Ctx, entries: &[Entry], exe: &Path) -> Fallible<Replaced> {
    let wanted = binary_name("timbre");
    let entry = entries
        .iter()
        .find(|entry| entry.path == wanted)
        .ok_or_else(|| ReleaseFailure::Archive(format!("the archive holds no {wanted}")).boxed())?;
    replace_file(ctx, exe, &entry.bytes)
}

/// One configured plugin: its id, binary and pinned SHA-256.
#[derive(Clone, Debug)]
pub struct PluginPin {
    /// The plugin id, the key of its `[providers.plugins.<id>]` table.
    pub id: String,
    /// The configured binary path.
    pub binary: PathBuf,
    /// The configured pin.
    pub sha256: String,
}

/// The binary path of a `[providers.plugins.<id>]` table as the server
/// reads it: a relative path is taken from `config_dir`, the directory of
/// the config file, so the CLI and the service agree whatever their working
/// directories. Network shares and `\\?\` or `\\.\` device paths are
/// refused: an update writes and deletes files next to the binary.
///
/// # Errors
/// The reason, for the operator, when the path is refused.
pub fn plugin_binary(config_dir: Option<&Path>, raw: &str) -> Result<PathBuf, String> {
    let mut leading = raw.chars().take(2);
    let is_separator = |c: Option<char>| matches!(c, Some('/' | '\\'));
    if is_separator(leading.next()) && is_separator(leading.next()) {
        return Err(format!(
            "{raw} is a network or device path; plugins are updated only from a local disk"
        ));
    }
    let path = Path::new(raw);
    Ok(match config_dir {
        Some(dir) if path.is_relative() => dir.join(path),
        _ => path.to_path_buf(),
    })
}

/// Refuse to install a release older than the one the last update installed.
///
/// # Errors
/// `release.downgrade_refused` when `release` is older than `installed`.
pub fn refuse_downgrade(installed: Option<&Version>, release: &Version) -> Fallible {
    match installed {
        Some(installed) if release < installed => Err(ReleaseFailure::Downgrade(format!(
            "the latest release {release} is older than the installed {installed}"
        ))
        .boxed()),
        _ => Ok(()),
    }
}

/// What a plugin release means for the configured plugins.
#[derive(Debug, Default)]
pub struct PluginPlan {
    /// Plugins whose binary in the release differs: `(id, binary, new pin, bytes)`.
    pub changes: Vec<(String, PathBuf, String, Vec<u8>)>,
    /// Plugins already at the release's binary.
    pub current: Vec<String>,
    /// Plugins the release does not ship.
    pub absent: Vec<String>,
    /// Plugins whose configured binary is not a regular file: an update
    /// would create a file the service does not run.
    pub missing: Vec<String>,
}

/// Match the configured plugins with the release's `provider-*` binaries
/// by file name; ids come from the configuration and the archive, never
/// from a list in this build. A plugin is only planned for an update when
/// its configured binary exists as a regular file.
#[must_use]
pub fn plan_plugins(entries: &[Entry], plugins: &[PluginPin]) -> PluginPlan {
    let mut plan = PluginPlan::default();
    for plugin in plugins {
        let is_file = std::fs::symlink_metadata(&plugin.binary).is_ok_and(|meta| meta.is_file());
        if !is_file {
            plan.missing.push(plugin.id.clone());
            continue;
        }
        let file_name = plugin
            .binary
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| name.starts_with("provider-"));
        let entry = file_name.and_then(|name| entries.iter().find(|entry| entry.path == name));
        match entry {
            None => plan.absent.push(plugin.id.clone()),
            Some(entry) => {
                let pin = hex(&sha256(&entry.bytes));
                if pin.eq_ignore_ascii_case(plugin.sha256.trim().trim_start_matches("sha256:")) {
                    plan.current.push(plugin.id.clone());
                } else {
                    plan.changes.push((
                        plugin.id.clone(),
                        plugin.binary.clone(),
                        pin,
                        entry.bytes.clone(),
                    ));
                }
            }
        }
    }
    plan
}

/// Install `plan.changes` and pin them in the config at `config`. The new
/// config text is prepared first, so a file that cannot be rewritten stops
/// the update before any binary changes; a failed swap or write puts back
/// every binary already replaced.
///
/// # Errors
/// `release.pins_failed` or `release.install_failed`.
pub fn install_plugins(ctx: &Ctx, config: &Path, plan: &PluginPlan) -> Fallible {
    let text = std::fs::read_to_string(config)
        .map_err(|error| ReleaseFailure::Pins(format!("{}: {error}", config.display())).boxed())?;
    let pins: Vec<(String, String)> = plan
        .changes
        .iter()
        .map(|(id, _, pin, _)| (id.clone(), pin.clone()))
        .collect();
    let rewritten = rewrite_pins(&text, &pins)?;
    let mut done: Vec<Replaced> = Vec::new();
    let undo = |done: Vec<Replaced>| {
        for replaced in done.into_iter().rev() {
            let _ = replaced.undo();
        }
    };
    for (_, binary, _, bytes) in &plan.changes {
        match replace_file(ctx, binary, bytes) {
            Ok(replaced) => done.push(replaced),
            Err(failure) => {
                undo(done);
                return Err(failure);
            }
        }
    }
    if let Err(failure) = write_atomic(config, rewritten.as_bytes()) {
        undo(done);
        return Err(failure);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
