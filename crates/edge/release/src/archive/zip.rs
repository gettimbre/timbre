//! A zip reader for what the release workflows write: stored and deflated
//! entries listed in a central directory, no encryption, no zip64, no
//! multi-disk archives. Each entry's CRC-32 and size are checked.

use super::{Entry, MAX_ENTRIES, MAX_UNPACKED, refused, safe_path};
use flate2::Crc;
use flate2::read::DeflateDecoder;
use std::io::Read as _;
use timbre_kernel::Fallible;

const END_SIGNATURE: u32 = 0x0605_4b50;
const CENTRAL_SIGNATURE: u32 = 0x0201_4b50;
const LOCAL_SIGNATURE: u32 = 0x0403_4b50;
const END_LENGTH: usize = 22;
const CENTRAL_LENGTH: usize = 46;
const LOCAL_LENGTH: usize = 30;
/// The end record sits within its own length plus the longest comment.
const END_SEARCH: usize = END_LENGTH + 0xFFFF;
const HOST_UNIX: u16 = 3;
const UNIX_TYPE_MASK: u32 = 0o170_000;
const UNIX_REGULAR: u32 = 0o100_000;
const UNIX_DIRECTORY: u32 = 0o040_000;
const FLAG_ENCRYPTED: u16 = 1;
const METHOD_STORED: u16 = 0;
const METHOD_DEFLATED: u16 = 8;

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    let pair = bytes.get(at..at.checked_add(2)?)?;
    Some(u16::from_le_bytes(pair.try_into().ok()?))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    let quad = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes(quad.try_into().ok()?))
}

fn usize_at32(bytes: &[u8], at: usize) -> Option<usize> {
    u32_at(bytes, at).and_then(|value| usize::try_from(value).ok())
}

fn usize_at16(bytes: &[u8], at: usize) -> Option<usize> {
    u16_at(bytes, at).map(usize::from)
}

fn truncated() -> Box<dyn timbre_kernel::Failure> {
    refused("the zip archive is truncated or malformed")
}

/// Every regular file of a zip archive.
pub(super) fn unpack(bytes: &[u8]) -> Fallible<Vec<Entry>> {
    let end = find_end(bytes)?;
    let disk = u16_at(bytes, end + 4).ok_or_else(truncated)?;
    let directory_disk = u16_at(bytes, end + 6).ok_or_else(truncated)?;
    let count = u16_at(bytes, end + 10).ok_or_else(truncated)?;
    let directory_size = u32_at(bytes, end + 12).ok_or_else(truncated)?;
    let directory_offset = u32_at(bytes, end + 16).ok_or_else(truncated)?;
    if disk != 0 || directory_disk != 0 {
        return Err(refused("multi-disk zip archives are not supported"));
    }
    if count == u16::MAX || directory_size == u32::MAX || directory_offset == u32::MAX {
        return Err(refused("zip64 archives are not supported"));
    }
    if usize::from(count) > MAX_ENTRIES {
        return Err(refused("too many entries"));
    }
    let mut at = usize::try_from(directory_offset).map_err(|_| truncated())?;
    let mut out = Vec::new();
    let mut total: u64 = 0;
    for _ in 0..count {
        let header = CentralHeader::read(bytes, at)?;
        at = header.next;
        let path = safe_path(&header.name)?;
        if header.is_directory() {
            continue;
        }
        if !header.is_regular() {
            return Err(refused(format!("{path} is not a regular file")));
        }
        if header.flags & FLAG_ENCRYPTED != 0 {
            return Err(refused(format!("{path} is encrypted")));
        }
        total = total.saturating_add(u64::from(header.size));
        if total > MAX_UNPACKED {
            return Err(refused("the archive unpacks too large"));
        }
        let contents = header.contents(bytes, &path)?;
        out.push(Entry {
            path,
            bytes: contents,
        });
    }
    Ok(out)
}

fn find_end(bytes: &[u8]) -> Fallible<usize> {
    let last = bytes.len().checked_sub(END_LENGTH).ok_or_else(truncated)?;
    let first = last.saturating_sub(END_SEARCH);
    (first..=last)
        .rev()
        .find(|&at| u32_at(bytes, at) == Some(END_SIGNATURE))
        .ok_or_else(|| refused("no zip end record"))
}

struct CentralHeader {
    host: u16,
    flags: u16,
    method: u16,
    crc: u32,
    compressed: usize,
    size: u32,
    external: u32,
    local: usize,
    name: String,
    next: usize,
}

impl CentralHeader {
    fn read(bytes: &[u8], at: usize) -> Fallible<Self> {
        if u32_at(bytes, at) != Some(CENTRAL_SIGNATURE) {
            return Err(truncated());
        }
        let field16 = |offset: usize| u16_at(bytes, at + offset).ok_or_else(truncated);
        let field32 = |offset: usize| u32_at(bytes, at + offset).ok_or_else(truncated);
        let name_length = usize_at16(bytes, at + 28).ok_or_else(truncated)?;
        let extra_length = usize_at16(bytes, at + 30).ok_or_else(truncated)?;
        let comment_length = usize_at16(bytes, at + 32).ok_or_else(truncated)?;
        let name_start = at + CENTRAL_LENGTH;
        let name = bytes
            .get(name_start..name_start + name_length)
            .ok_or_else(truncated)?;
        let name =
            String::from_utf8(name.to_vec()).map_err(|_| refused("an entry name is not UTF-8"))?;
        Ok(Self {
            host: field16(4)? >> 8,
            flags: field16(8)?,
            method: field16(10)?,
            crc: field32(16)?,
            compressed: usize_at32(bytes, at + 20).ok_or_else(truncated)?,
            size: field32(24)?,
            external: field32(38)?,
            local: usize_at32(bytes, at + 42).ok_or_else(truncated)?,
            name,
            next: name_start + name_length + extra_length + comment_length,
        })
    }

    fn unix_type(&self) -> Option<u32> {
        (self.host == HOST_UNIX).then_some((self.external >> 16) & UNIX_TYPE_MASK)
    }

    fn is_directory(&self) -> bool {
        self.name.ends_with('/') || self.unix_type() == Some(UNIX_DIRECTORY)
    }

    /// A zip made on Windows carries no file type; one made on Unix must
    /// say "regular file" or nothing, never a link or a device.
    fn is_regular(&self) -> bool {
        matches!(self.unix_type(), None | Some(0 | UNIX_REGULAR))
    }

    fn contents(&self, bytes: &[u8], path: &str) -> Fallible<Vec<u8>> {
        if u32_at(bytes, self.local) != Some(LOCAL_SIGNATURE) {
            return Err(truncated());
        }
        let name_length = usize_at16(bytes, self.local + 26).ok_or_else(truncated)?;
        let extra_length = usize_at16(bytes, self.local + 28).ok_or_else(truncated)?;
        let start = self.local + LOCAL_LENGTH + name_length + extra_length;
        let data = bytes
            .get(start..start.checked_add(self.compressed).ok_or_else(truncated)?)
            .ok_or_else(truncated)?;
        let expected = usize::try_from(self.size).map_err(|_| truncated())?;
        let contents = match self.method {
            METHOD_STORED => data.to_vec(),
            METHOD_DEFLATED => {
                let mut out =
                    Vec::with_capacity(crate::archive::preallocation(u64::from(self.size)));
                DeflateDecoder::new(data)
                    .take(u64::from(self.size).saturating_add(1))
                    .read_to_end(&mut out)
                    .map_err(|error| refused(format!("{path} does not inflate: {error}")))?;
                out
            }
            other => {
                return Err(refused(format!("{path} uses compression method {other}")));
            }
        };
        if contents.len() != expected {
            return Err(refused(format!("{path} is not the size its header states")));
        }
        let mut crc = Crc::new();
        crc.update(&contents);
        if crc.sum() != self.crc {
            return Err(refused(format!("{path} fails its CRC-32")));
        }
        Ok(contents)
    }
}
