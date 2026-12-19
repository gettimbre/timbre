//! Pre-scan of a file's `ID3v2` tags, before a parser allocates from them.

use std::io::{Read, Seek, SeekFrom};

use crate::Container;
use crate::limits::MAX_TOTAL_PICTURE_BYTES;
use crate::payload::{MAX_LEADING_TAGS, at};

const V3_COMPRESSED: u8 = 0x80;
const V3_ENCRYPTED: u8 = 0x40;
const V4_COMPRESSED: u8 = 0x08;
const V4_ENCRYPTED: u8 = 0x04;
/// Chunks or atoms walked while scanning container headers.
const MAX_CHUNKS: usize = 1024;
const MAX_BLOCKS: usize = 4096;
const FLAC_BLOCK_PICTURE: u8 = 6;

/// Whether this file's `ID3v2` tag must not be decoded. `WAV` and `AIFF`
/// carry it in a chunk, every other container at offset zero.
pub(crate) fn rejects_tags(reader: &mut (impl Read + Seek), container: Container) -> bool {
    match container {
        Container::Wav => chunked(reader, *b"RIFF", u32::from_le_bytes),
        Container::Aiff => chunked(reader, *b"FORM", u32::from_be_bytes),
        _ => unsafe_id3v2(reader, 0),
    }
}

/// Whether the `ID3v2` tag at `start` holds a frame that must not be decoded,
/// or is too large to walk at all.
///
/// A compressed frame expands to a size the frame header does not bound, so a
/// 49 KiB file can ask for tens of megabytes; an encrypted frame is opaque.
/// An oversized tag is skipped whole: the audio is still read, without tags.
pub(crate) fn unsafe_id3v2(reader: &mut (impl Read + Seek), start: u64) -> bool {
    let Ok([b'I', b'D', b'3', version, _, flags, a, b, c, d]) = at::<10>(reader, start) else {
        return false;
    };
    if [a, b, c, d].iter().any(|&part| part >= 128) {
        return false;
    }
    let size = [a, b, c, d]
        .into_iter()
        .fold(0u64, |size, part| (size << 7) | u64::from(part));
    if size.saturating_add(10) > MAX_LEADING_TAGS {
        return true;
    }
    if version < 3 {
        // ID3v2.2 frames carry no flags at all, so nothing can be compressed.
        return false;
    }
    let end = start + 10 + size;
    let mut offset = start + 10 + extended_header(reader, version, flags, start);
    while offset + 10 <= end {
        let Ok([i0, i1, i2, i3, s0, s1, s2, s3, _, frame_flags]) = at::<10>(reader, offset) else {
            return false;
        };
        if [i0, i1, i2, i3] == [0, 0, 0, 0] {
            return false;
        }
        let (compressed, encrypted) = if version >= 4 {
            (V4_COMPRESSED, V4_ENCRYPTED)
        } else {
            (V3_COMPRESSED, V3_ENCRYPTED)
        };
        if frame_flags & (compressed | encrypted) != 0 {
            return true;
        }
        let frame = if version >= 4 && [s0, s1, s2, s3].iter().all(|&part| part < 128) {
            [s0, s1, s2, s3]
                .into_iter()
                .fold(0u64, |size, part| (size << 7) | u64::from(part))
        } else {
            u64::from(u32::from_be_bytes([s0, s1, s2, s3]))
        };
        let Some(next) = offset
            .checked_add(10)
            .and_then(|next| next.checked_add(frame))
        else {
            return false;
        };
        offset = next;
    }
    false
}

fn extended_header(reader: &mut (impl Read + Seek), version: u8, flags: u8, start: u64) -> u64 {
    if flags & 0x40 == 0 {
        return 0;
    }
    let Ok(bytes) = at::<4>(reader, start + 10) else {
        return 0;
    };
    if version >= 4 {
        // The v2.4 extended header size is syncsafe and counts itself.
        bytes
            .into_iter()
            .fold(0u64, |size, part| (size << 7) | u64::from(part))
    } else {
        u64::from(u32::from_be_bytes(bytes)) + 4
    }
}

/// Walk a RIFF or IFF container's chunks and guard the `ID3 ` chunk it
/// carries: the tag is at a chunk offset, not at the start of the file.
fn chunked(reader: &mut (impl Read + Seek), form: [u8; 4], size: fn([u8; 4]) -> u32) -> bool {
    let Ok(header) = at::<12>(reader, 0) else {
        return false;
    };
    if !header.starts_with(&form) {
        return false;
    }
    let mut offset = 12;
    for _ in 0..MAX_CHUNKS {
        let Ok(chunk) = at::<8>(reader, offset) else {
            return false;
        };
        let (id, length) = chunk.split_at(4);
        let Ok(length) = <[u8; 4]>::try_from(length) else {
            return false;
        };
        let length = u64::from(size(length));
        if id.eq_ignore_ascii_case(b"id3 ") && unsafe_id3v2(reader, offset + 8) {
            return true;
        }
        let Some(next) = offset
            .checked_add(8)
            .and_then(|next| next.checked_add(length))
            .map(|next| next + (next % 2))
        else {
            return false;
        };
        offset = next;
    }
    false
}

/// Whether declared picture payloads exceed [`MAX_TOTAL_PICTURE_BYTES`],
/// determined strictly from container/frame headers without reading image data.
pub(crate) fn exceeds_picture_budget(
    reader: &mut (impl Read + Seek),
    container: Container,
) -> bool {
    let budget = u64::try_from(MAX_TOTAL_PICTURE_BYTES).unwrap_or(u64::MAX);
    match container {
        Container::Flac => flac_picture_bytes(reader) > budget,
        Container::Mp4 => mp4_picture_bytes(reader) > budget,
        Container::Wav => chunked_picture_bytes(reader, *b"RIFF", u32::from_le_bytes) > budget,
        Container::Aiff => chunked_picture_bytes(reader, *b"FORM", u32::from_be_bytes) > budget,
        Container::Mpeg => id3v2_picture_bytes(reader, 0).0 > budget,
        _ => false,
    }
}

fn id3v2_picture_bytes(reader: &mut (impl Read + Seek), start: u64) -> (u64, u64) {
    let Ok([b'I', b'D', b'3', version, _, flags, a, b, c, d]) = at::<10>(reader, start) else {
        return (0, 0);
    };
    if [a, b, c, d].iter().any(|&part| part >= 128) {
        return (0, 0);
    }
    let size = syncsafe([a, b, c, d]);
    let end = start.saturating_add(10).saturating_add(size);
    let mut offset = start + 10 + extended_header(reader, version, flags, start);
    let mut total = 0u64;
    for _ in 0..MAX_BLOCKS {
        if version < 3 {
            if offset + 6 > end {
                break;
            }
            let Ok([i0, i1, i2, s0, s1, s2]) = at::<6>(reader, offset) else {
                break;
            };
            if [i0, i1, i2] == [0, 0, 0] {
                break;
            }
            let frame = u64::from(u32::from_be_bytes([0, s0, s1, s2]));
            if [i0, i1, i2] == *b"PIC" {
                total = total.saturating_add(frame);
            }
            let Some(next) = offset.checked_add(6).and_then(|n| n.checked_add(frame)) else {
                break;
            };
            offset = next;
        } else {
            if offset + 10 > end {
                break;
            }
            let Ok([i0, i1, i2, i3, s0, s1, s2, s3, _, _]) = at::<10>(reader, offset) else {
                break;
            };
            if [i0, i1, i2, i3] == [0, 0, 0, 0] {
                break;
            }
            let frame = if version >= 4 && [s0, s1, s2, s3].iter().all(|&p| p < 128) {
                syncsafe([s0, s1, s2, s3])
            } else {
                u64::from(u32::from_be_bytes([s0, s1, s2, s3]))
            };
            if [i0, i1, i2, i3] == *b"APIC" {
                total = total.saturating_add(frame);
            }
            let Some(next) = offset.checked_add(10).and_then(|n| n.checked_add(frame)) else {
                break;
            };
            offset = next;
        }
    }
    (total, end)
}

fn syncsafe(bytes: [u8; 4]) -> u64 {
    bytes
        .into_iter()
        .fold(0u64, |acc, part| (acc << 7) | u64::from(part))
}

fn flac_picture_bytes(reader: &mut (impl Read + Seek)) -> u64 {
    let (mut total, after_id3) = id3v2_picture_bytes(reader, 0);
    let mut offset = after_id3;
    let Ok(magic) = at::<4>(reader, offset) else {
        return total;
    };
    if magic != *b"fLaC" {
        return total;
    }
    offset += 4;
    for _ in 0..MAX_BLOCKS {
        let Ok([flags_type, s0, s1, s2]) = at::<4>(reader, offset) else {
            break;
        };
        let is_last = flags_type & 0x80 != 0;
        let block_type = flags_type & 0x7F;
        let len = u64::from(u32::from_be_bytes([0, s0, s1, s2]));
        if block_type == FLAC_BLOCK_PICTURE {
            total = total.saturating_add(len);
        }
        let Some(next) = offset.checked_add(4).and_then(|n| n.checked_add(len)) else {
            break;
        };
        offset = next;
        if is_last {
            break;
        }
    }
    total
}

fn chunked_picture_bytes(
    reader: &mut (impl Read + Seek),
    form: [u8; 4],
    size: fn([u8; 4]) -> u32,
) -> u64 {
    let Ok(header) = at::<12>(reader, 0) else {
        return 0;
    };
    if !header.starts_with(&form) {
        return 0;
    }
    let mut offset = 12;
    let mut total = 0u64;
    for _ in 0..MAX_CHUNKS {
        let Ok(chunk) = at::<8>(reader, offset) else {
            break;
        };
        let (id, length) = chunk.split_at(4);
        let Ok(length) = <[u8; 4]>::try_from(length) else {
            break;
        };
        let length = u64::from(size(length));
        if id.eq_ignore_ascii_case(b"id3 ") {
            total = total.saturating_add(id3v2_picture_bytes(reader, offset + 8).0);
        }
        let Some(next) = offset
            .checked_add(8)
            .and_then(|n| n.checked_add(length))
            .map(|n| n + (n % 2))
        else {
            break;
        };
        offset = next;
    }
    total
}

fn mp4_picture_bytes(reader: &mut (impl Read + Seek)) -> u64 {
    let Ok(file_len) = reader.seek(SeekFrom::End(0)) else {
        return 0;
    };
    mp4_walk(reader, 0, file_len, 0)
}

fn mp4_walk(reader: &mut (impl Read + Seek), start: u64, end: u64, depth: usize) -> u64 {
    let mut offset = start;
    let mut total = 0u64;
    for _ in 0..MAX_BLOCKS {
        if offset.saturating_add(8) > end {
            break;
        }
        let Ok(hdr) = at::<8>(reader, offset) else {
            break;
        };
        let raw_size = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let kind = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (header_len, atom_size) = if raw_size == 1 {
            let Ok(ext) = at::<8>(reader, offset + 8) else {
                break;
            };
            (16u64, u64::from_be_bytes(ext))
        } else if raw_size == 0 {
            (8u64, end.saturating_sub(offset))
        } else {
            (8u64, u64::from(raw_size))
        };
        if atom_size < header_len {
            break;
        }
        let Some(atom_end) = offset.checked_add(atom_size).map(|n| n.min(end)) else {
            break;
        };
        let body = offset + header_len;
        let expected = match depth {
            0 => *b"moov",
            1 => *b"udta",
            2 => *b"meta",
            3 => *b"ilst",
            _ => *b"covr",
        };
        if kind == expected {
            total = match depth {
                // `meta` is a FullBox with 4 bytes of version+flags before its children.
                2 => total.saturating_add(mp4_walk(reader, body.saturating_add(4), atom_end, 3)),
                4 => total.saturating_add(atom_end.saturating_sub(body)),
                _ => total.saturating_add(mp4_walk(reader, body, atom_end, depth + 1)),
            };
        }
        if atom_end <= offset {
            break;
        }
        offset = atom_end;
    }
    total
}

#[cfg(test)]
#[path = "guard_tests.rs"]
mod tests;
