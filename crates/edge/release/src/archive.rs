//! Unpacking release archives into memory. Every entry is checked before
//! any is returned: an absolute path, a `..` component, a drive or stream
//! name, a link or a device refuses the whole archive, so a crafted archive
//! cannot name a file outside the place it is meant for.

mod zip;

use crate::failures::ReleaseFailure;
use flate2::read::GzDecoder;
use std::io::Read as _;
use timbre_kernel::Fallible;

/// The most bytes all entries of one archive may unpack to.
pub(crate) const MAX_UNPACKED: u64 = 512 * 1024 * 1024;
/// The most entries one archive may hold.
pub(crate) const MAX_ENTRIES: usize = 4096;
/// The most an entry reserves up front: its declared size is the archive's
/// word, so anything past this grows only as bytes really arrive.
const MAX_PREALLOCATION: u64 = 16 * 1024 * 1024;

pub(crate) fn preallocation(declared: u64) -> usize {
    usize::try_from(declared.min(MAX_PREALLOCATION)).unwrap_or(0)
}

/// The archive formats the release workflows publish.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// `.zip` (Windows).
    Zip,
    /// `.tar.gz` (Linux, macOS).
    TarGz,
}

impl Format {
    /// The format an asset name declares, `None` for neither.
    #[must_use]
    pub fn of(name: &str) -> Option<Self> {
        if std::path::Path::new(name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
        {
            Some(Self::Zip)
        } else if name.ends_with(".tar.gz") {
            Some(Self::TarGz)
        } else {
            None
        }
    }
}

/// One regular file of an archive.
#[derive(Debug)]
pub struct Entry {
    /// The entry's path inside the archive, `/`-separated, checked safe.
    pub path: String,
    /// The file's contents.
    pub bytes: Vec<u8>,
}

/// Every regular file of `bytes`; directories are skipped.
///
/// # Errors
/// `release.archive_refused` for a malformed archive or any unsafe entry.
pub fn unpack(format: Format, bytes: &[u8]) -> Fallible<Vec<Entry>> {
    let entries = match format {
        Format::Zip => zip::unpack(bytes)?,
        Format::TarGz => unpack_tar_gz(bytes)?,
    };
    for (index, entry) in entries.iter().enumerate() {
        if entries
            .iter()
            .skip(index + 1)
            .any(|other| other.path.eq_ignore_ascii_case(&entry.path))
        {
            return Err(refused(format!("{} appears twice", entry.path)));
        }
    }
    Ok(entries)
}

pub(crate) fn refused(reason: impl Into<String>) -> Box<dyn timbre_kernel::Failure> {
    ReleaseFailure::Archive(reason.into()).boxed()
}

/// The normalized relative path of an entry named `raw`, or a refusal.
/// Backslashes count as separators, because Windows reads them as such.
pub(crate) fn safe_path(raw: &str) -> Fallible<String> {
    let unsafe_entry = || refused(format!("unsafe entry path {raw:?}"));
    if raw.is_empty()
        || raw.starts_with(['/', '\\'])
        || raw.bytes().any(|b| b == 0 || b.is_ascii_control())
    {
        return Err(unsafe_entry());
    }
    let mut parts = Vec::new();
    for part in raw.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => return Err(unsafe_entry()),
            // `C:` is a drive and `name:stream` an NTFS stream on Windows.
            _ if part.contains(':') => return Err(unsafe_entry()),
            _ => parts.push(part),
        }
    }
    if parts.is_empty() {
        return Err(unsafe_entry());
    }
    Ok(parts.join("/"))
}

fn unpack_tar_gz(bytes: &[u8]) -> Fallible<Vec<Entry>> {
    let decoder = GzDecoder::new(bytes).take(MAX_UNPACKED.saturating_add(1));
    let mut archive = tar::Archive::new(decoder);
    let mut out = Vec::new();
    let mut total: u64 = 0;
    let entries = archive
        .entries()
        .map_err(|error| refused(format!("unreadable tar.gz: {error}")))?;
    for entry in entries {
        let mut entry = entry.map_err(|error| refused(format!("unreadable tar entry: {error}")))?;
        let kind = entry.header().entry_type();
        if kind == tar::EntryType::XGlobalHeader {
            continue;
        }
        let raw = String::from_utf8(entry.path_bytes().into_owned())
            .map_err(|_| refused("an entry path is not UTF-8"))?;
        let path = safe_path(&raw)?;
        if kind.is_dir() {
            continue;
        }
        if !(kind.is_file() || kind == tar::EntryType::Continuous) {
            return Err(refused(format!("{path} is not a regular file")));
        }
        if out.len() >= MAX_ENTRIES {
            return Err(refused("too many entries"));
        }
        let size = entry.size();
        total = total.saturating_add(size);
        if total > MAX_UNPACKED {
            return Err(refused("the archive unpacks too large"));
        }
        let mut contents = Vec::with_capacity(preallocation(size));
        entry
            .read_to_end(&mut contents)
            .map_err(|error| refused(format!("unreadable entry {path}: {error}")))?;
        out.push(Entry {
            path,
            bytes: contents,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
