//! `SHA256SUMS.txt`: one `<64 hex digits>  <file name>` line per asset, as
//! `sha256sum` writes it (a `*` before the name marks binary mode).

use crate::failures::ReleaseFailure;
use crate::log_events::{VERIFIED, VERIFY_FAILED};
use timbre_edge_crypto::{Digest, sha256};
use timbre_kernel::{Ctx, Fallible, log};

/// The checksum file every release publishes next to its archives.
pub const SUMS_FILE: &str = "SHA256SUMS.txt";

/// The parsed checksum file.
#[derive(Debug)]
pub struct Sums {
    entries: Vec<(String, Digest)>,
}

impl Sums {
    /// Parse the whole file. A malformed line, an unsafe file name or a name
    /// listed twice refuses the file: a checksum list that cannot be read
    /// exactly vouches for nothing.
    ///
    /// # Errors
    /// `release.sums_invalid` naming the line.
    pub fn parse(text: &str) -> Fallible<Self> {
        let mut entries: Vec<(String, Digest)> = Vec::new();
        for (index, line) in text.lines().enumerate() {
            let line = line.trim_end_matches('\r');
            if line.trim().is_empty() {
                continue;
            }
            let bad = |what: &str| {
                ReleaseFailure::Sums(format!("{SUMS_FILE} line {}: {what}", index + 1)).boxed()
            };
            let (hex, rest) = line.split_once(' ').ok_or_else(|| bad("no file name"))?;
            let digest = parse_hex(hex).ok_or_else(|| bad("not a SHA-256 digest"))?;
            let name = rest.trim_start_matches(' ');
            let name = name.strip_prefix('*').unwrap_or(name);
            if !is_asset_name(name) {
                return Err(bad("not a plain file name"));
            }
            if entries.iter().any(|(listed, _)| listed == name) {
                return Err(bad("the file is listed twice"));
            }
            entries.push((name.to_owned(), digest));
        }
        Ok(Self { entries })
    }

    /// The listed file names, in file order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|(name, _)| name.as_str())
    }

    /// Check `bytes` against the digest listed for `name`, in constant time.
    ///
    /// # Errors
    /// `release.sums_invalid` when `name` is not listed,
    /// `release.checksum_mismatch` when the digests differ.
    pub fn verify(&self, ctx: &Ctx, name: &str, bytes: &[u8]) -> Fallible {
        let Some((_, expected)) = self.entries.iter().find(|(listed, _)| listed == name) else {
            return Err(
                ReleaseFailure::Sums(format!("{name} is not listed in {SUMS_FILE}")).boxed(),
            );
        };
        if sha256(bytes).matches(expected) {
            log!(ctx, info, VERIFIED, asset = name);
            Ok(())
        } else {
            log!(ctx, warn, VERIFY_FAILED, asset = name);
            Err(ReleaseFailure::Mismatch(name.to_owned()).boxed())
        }
    }
}

/// A release asset name: what the release workflows produce, and nothing a
/// URL path or a file system could read as a separator or a parent.
pub(crate) fn is_asset_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

fn parse_hex(hex: &str) -> Option<Digest> {
    if hex.len() != 64 {
        return None;
    }
    let mut bytes = [0u8; 32];
    let (pairs, _) = hex.as_bytes().as_chunks::<2>();
    for (slot, pair) in bytes.iter_mut().zip(pairs) {
        let text = std::str::from_utf8(pair).ok()?;
        if !text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        *slot = u8::from_str_radix(text, 16).ok()?;
    }
    Some(Digest::from_bytes(bytes))
}

/// Lowercase hex of a SHA-256 digest, the form `timbre.toml` pins use.
pub(crate) fn hex(digest: &Digest) -> String {
    use std::fmt::Write as _;
    digest
        .as_bytes()
        .iter()
        .fold(String::with_capacity(64), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_ctx;

    const ARCHIVE: &str = "timbre-v0.1.4-x86_64-pc-windows-msvc.zip";

    fn sums_for(bytes: &[u8]) -> String {
        format!("{}  {ARCHIVE}\n", hex(&sha256(bytes)))
    }

    #[test]
    fn the_listed_digest_accepts_the_asset_and_refuses_one_changed_byte() {
        let (ctx, _) = test_ctx();
        let sums = Sums::parse(&sums_for(b"archive bytes")).expect("parses");
        sums.verify(&ctx, ARCHIVE, b"archive bytes")
            .expect("matches");
        let error = sums
            .verify(&ctx, ARCHIVE, b"archive bytez")
            .expect_err("one byte differs");
        assert_eq!(error.code(), crate::failures::CHECKSUM_MISMATCH);
        let error = sums
            .verify(&ctx, "timbre-v0.1.4-other.zip", b"archive bytes")
            .expect_err("not listed");
        assert_eq!(error.code(), crate::failures::SUMS_INVALID);
    }

    #[test]
    fn the_sha256sum_formats_parse_and_anything_else_is_refused() {
        let digest = hex(&sha256(b"x"));
        let text = format!("{digest}  a.zip\r\n\n{digest} *b.tar.gz\n");
        let sums = Sums::parse(&text).expect("text and binary mode lines");
        assert_eq!(sums.names().collect::<Vec<_>>(), ["a.zip", "b.tar.gz"]);
        for bad in [
            format!("{digest}  ../timbre.exe"),
            format!("{digest}  dir/timbre.exe"),
            format!("{digest}  C:timbre.exe"),
            format!("{digest}  .hidden"),
            digest.clone(),
            format!("{}  a.zip", &digest[1..]),
            format!("{}g  a.zip", &digest[1..]),
            format!("{digest}  a.zip\n{digest}  a.zip"),
        ] {
            assert!(Sums::parse(&bad).is_err(), "{bad:?} must be refused");
        }
    }
}
