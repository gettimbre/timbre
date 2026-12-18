//! Static deterministic catalog items and locator responses for `provider-fixture`.

use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use timbre_provider_sdk::PluginError;

pub(crate) const FIXTURE_TRACK_SIZE: u64 = 655_360;
/// Real audio served for `arc1`, the one item that declares itself archivable,
/// so an archived copy indexes like any local file.
pub(crate) const ARCHIVE_AUDIO: &[u8] =
    include_bytes!("../../../../crates/edge/tags/tests/fixtures/tone.flac");
pub(crate) const DEFAULT_TIMED_BYTES: u64 = 65_536;
pub(crate) const DEFAULT_CRASH_OFFSET: u64 = 32_768;

static LOCATE_GEN: AtomicU64 = AtomicU64::new(0);
static FLAKY_FAILED_ONCE: AtomicBool = AtomicBool::new(false);

pub(crate) fn strip_prefix(raw: &str) -> &str {
    raw.strip_prefix("fixture~").unwrap_or(raw)
}

pub(crate) fn param_str<'a>(params: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| params.get(*k).and_then(Value::as_str))
}

pub(crate) fn param_u64(params: &Value, key: &str) -> Option<u64> {
    params.get(key).and_then(Value::as_u64)
}

fn track_item(native: &str, title: &str, dur_ms: u64, num: u32, delivery: &str) -> Value {
    let (art_key, fmt) = match delivery {
        "timed" => ("cover_al1", "mp3_128"),
        "client_drm" => ("cover_drm1", "fixture_cdm"),
        _ => ("cover_al1", "ogg_vorbis_320"),
    };
    json!({
        "id": format!("fixture~{native}"), "native": native, "kind": "track",
        "title": title, "artists": [{"id": "fixture~ar1", "name": "Fixture Artist"}],
        "album_ref": "fixture~al1", "album_name": "Fixture Album",
        "duration_ms": dur_ms, "isrc": format!("USFXT260000{num}"),
        "art_key": art_key, "delivery": delivery, "scope": "public",
        "track_number": num, "disc_number": 1, "year": 2026,
        "playable_formats": [fmt]
    })
}

/// With `TIMBRE_FIXTURE_ALT_PREVIEW` set, search also lists `alt1`, `alt2`
/// and `alt3`, full copies of `preview1`, `preview2` and `preview3` under the
/// same ISRCs; `plays` streams them and any other value refuses them as
/// preview only.
pub(crate) fn alt_preview() -> Option<bool> {
    std::env::var("TIMBRE_FIXTURE_ALT_PREVIEW")
        .ok()
        .map(|mode| mode == "plays")
}

/// Append `line` to the file named by the environment variable `var`.
pub(crate) fn append_log(var: &str, line: &str) {
    if let Some(path) = std::env::var_os(var) {
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut log| {
                std::io::Write::write_all(&mut log, format!("{line}\n").as_bytes())
            });
    }
}

/// `preview2`, `preview3` and their full copies `alt2`, `alt3`.
fn more_previews(native: &str) -> Option<Value> {
    let (title, num, isrc) = match native {
        "preview2" | "alt2" => ("Fixture Second Preview Track", 11, "USFXT2600011"),
        "preview3" | "alt3" => ("Fixture Third Preview Track", 12, "USFXT2600012"),
        _ => return None,
    };
    let (dur_ms, delivery) = if native.starts_with("alt") {
        (198_000, "bytes")
    } else {
        (30_000, "timed")
    };
    let mut item = track_item(native, title, dur_ms, num, delivery);
    if let Some(map) = item.as_object_mut() {
        map.insert("isrc".to_owned(), json!(isrc));
    }
    Some(item)
}

pub(crate) fn lookup_item(raw: &str) -> Option<Value> {
    let native = strip_prefix(raw);
    base_item(native).map(|item| crate::discovery::enrich(native, item))
}

fn base_item(native: &str) -> Option<Value> {
    match native {
        "t1" => Some(track_item("t1", "Fixture Track One", 180_000, 1, "bytes")),
        "t3" => Some(track_item(
            "t3",
            "Fixture Unlisted Track",
            200_000,
            9,
            "bytes",
        )),
        "t2" => Some(track_item("t2", "Fixture Timed Track", 210_000, 2, "timed")),
        "drm1" => Some(track_item(
            "drm1",
            "Fixture DRM Track",
            240_000,
            3,
            "client_drm",
        )),
        "http1" => Some(track_item(
            "http1",
            "Fixture Direct HTTP Track",
            120_000,
            4,
            "bytes",
        )),
        "hls1" => Some(track_item(
            "hls1",
            "Fixture Direct HLS Track",
            10_000,
            5,
            "timed",
        )),
        "hls_drm1" => Some(track_item(
            "hls_drm1",
            "Fixture Encrypted HLS Track",
            10_000,
            6,
            "timed",
        )),
        "preview1" => Some(track_item(
            "preview1",
            "Fixture Preview Only Track",
            30_000,
            7,
            "timed",
        )),
        "alt1" => Some(track_item(
            "alt1",
            "Fixture Preview Only Track",
            214_000,
            7,
            "bytes",
        )),
        "preview2" | "alt2" | "preview3" | "alt3" => more_previews(native),
        "flaky1" => {
            let mut item = track_item("flaky1", "Fixture Flaky Track", 180_000, 13, "bytes");
            if let Some(map) = item.as_object_mut() {
                map.insert("isrc".to_owned(), json!("USFXT2600013"));
            }
            Some(item)
        }
        "broken1" | "alt_broken1" => {
            let mut item = track_item(native, "Fixture Broken Source Track", 205_000, 14, "bytes");
            if let Some(map) = item.as_object_mut() {
                map.insert("isrc".to_owned(), json!("USFXT2600014"));
            }
            Some(item)
        }
        "geo1" => Some(track_item(
            "geo1",
            "Fixture Geo Blocked Track",
            180_000,
            8,
            "timed",
        )),
        "arc1" => {
            let mut item = track_item("arc1", "Fixture Archivable Track", 1_000, 10, "bytes");
            if let Some(map) = item.as_object_mut() {
                map.insert("archivable".to_owned(), Value::Bool(true));
                map.insert("playable_formats".to_owned(), json!(["flac"]));
            }
            Some(item)
        }
        "al1" => Some(json!({
            "id": "fixture~al1", "native": "al1", "kind": "album", "title": "Fixture Album",
            "artists": [{"id": "fixture~ar1", "name": "Fixture Artist"}], "duration_ms": 630_000,
            "isrc": Value::Null, "art_key": "cover_al1", "delivery": "bytes", "scope": "public", "year": 2026
        })),
        "pl1" => Some(json!({
            "id": "fixture~pl1", "native": "pl1", "kind": "playlist", "title": "Fixture Playlist",
            "artists": [], "art_key": "cover_pl1", "delivery": "bytes", "scope": "account"
        })),
        _ => None,
    }
}

pub(crate) fn catalog_items(keys: &[&str]) -> Vec<Value> {
    keys.iter().filter_map(|k| lookup_item(k)).collect()
}

fn media_base() -> String {
    std::env::var("TIMBRE_FIXTURE_MEDIA_BASE")
        .unwrap_or_else(|_| "https://cdn.fixture.invalid".to_owned())
        .trim_end_matches('/')
        .to_owned()
}

fn one_hour_from_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
        .saturating_add(3_600_000)
}

pub(crate) fn locate_track(params: &Value) -> Result<Value, PluginError> {
    let raw = param_str(params, &["native", "id"])
        .ok_or_else(|| PluginError::invalid_request("missing track native id"))?;
    let variant_pin = param_str(params, &["variant"]);
    let seq = LOCATE_GEN.fetch_add(1, Ordering::SeqCst) + 1;
    append_log("TIMBRE_FIXTURE_LOCATE_LOG", strip_prefix(raw));

    match strip_prefix(raw) {
        "alt1" | "alt2" | "alt3" | "alt_broken1" if alt_preview() != Some(true) => Err(
            PluginError::new("unavailable.preview_only", "track is preview only", false)
                .with_status(409),
        ),
        "flaky1" if !FLAKY_FAILED_ONCE.swap(true, Ordering::SeqCst) => {
            Err(
                PluginError::new("upstream.error", "temporary gateway error", true)
                    .with_status(502),
            )
        }
        "broken1" => {
            Err(PluginError::new("upstream.error", "source failed", true).with_status(502))
        }
        "t1" | "t3" | "crash_mid" | "alt1" | "alt2" | "alt3" | "flaky1" | "alt_broken1" => {
            Ok(json!({
                "proxied": {
                    "size": FIXTURE_TRACK_SIZE,
                    "format": "ogg_vorbis_320",
                    "mime": "audio/ogg",
                    "container": "ogg",
                    "codec": "vorbis"
                }
            }))
        }
        "arc1" => Ok(json!({
            "proxied": {
                "size": ARCHIVE_AUDIO.len(),
                "format": "flac",
                "mime": "audio/flac",
                "container": "flac",
                "codec": "flac"
            }
        })),
        "drm1" => Ok(json!({
            "client_drm": {
                "scheme": "fixture_cdm",
                "storefront": "us",
                "catalog_id": "fixture-drm-1"
            }
        })),
        "t2" => Ok(json!({
            "timed": {
                "mime": "audio/mpeg",
                "container": "mp3",
                "codec": "mp3",
                "duration_ms": 210_000,
                "seekable": true
            }
        })),
        "http1" | "hls1" | "hls_drm1" => locate_direct(strip_prefix(raw), variant_pin, seq),
        "preview1" | "preview2" | "preview3" => {
            Err(
                PluginError::new("unavailable.preview_only", "track is preview only", false)
                    .with_status(409),
            )
        }
        "geo1" => Err(
            PluginError::new("unavailable.geo", "track is geo restricted", false).with_status(451),
        ),
        "bogus_err" => {
            Err(PluginError::new("custom.spoof", "attempted status spoof", false).with_status(418))
        }
        other => Err(PluginError::not_found(format!("unknown track {other}"))),
    }
}

fn locate_direct(native: &str, variant_pin: Option<&str>, seq: u64) -> Result<Value, PluginError> {
    let base = media_base();
    let pin_q = variant_pin.unwrap_or("none");
    match native {
        "http1" => {
            if let Some(pin) = variant_pin
                && pin != "v_http_1"
            {
                return Err(
                    PluginError::new("format.mismatch", "unknown variant", false).with_status(409),
                );
            }
            Ok(json!({
                "http": {
                    "url": format!("{base}/http1.mp3?gen={seq}&pin={pin_q}"),
                    "format": "mp3_128",
                    "variant": "v_http_1",
                    "mime": "audio/mpeg",
                    "container": "mp3",
                    "codec": "mp3",
                    "bitrate_kbps": 128,
                    "duration_ms": 120_000,
                    "expires_at_ms": one_hour_from_now_ms()
                }
            }))
        }
        "hls1" => {
            if let Some(pin) = variant_pin
                && pin != "v_hls_1"
            {
                return Err(
                    PluginError::new("format.mismatch", "unknown variant", false).with_status(409),
                );
            }
            Ok(json!({
                "hls": {
                    "manifest_url": format!("{base}/hls1.m3u8?gen={seq}&pin={pin_q}"),
                    "format": "mp3_hls",
                    "variant": "v_hls_1",
                    "mime": "audio/mpeg",
                    "container": "mp3",
                    "codec": "mp3",
                    "bitrate_kbps": 128,
                    "duration_ms": 10_000,
                    "seekable": true,
                    "expires_at_ms": one_hour_from_now_ms()
                }
            }))
        }
        _ => Ok(json!({
            "hls": {
                "manifest_url": format!("{base}/hls_drm1.m3u8"),
                "format": "mp3_hls",
                "variant": "v_hls_drm",
                "mime": "audio/mpeg",
                "container": "mp3",
                "codec": "mp3",
                "duration_ms": 10_000,
                "seekable": true
            }
        })),
    }
}
