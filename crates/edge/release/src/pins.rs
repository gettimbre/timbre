//! Rewriting plugin pins in `timbre.toml`.
//!
//! Only the characters between the quotes of each `sha256 = "..."` line under
//! `[providers.plugins.<id>]` change; every other byte of the file stays as
//! the operator wrote it. The edit is then proven: both texts are parsed and
//! the new one must equal the old one with exactly those values set. A file
//! the line editor misreads (a pin inside a multi-line string, an inline
//! table, a dotted key) fails that proof and is left alone.

use crate::failures::ReleaseFailure;
use std::io::Write as _;
use std::path::Path;
use timbre_kernel::Fallible;

fn failed(reason: impl Into<String>) -> Box<dyn timbre_kernel::Failure> {
    ReleaseFailure::Pins(reason.into()).boxed()
}

fn is_pin(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `text` with the `sha256` of each `(plugin id, new pin)` replaced. Each
/// new pin must be 64 lowercase hex digits.
///
/// # Errors
/// `release.pins_failed` when a pin is malformed, a plugin's `sha256` line
/// is not found exactly once, or the result is not the same document with
/// only those values changed.
pub fn rewrite_pins(text: &str, pins: &[(String, String)]) -> Fallible<String> {
    if let Some((id, _)) = pins.iter().find(|(_, pin)| !is_pin(pin)) {
        return Err(failed(format!("the new pin of {id} is not a SHA-256")));
    }
    let mut out = String::with_capacity(text.len());
    let mut table: Option<usize> = None;
    let mut replaced = vec![0_usize; pins.len()];
    for line in text.split_inclusive('\n') {
        if let Some(path) = table_header(line) {
            table = match path.as_slice() {
                [providers, plugins, id] if providers == "providers" && plugins == "plugins" => {
                    pins.iter().position(|(pin_id, _)| pin_id == id)
                }
                _ => None,
            };
            out.push_str(line);
            continue;
        }
        let edited = table.and_then(|index| {
            let (_, pin) = pins.get(index)?;
            let edited = replace_value(line, pin)?;
            if let Some(count) = replaced.get_mut(index) {
                *count += 1;
            }
            Some(edited)
        });
        out.push_str(edited.as_deref().unwrap_or(line));
    }
    for ((id, _), count) in pins.iter().zip(&replaced) {
        if *count != 1 {
            return Err(failed(format!(
                "found {count} `sha256` lines under [providers.plugins.{id}]"
            )));
        }
    }
    prove(text, &out, pins)?;
    Ok(out)
}

/// The dotted path of a `[table]` header line, keys unquoted; `None` for
/// any other line, `[[array]]` headers included.
fn table_header(line: &str) -> Option<Vec<String>> {
    let trimmed = line.trim();
    let inner = trimmed.strip_prefix('[')?;
    if inner.starts_with('[') {
        return Some(Vec::new());
    }
    let end = inner.find(']')?;
    let rest = inner.get(end + 1..)?.trim();
    if !(rest.is_empty() || rest.starts_with('#')) {
        return None;
    }
    let keys = inner.get(..end)?;
    Some(
        keys.split('.')
            .map(|key| key.trim().trim_matches(['"', '\'']).to_owned())
            .collect(),
    )
}

/// `line` with the quoted value of a `sha256 = "..."` assignment replaced by
/// `pin`, or `None` when the line is something else.
fn replace_value(line: &str, pin: &str) -> Option<String> {
    let start = line.len() - line.trim_start().len();
    let rest = line.get(start..)?;
    let key_end = rest.find(|c: char| c == '=' || c.is_whitespace())?;
    let key = rest.get(..key_end)?.trim_matches(['"', '\'']);
    if key != "sha256" {
        return None;
    }
    let after_key = rest.get(key_end..)?;
    let equals = after_key.find('=')?;
    if !after_key.get(..equals)?.trim().is_empty() {
        return None;
    }
    let value_part = after_key.get(equals + 1..)?;
    let quote_at = value_part.find(['"', '\''])?;
    if !value_part.get(..quote_at)?.trim().is_empty() {
        return None;
    }
    let quote = value_part.get(quote_at..=quote_at)?;
    let body = value_part.get(quote_at + 1..)?;
    let close = body.find(quote)?;
    let open_at = start + key_end + equals + 1 + quote_at + 1;
    let close_at = open_at + close;
    Some(format!(
        "{}{pin}{}",
        line.get(..open_at)?,
        line.get(close_at..)?
    ))
}

fn prove(before: &str, after: &str, pins: &[(String, String)]) -> Fallible {
    let parse = |text: &str| {
        text.parse::<toml::Table>()
            .map_err(|error| failed(format!("the config does not parse: {error}")))
    };
    let mut expected = parse(before)?;
    let actual = parse(after)?;
    for (id, pin) in pins {
        let slot = expected
            .get_mut("providers")
            .and_then(|value| value.get_mut("plugins"))
            .and_then(|value| value.get_mut(id.as_str()))
            .and_then(|value| value.get_mut("sha256"))
            .ok_or_else(|| failed(format!("no sha256 for plugin {id} in the config")))?;
        *slot = toml::Value::String(pin.clone());
    }
    if expected == actual {
        Ok(())
    } else {
        Err(failed(
            "the edit would change more than the plugin pins; update them by hand",
        ))
    }
}

/// Replace `path` with `bytes` in one rename: a reader sees the old file or
/// the new one, never a mix. The new file keeps the old one's permissions,
/// and on Unix its owner and group. A symlink is refused, because the
/// rename would replace the link itself.
///
/// # Errors
/// `release.pins_failed` when the file is a symlink or cannot be written.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Fallible {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| failed(format!("{}: {error}", path.display())))?;
    if metadata.file_type().is_symlink() {
        return Err(failed(format!(
            "{} is a symlink; update the pins by hand",
            path.display()
        )));
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| failed(format!("{} has no usable file name", path.display())))?;
    let temporary = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let written = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        crate::owner::keep(&file, &metadata)?;
        drop(file);
        std::fs::rename(&temporary, path)
    })();
    written.map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        failed(format!("could not write {}: {error}", path.display()))
    })
}

#[cfg(test)]
mod tests;
