use std::io::{Cursor, Read, Seek, SeekFrom};

use crate::Container;

fn tag(version: u8, frame_flags: u8) -> Vec<u8> {
    let mut bytes = vec![b'I', b'D', b'3', version, 0, 0, 0, 0, 0, 20];
    bytes.extend_from_slice(b"TIT2");
    bytes.extend_from_slice(&[0, 0, 0, 4, 0, frame_flags]);
    bytes.extend_from_slice(&[0, b'a', b'b', b'c']);
    bytes
}

/// A `WAV` file whose single `ID3 ` chunk holds `tag`.
fn wav(tag: &[u8]) -> Vec<u8> {
    let mut bytes = b"RIFF".to_vec();
    bytes.extend_from_slice(&u32::try_from(tag.len() + 12).unwrap().to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&0u32.to_le_bytes());
    bytes.extend_from_slice(b"id3 ");
    bytes.extend_from_slice(&u32::try_from(tag.len()).unwrap().to_le_bytes());
    bytes.extend_from_slice(tag);
    bytes
}

struct SparseReader {
    total: u64,
    pos: u64,
    patches: Vec<(u64, Vec<u8>)>,
}

impl Read for SparseReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let mut n = 0;
        for slot in out.iter_mut() {
            if self.pos >= self.total {
                break;
            }
            let mut b = 0u8;
            for (at, data) in &self.patches {
                let end = at + u64::try_from(data.len()).unwrap();
                if self.pos >= *at && self.pos < end {
                    b = data[usize::try_from(self.pos - at).unwrap()];
                    break;
                }
            }
            *slot = b;
            self.pos += 1;
            n += 1;
        }
        Ok(n)
    }
}

impl Seek for SparseReader {
    fn seek(&mut self, style: SeekFrom) -> std::io::Result<u64> {
        let next = match style {
            SeekFrom::Start(n) => n,
            SeekFrom::Current(d) => u64::try_from(i128::from(self.pos) + i128::from(d)).unwrap(),
            SeekFrom::End(d) => u64::try_from(i128::from(self.total) + i128::from(d)).unwrap(),
        };
        self.pos = next;
        Ok(next)
    }
}

fn minimal_streaminfo() -> Vec<u8> {
    // 34-byte STREAMINFO: 44100 Hz, 2 ch, 16 bps, 0 samples.
    let mut info = vec![0u8; 34];
    info[0..2].copy_from_slice(&4096u16.to_be_bytes());
    info[2..4].copy_from_slice(&4096u16.to_be_bytes());
    // 44100 Hz (20 bits), 1 (channels-1, 3 bits), 15 (bps-1, 5 bits), 0 samples (36 bits).
    let sr = 44100u64;
    let packed = (sr << 44) | (1u64 << 41) | (15u64 << 36);
    info[10..18].copy_from_slice(&packed.to_be_bytes());
    info
}

#[test]
fn a_plain_frame_is_safe() {
    let bytes = tag(3, 0);
    assert!(!super::unsafe_id3v2(&mut Cursor::new(bytes), 0));
}

#[test]
fn a_compressed_v3_frame_is_rejected() {
    let bytes = tag(3, 0x80);
    assert!(super::unsafe_id3v2(&mut Cursor::new(bytes), 0));
}

#[test]
fn a_compressed_v4_frame_is_rejected() {
    let bytes = tag(4, 0x08);
    assert!(super::unsafe_id3v2(&mut Cursor::new(bytes), 0));
}

#[test]
fn a_file_without_a_tag_is_safe() {
    let bytes = b"RIFF0000WAVE".to_vec();
    assert!(!super::unsafe_id3v2(&mut Cursor::new(bytes), 0));
}

#[test]
fn a_compressed_frame_in_a_wav_chunk_is_rejected() {
    let safe = wav(&tag(3, 0));
    assert!(!super::rejects_tags(&mut Cursor::new(safe), Container::Wav));
    let hostile = wav(&tag(3, 0x80));
    assert!(super::rejects_tags(
        &mut Cursor::new(hostile),
        Container::Wav
    ));
}

#[test]
fn a_tag_over_the_leading_limit_is_rejected_without_being_read() {
    // 18 MiB of declared size, ten bytes of file: nothing is read.
    let header = vec![b'I', b'D', b'3', 3, 0, 0, 0x09, 0, 0, 0];
    assert!(super::unsafe_id3v2(&mut Cursor::new(header), 0));
}

#[test]
fn header_only_flac_three_12mib_pictures_exceeds_budget() {
    let twelve_mib = 12u32 * 1024 * 1024;
    let s = twelve_mib.to_be_bytes();
    let step = 4 + u64::from(twelve_mib);
    let mut sparse = SparseReader {
        total: 4 + 3 * step,
        pos: 0,
        patches: vec![
            (0, b"fLaC".to_vec()),
            (4, vec![6, s[1], s[2], s[3]]),
            (4 + step, vec![6, s[1], s[2], s[3]]),
            (4 + 2 * step, vec![0x80 | 6, s[1], s[2], s[3]]),
        ],
    };
    assert!(super::exceeds_picture_budget(&mut sparse, Container::Flac));
}

#[test]
fn header_only_id3v2_and_mp4_exceed_picture_budget() {
    let mib18 = 18u32 * 1024 * 1024;
    let body = 2 * (10 + u64::from(mib18));
    let enc = |v: u64| {
        [
            u8::try_from((v >> 21) & 0x7F).unwrap(),
            u8::try_from((v >> 14) & 0x7F).unwrap(),
            u8::try_from((v >> 7) & 0x7F).unwrap(),
            u8::try_from(v & 0x7F).unwrap(),
        ]
    };
    let mut id3_hdr = vec![b'I', b'D', b'3', 3, 0, 0];
    id3_hdr.extend_from_slice(&enc(body));
    let mut apic = b"APIC".to_vec();
    apic.extend_from_slice(&mib18.to_be_bytes());
    apic.extend_from_slice(&[0, 0]);
    let mut id3 = SparseReader {
        total: 10 + body,
        pos: 0,
        patches: vec![
            (0, id3_hdr),
            (10, apic.clone()),
            (10 + 10 + u64::from(mib18), apic),
        ],
    };
    assert!(super::exceeds_picture_budget(&mut id3, Container::Mpeg));

    let covr_size = 8 + 36u32 * 1024 * 1024;
    let ilst_size = 8 + covr_size;
    let meta_size = 8 + 4 + ilst_size;
    let udta_size = 8 + meta_size;
    let moov_size = 8 + udta_size;
    let atom = |sz: u32, kind: [u8; 4]| {
        let mut v = sz.to_be_bytes().to_vec();
        v.extend_from_slice(&kind);
        v
    };
    let mut mp4_hdr = atom(moov_size, *b"moov");
    mp4_hdr.extend_from_slice(&atom(udta_size, *b"udta"));
    mp4_hdr.extend_from_slice(&atom(meta_size, *b"meta"));
    mp4_hdr.extend_from_slice(&[0, 0, 0, 0]);
    mp4_hdr.extend_from_slice(&atom(ilst_size, *b"ilst"));
    mp4_hdr.extend_from_slice(&atom(covr_size, *b"covr"));
    let mut mp4 = SparseReader {
        total: u64::from(moov_size),
        pos: 0,
        patches: vec![(0, mp4_hdr)],
    };
    assert!(super::exceeds_picture_budget(&mut mp4, Container::Mp4));
}

#[test]
fn rejected_flac_skips_picture_blocks() {
    // Hostile leading ID3v2 (compressed v3 frame) before a FLAC carrying a PICTURE block.
    let mut bytes = tag(3, 0x80);
    // `tag()` declares 20 bytes of ID3v2 body but emits 14; pad to exact length so `fLaC` aligns.
    bytes.resize(30, 0);
    bytes.extend_from_slice(b"fLaC");
    let info = minimal_streaminfo();
    bytes.push(0); // STREAMINFO, not last
    bytes.extend_from_slice(&[0, 0, u8::try_from(info.len()).unwrap()]);
    bytes.extend_from_slice(&info);

    // Valid FLAC PICTURE block with JPEG magic bytes.
    let mut pic = Vec::new();
    pic.extend_from_slice(&3u32.to_be_bytes()); // front cover
    pic.extend_from_slice(&10u32.to_be_bytes());
    pic.extend_from_slice(b"image/jpeg");
    pic.extend_from_slice(&0u32.to_be_bytes()); // description len
    pic.extend_from_slice(&[0u8; 16]); // width, height, depth, colors
    let payload = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
    pic.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_be_bytes());
    pic.extend_from_slice(&payload);

    let pic_len = u32::try_from(pic.len()).unwrap().to_be_bytes();
    bytes.extend_from_slice(&[0x80 | 6, pic_len[1], pic_len[2], pic_len[3]]);
    bytes.extend_from_slice(&pic);
    // Append a minimal trailing audio frame region so `payload::locate` finds a non-empty span.
    bytes.extend_from_slice(&[0xFF, 0xF8, 0x00, 0x00]);

    let parsed = crate::native::read(&mut Cursor::new(&bytes), lofty::file::FileType::Flac)
        .expect("read rejected flac");
    assert!(parsed.rejected_tags);
    assert!(
        parsed.pictures.is_empty(),
        "rejected FLAC must skip BLOCK_ID_PICTURE when read_cover_art(false) is set"
    );
}
