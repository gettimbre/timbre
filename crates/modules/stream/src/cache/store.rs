//! Symlink-safe, `0o700` disk storage helpers, key sanitization, and strict
//! sidecar metadata encoding for the bounded stream audio cache.

use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use timbre_edge_crypto::sha256;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Persisted metadata for one cached remote audio file on disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CachedTrackMeta {
    /// Authenticated user owning this cached entry.
    pub(crate) user: String,
    /// Canonical requested track id (e.g. `"soundcloud~12345"`).
    pub(crate) track_id: String,
    /// Canonical codec name (e.g. `"opus"`, `"aac"`, `"mp3"`, `"flac"`).
    pub(crate) codec: String,
    /// Canonical container identifier (e.g. `"webm"`, `"m4a"`, `"mp3"`, `"flac"`).
    pub(crate) container: String,
    /// Wire HTTP `Content-Type` (e.g. `"audio/mp4"`).
    pub(crate) content_type: String,
    /// Track duration in milliseconds (`0` when unknown).
    pub(crate) duration_ms: u64,
    /// Provider id that supplied the cached bytes (including fallback target).
    pub(crate) resolved_source: String,
    /// Exact byte length of the paired `.audio` file (always `> 0`).
    pub(crate) size_bytes: u64,
    /// Audio bitrate in kbps when known.
    pub(crate) bitrate_kbps: Option<u32>,
    /// Sample rate in Hz when known.
    pub(crate) sample_rate: Option<u32>,
    /// Channel count when known.
    pub(crate) channels: Option<u8>,
    /// Last access timestamp in Unix epoch milliseconds.
    pub(crate) last_accessed_at: u64,
}

/// Deterministically hash `(user, track_id)` into a 64-character lowercase hex
/// file stem with a length-prefixed user component so untrusted track ids
/// cannot escape `cache_dir` and entries never collide across users.
pub(crate) fn sanitize_cache_key(user: &str, track_id: &str) -> String {
    let prefix = b"timbre-stream-cache-v2\0";
    let user_len = u32::try_from(user.len()).unwrap_or(u32::MAX);
    let mut material = Vec::with_capacity(prefix.len() + 4 + user.len() + track_id.len());
    material.extend_from_slice(prefix);
    material.extend_from_slice(&user_len.to_be_bytes());
    material.extend_from_slice(user.as_bytes());
    material.extend_from_slice(track_id.as_bytes());
    let digest = sha256(&material);
    let mut hex = String::with_capacity(64);
    for b in digest.as_bytes() {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

/// Returns `true` strictly for a 64-char lowercase hex stem (no separators or `..`).
pub(crate) fn is_safe_stem(stem: &str) -> bool {
    stem.len() == 64 && stem.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(crate) fn audio_path(dir: &Path, stem: &str) -> PathBuf {
    dir.join(format!("{stem}.audio"))
}

pub(crate) fn meta_path(dir: &Path, stem: &str) -> PathBuf {
    dir.join(format!("{stem}.meta"))
}

/// Current Unix timestamp in milliseconds.
pub(crate) fn now_ms() -> u64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    u64::try_from(millis).unwrap_or(u64::MAX)
}

/// Ensure `dir` exists as a real non-symlink directory (`0o700` on Unix).
pub(crate) fn ensure_cache_dir(dir: &Path) -> io::Result<()> {
    let existed = dir.exists();
    fs::create_dir_all(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() || is_reparse_point(&meta) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "stream_cache dir must be a real directory",
        ));
    }
    #[cfg(unix)]
    if !existed {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = existed;
    Ok(())
}

/// Create an exclusive temporary file inside `dir` (`0o600` on Unix).
pub(crate) fn create_temp_file(
    dir: &Path,
    stem: &str,
    suffix: &str,
) -> io::Result<(PathBuf, File)> {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!(".tmp-{}-{seq}-{stem}.{suffix}", std::process::id()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let file = opts.open(&path)?;
    Ok((path, file))
}

/// Atomically persist `meta` to `<dir>/<stem>.meta` via temp file + `rename`.
pub(crate) fn write_meta_atomic(dir: &Path, stem: &str, meta: &CachedTrackMeta) -> io::Result<()> {
    let encoded = encode_meta(meta);
    let (tmp_path, mut file) = create_temp_file(dir, stem, "meta.part")?;
    let res = file
        .write_all(encoded.as_bytes())
        .and_then(|()| file.flush());
    drop(file);
    let target = meta_path(dir, stem);
    let res = res.and_then(|()| fs::rename(&tmp_path, &target));
    if res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    res
}

/// Open a regular non-symlink `.audio` file only when its on-disk length is
/// positive and equals `expected_size`.
pub(crate) fn open_regular_audio(
    path: &Path,
    expected_size: u64,
) -> io::Result<Option<(File, fs::Metadata)>> {
    if expected_size == 0 {
        return Ok(None);
    }
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() || is_reparse_point(&meta) {
        return Ok(None);
    }
    let file = match OpenOptions::new().read(true).open(path) {
        Ok(f) => f,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let opened = file.metadata()?;
    if !opened.file_type().is_file() || is_reparse_point(&opened) || opened.len() != expected_size {
        return Ok(None);
    }
    Ok(Some((file, opened)))
}

/// Scan `dir` for valid `(stem, meta)` pairs while cleaning up crashed `.tmp-*`
/// files, corrupt metadata, 0-byte files, and orphaned `.audio` files.
pub(crate) fn scan_existing(dir: &Path) -> Vec<(String, CachedTrackMeta)> {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut metas = Vec::new();
    let mut audio_stems = Vec::new();
    for entry in read_dir.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let path = entry.path();
        if name_str.starts_with(".tmp-") {
            let _ = fs::remove_file(&path);
            continue;
        }
        if let Some(stem) = name_str.strip_suffix(".meta") {
            if !is_safe_stem(stem) {
                continue;
            }
            let valid = fs::read_to_string(&path)
                .ok()
                .and_then(|raw| decode_meta(&raw))
                .filter(|m| {
                    let a_path = audio_path(dir, stem);
                    fs::symlink_metadata(&a_path).is_ok_and(|am| {
                        !am.file_type().is_symlink()
                            && am.file_type().is_file()
                            && !is_reparse_point(&am)
                            && am.len() == m.size_bytes
                            && m.size_bytes > 0
                    })
                });
            if let Some(meta) = valid {
                metas.push((stem.to_owned(), meta));
            } else {
                let _ = fs::remove_file(&path);
                let _ = fs::remove_file(audio_path(dir, stem));
            }
        } else if let Some(stem) = name_str.strip_suffix(".audio")
            && is_safe_stem(stem)
        {
            audio_stems.push(stem.to_owned());
        }
    }
    for stem in audio_stems {
        if !metas.iter().any(|(s, _)| s == &stem) {
            let _ = fs::remove_file(audio_path(dir, &stem));
        }
    }
    metas
}

pub(crate) fn remove_entry_files(dir: &Path, stem: &str) {
    if is_safe_stem(stem) {
        let _ = fs::remove_file(audio_path(dir, stem));
        let _ = fs::remove_file(meta_path(dir, stem));
    }
}

fn clean_field(raw: &str) -> String {
    raw.chars().filter(|&c| !c.is_control()).collect()
}

pub(crate) fn encode_meta(meta: &CachedTrackMeta) -> String {
    let mut out = String::with_capacity(256);
    let _ = writeln!(out, "v=2");
    let _ = writeln!(out, "user={}", clean_field(&meta.user));
    let _ = writeln!(out, "track_id={}", clean_field(&meta.track_id));
    let _ = writeln!(out, "codec={}", clean_field(&meta.codec));
    let _ = writeln!(out, "container={}", clean_field(&meta.container));
    let _ = writeln!(out, "content_type={}", clean_field(&meta.content_type));
    let _ = writeln!(out, "duration_ms={}", meta.duration_ms);
    let _ = writeln!(
        out,
        "resolved_source={}",
        clean_field(&meta.resolved_source)
    );
    let _ = writeln!(out, "size_bytes={}", meta.size_bytes);
    if let Some(v) = meta.bitrate_kbps {
        let _ = writeln!(out, "bitrate_kbps={v}");
    }
    if let Some(v) = meta.sample_rate {
        let _ = writeln!(out, "sample_rate={v}");
    }
    if let Some(v) = meta.channels {
        let _ = writeln!(out, "channels={v}");
    }
    let _ = writeln!(out, "last_accessed_at={}", meta.last_accessed_at);
    out
}

pub(crate) fn decode_meta(raw: &str) -> Option<CachedTrackMeta> {
    let mut version_ok = false;
    let mut user = None;
    let mut track_id = None;
    let mut codec = String::new();
    let mut container = String::new();
    let mut content_type = None;
    let mut duration_ms = 0_u64;
    let mut resolved_source = String::new();
    let mut size_bytes = 0_u64;
    let mut bitrate_kbps = None;
    let mut sample_rate = None;
    let mut channels = None;
    let mut last_accessed_at = 0_u64;

    for line in raw.lines() {
        let (key, val) = line.split_once('=')?;
        match key {
            "v" => version_ok = val == "2",
            "user" if !val.is_empty() => user = Some(val.to_owned()),
            "track_id" if !val.is_empty() => track_id = Some(val.to_owned()),
            "codec" => val.clone_into(&mut codec),
            "container" => val.clone_into(&mut container),
            "content_type" if !val.is_empty() => content_type = Some(val.to_owned()),
            "duration_ms" => duration_ms = val.parse().ok()?,
            "resolved_source" => val.clone_into(&mut resolved_source),
            "size_bytes" => size_bytes = val.parse().ok()?,
            "bitrate_kbps" => bitrate_kbps = val.parse().ok(),
            "sample_rate" => sample_rate = val.parse().ok(),
            "channels" => channels = val.parse().ok(),
            "last_accessed_at" => last_accessed_at = val.parse().ok()?,
            _ => {}
        }
    }
    if !version_ok || size_bytes == 0 {
        return None;
    }
    Some(CachedTrackMeta {
        user: user?,
        track_id: track_id?,
        codec,
        container,
        content_type: content_type?,
        duration_ms,
        resolved_source,
        size_bytes,
        bitrate_kbps,
        sample_rate,
        channels,
        last_accessed_at,
    })
}

#[cfg(windows)]
fn is_reparse_point(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt as _;
    (meta.file_attributes() & 0x0400) != 0
}

#[cfg(not(windows))]
const fn is_reparse_point(_meta: &fs::Metadata) -> bool {
    false
}
