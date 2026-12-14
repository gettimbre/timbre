use super::{Format, unpack};
use crate::failures::ARCHIVE_REFUSED;
use flate2::Compression;
use flate2::write::{DeflateEncoder, GzEncoder};
use std::io::Write as _;

struct ZipEntry<'a> {
    name: &'a str,
    data: &'a [u8],
    deflate: bool,
    /// `(host, external attributes)` as the central directory stores them.
    attributes: (u16, u32),
}

fn file<'a>(name: &'a str, data: &'a [u8]) -> ZipEntry<'a> {
    ZipEntry {
        name,
        data,
        deflate: false,
        attributes: (0, 0),
    }
}

fn zip(entries: &[ZipEntry<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for entry in entries {
        let mut crc = flate2::Crc::new();
        crc.update(entry.data);
        let stored = if entry.deflate {
            let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(entry.data).expect("deflate");
            encoder.finish().expect("deflate")
        } else {
            entry.data.to_vec()
        };
        let method: u16 = if entry.deflate { 8 } else { 0 };
        let offset = u32::try_from(out.len()).expect("small");
        let name_length = u16::try_from(entry.name.len()).expect("short");
        let compressed = u32::try_from(stored.len()).expect("small");
        let size = u32::try_from(entry.data.len()).expect("small");
        out.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
        out.extend_from_slice(&[20, 0, 0, 0]);
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&crc.sum().to_le_bytes());
        out.extend_from_slice(&compressed.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&name_length.to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(entry.name.as_bytes());
        out.extend_from_slice(&stored);
        let (host, external) = entry.attributes;
        central.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
        central.extend_from_slice(&(0x0014 | (host << 8)).to_le_bytes());
        central.extend_from_slice(&[20, 0, 0, 0]);
        central.extend_from_slice(&method.to_le_bytes());
        central.extend_from_slice(&[0; 4]);
        central.extend_from_slice(&crc.sum().to_le_bytes());
        central.extend_from_slice(&compressed.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&name_length.to_le_bytes());
        central.extend_from_slice(&[0; 8]);
        central.extend_from_slice(&external.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(entry.name.as_bytes());
    }
    let directory_offset = u32::try_from(out.len()).expect("small");
    let directory_size = u32::try_from(central.len()).expect("small");
    let count = u16::try_from(entries.len()).expect("few");
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&directory_size.to_le_bytes());
    out.extend_from_slice(&directory_offset.to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    out
}

/// A tar.gz with one entry whose raw header name and type are set by hand,
/// so names `tar::Builder` would refuse can be written.
fn tar_gz(entries: &[(&str, tar::EntryType, &[u8], &str)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (name, kind, data, link) in entries {
        let mut header = tar::Header::new_gnu();
        let raw = &mut header.as_old_mut().name;
        raw.fill(0);
        for (slot, byte) in raw.iter_mut().zip(name.bytes()) {
            *slot = byte;
        }
        header.set_entry_type(*kind);
        header.set_size(u64::try_from(data.len()).expect("small"));
        header.set_mode(0o755);
        if !link.is_empty() {
            header.set_link_name(link).expect("link name");
        }
        header.set_cksum();
        builder.append(&header, *data).expect("append");
    }
    let tar = builder.into_inner().expect("tar");
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&tar).expect("gzip");
    encoder.finish().expect("gzip")
}

fn refused(format: Format, bytes: &[u8]) {
    let error = unpack(format, bytes).expect_err("the archive must be refused");
    assert_eq!(error.code(), ARCHIVE_REFUSED);
}

#[test]
fn stored_and_deflated_zip_entries_unpack_to_their_bytes() {
    let mut deflated = file("timbre.exe", b"the new server binary, compressed");
    deflated.deflate = true;
    let archive = zip(&[
        file("LICENSE", b"license text"),
        file("docs/", b""),
        deflated,
    ]);
    let entries = unpack(Format::Zip, &archive).expect("unpacks");
    let listed: Vec<(&str, &[u8])> = entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry.bytes.as_slice()))
        .collect();
    assert_eq!(
        listed,
        [
            ("LICENSE", b"license text".as_slice()),
            (
                "timbre.exe",
                b"the new server binary, compressed".as_slice()
            ),
        ]
    );
}

#[test]
fn zip_entries_that_escape_the_archive_are_refused() {
    for name in [
        "../timbre.exe",
        "bin/../../timbre.exe",
        "..\\timbre.exe",
        "bin\\..\\..\\timbre.exe",
        "/etc/timbre",
        "\\Windows\\timbre.exe",
        "C:\\timbre.exe",
        "C:timbre.exe",
        "timbre.exe:stream",
    ] {
        refused(Format::Zip, &zip(&[file(name, b"x")]));
    }
}

#[test]
fn zip_links_and_devices_are_refused() {
    let mut link = file("timbre", b"/usr/bin/sh");
    link.attributes = (3, 0o120_777 << 16);
    refused(Format::Zip, &zip(&[link]));
    let mut fifo = file("timbre", b"");
    fifo.attributes = (3, 0o010_644 << 16);
    refused(Format::Zip, &zip(&[fifo]));
    let mut regular = file("timbre", b"bin");
    regular.attributes = (3, 0o100_755 << 16);
    assert_eq!(
        unpack(Format::Zip, &zip(&[regular]))
            .expect("regular")
            .len(),
        1
    );
}

#[test]
fn a_zip_entry_with_a_wrong_crc_or_a_cut_end_is_refused() {
    let mut archive = zip(&[file("timbre.exe", b"binary")]);
    // The first data byte follows the 30-byte local header and the name.
    let data_at = 30 + "timbre.exe".len();
    if let Some(byte) = archive.get_mut(data_at) {
        *byte ^= 0xFF;
    }
    refused(Format::Zip, &archive);
    let whole = zip(&[file("timbre.exe", b"binary")]);
    refused(
        Format::Zip,
        whole.get(..whole.len() - 1).unwrap_or_default(),
    );
    refused(Format::Zip, b"not a zip at all");
}

#[test]
fn tar_gz_files_unpack_and_escapes_links_and_devices_are_refused() {
    let regular = tar::EntryType::Regular;
    let good = tar_gz(&[
        ("timbre", regular, b"server", ""),
        ("LICENSE", regular, b"l", ""),
    ]);
    let entries = unpack(Format::TarGz, &good).expect("unpacks");
    assert_eq!(
        entries.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(),
        ["timbre", "LICENSE"]
    );
    assert_eq!(
        entries.first().map(|e| e.bytes.as_slice()),
        Some(b"server".as_slice())
    );

    for name in ["../timbre", "/usr/local/bin/timbre", "bin/../../timbre"] {
        refused(Format::TarGz, &tar_gz(&[(name, regular, b"x", "")]));
    }
    refused(
        Format::TarGz,
        &tar_gz(&[("timbre", tar::EntryType::Symlink, b"", "/bin/sh")]),
    );
    refused(
        Format::TarGz,
        &tar_gz(&[("timbre", tar::EntryType::Link, b"", "/etc/passwd")]),
    );
    refused(
        Format::TarGz,
        &tar_gz(&[("timbre", tar::EntryType::Char, b"", "")]),
    );
}

#[test]
fn an_archive_naming_one_file_twice_is_refused() {
    refused(
        Format::Zip,
        &zip(&[file("timbre.exe", b"a"), file("TIMBRE.EXE", b"b")]),
    );
}
