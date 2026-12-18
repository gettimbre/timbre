//! Extended metadata and the optional discovery operations of `provider-fixture`:
//! `lyrics`, `album`, `artist`, `related`, `station`, `mixes`, `library.write` and typed
//! `collections`.

use crate::catalog::{catalog_items, lookup_item, param_str, strip_prefix};
use serde_json::{Value, json};
use timbre_provider_sdk::mixes::{Mix, mixes_response, requested_station};
use timbre_provider_sdk::{PluginError, ResponseOutcome};

/// Extra metadata merged into catalog items so every extended key reaches the host.
pub(crate) fn extended_meta(native: &str) -> Option<Value> {
    match native {
        "t1" => Some(json!({
            "artists": [
                {"id": "fixture~ar1", "name": "Fixture Artist", "role": "main"},
                {"id": "fixture~ar2", "name": "Fixture Guest", "role": "featured"}
            ],
            "release_date": "2026-03-14",
            "genres": ["Electronic", "House"],
            "tags": ["night", "drive"],
            "bpm": 124,
            "musical_key": "F#m",
            "mbid": "0c1f5a1e-6b1f-4c1a-9a7d-7f1d2b3c4d5e",
            "label": "Fixture Records",
            "upc": "0602455000017",
            "permalink_url": "https://fixture.invalid/t1",
            "description": "Fixture track description.",
            "play_count": 123_456,
            "like_count": 789,
            "loudness": {"replay_gain_db": -7.5, "peak": 0.98, "lufs": -10.5},
            "formats": [
                {"codec": "vorbis", "bitrate_kbps": 320, "sample_rate_hz": 44_100, "lossless": false},
                {"codec": "flac", "bitrate_kbps": 1411, "sample_rate_hz": 44_100, "bit_depth": 16, "lossless": true}
            ],
            "has_lyrics": true,
            "has_synced_lyrics": true,
            "fixture_mood": "calm",
            "ext": {"fixture_rank": 1}
        })),
        "t2" => Some(json!({
            "release_date": "2026",
            "genres": ["Ambient"],
            "has_lyrics": true,
            "has_synced_lyrics": false,
            "formats": [{"codec": "mp3", "bitrate_kbps": 128, "sample_rate_hz": 44_100}]
        })),
        "t3" => Some(json!({
            "formats": [{"codec": "vorbis", "bitrate_kbps": 320, "sample_rate_hz": 48_000}]
        })),
        "preview1" => Some(json!({
            "preview": {"is_preview": true, "full_duration_ms": 214_000}
        })),
        "preview2" | "preview3" => Some(json!({
            "preview": {"is_preview": true, "full_duration_ms": 198_000}
        })),
        "al1" => Some(json!({
            "release_date": "2026-03-14",
            "label": "Fixture Records",
            "album_type": "ep",
            "upc": "0602455000017",
            "track_count": 2,
            "genres": ["Electronic"]
        })),
        _ => None,
    }
}

/// Merge [`extended_meta`] into `item` (later keys win).
pub(crate) fn enrich(native: &str, mut item: Value) -> Value {
    if let (Some(Value::Object(extra)), Some(map)) = (extended_meta(native), item.as_object_mut()) {
        map.extend(extra);
    }
    item
}

/// Artists exist only for discovery; search and fetch never return them.
pub(crate) fn artist_item(native: &str) -> Option<Value> {
    let (name, art, bio) = match native {
        "ar1" => ("Fixture Artist", "cover_ar1", "Fixture artist biography."),
        "ar2" => ("Fixture Guest", "cover_ar2", "Fixture guest biography."),
        _ => return None,
    };
    Some(json!({
        "id": format!("fixture~{native}"), "native": native, "kind": "artist", "title": name,
        "artists": [], "art_key": art, "delivery": "bytes", "scope": "public",
        "description": bio, "genres": ["Electronic"], "like_count": 42
    }))
}

fn target_native(params: &Value, key: Option<&str>) -> Result<String, PluginError> {
    let source = key.and_then(|k| params.get(k)).unwrap_or(params);
    param_str(source, &["native", "id"])
        .map(|raw| strip_prefix(raw).to_owned())
        .ok_or_else(|| PluginError::invalid_request("missing target id"))
}

pub(crate) fn lyrics(params: &Value) -> Result<ResponseOutcome, PluginError> {
    let lyrics = match target_native(params, None)?.as_str() {
        "t1" => json!([{
            "language": "en",
            "lines": [
                {"start_ms": 0, "text": "Fixture line one"},
                {"start_ms": 12_500, "text": "Fixture line two"}
            ]
        }]),
        "t2" => json!([{"text": "Plain fixture line\nSecond plain line"}]),
        _ => json!([]),
    };
    Ok(ResponseOutcome::json(json!({ "lyrics": lyrics })))
}

pub(crate) fn album(params: &Value) -> Result<ResponseOutcome, PluginError> {
    let native = target_native(params, None)?;
    if native != "al1" {
        return Err(PluginError::not_found(format!("unknown album {native}")));
    }
    Ok(ResponseOutcome::json(json!({
        "album": lookup_item("al1"),
        "tracks": catalog_items(&["t1", "t2"]),
    })))
}

pub(crate) fn artist(params: &Value) -> Result<ResponseOutcome, PluginError> {
    let native = target_native(params, None)?;
    let Some(artist) = artist_item(&native) else {
        return Err(PluginError::not_found(format!("unknown artist {native}")));
    };
    Ok(ResponseOutcome::json(json!({
        "artist": artist,
        "top_tracks": catalog_items(&["t1", "t2"]),
        "albums": catalog_items(&["al1"]),
        "similar": [artist_item(if native == "ar1" { "ar2" } else { "ar1" })],
    })))
}

pub(crate) fn related(params: &Value) -> Result<ResponseOutcome, PluginError> {
    let seed = target_native(params, None)?;
    let items: Vec<Value> = catalog_items(&["t1", "t2", "preview1"])
        .into_iter()
        .filter(|item| item.get("native").and_then(Value::as_str) != Some(seed.as_str()))
        .collect();
    Ok(ResponseOutcome::json(json!({
        "items": items, "total": 2, "has_more": false
    })))
}

pub(crate) fn station(params: &Value) -> Result<ResponseOutcome, PluginError> {
    match param_str(params, &["action"]).unwrap_or_default() {
        "start" => {
            let seed = match requested_station(params) {
                Some("focus") => "focus".to_owned(),
                Some(other) => {
                    return Err(PluginError::not_found(format!("unknown station {other}")));
                }
                None if params.get("seed").is_some() => target_native(params, Some("seed"))?,
                None => "wave".to_owned(),
            };
            Ok(ResponseOutcome::json(json!({
                "session": format!("st-{seed}"),
                "items": catalog_items(&["t1", "t2"]),
            })))
        }
        "next" | "feedback" => {
            let session = param_str(params, &["session"])
                .ok_or_else(|| PluginError::invalid_request("missing session"))?;
            let items = if param_str(params, &["action"]) == Some("next") {
                catalog_items(&["t2"])
            } else {
                Vec::new()
            };
            Ok(ResponseOutcome::json(
                json!({ "session": session, "items": items }),
            ))
        }
        other => Err(PluginError::invalid_request(format!(
            "unknown station action {other}"
        ))),
    }
}

pub(crate) fn mixes() -> ResponseOutcome {
    let station = json!({
        "native": "focus", "kind": "playlist", "title": "Fixture Focus",
        "description": "Endless fixture station", "art_key": "cover_focus", "scope": "public"
    });
    let mut feed = vec![Mix::Station(station)];
    feed.extend(lookup_item("pl1").map(Mix::Playlist));
    ResponseOutcome::json(mixes_response(&feed))
}

pub(crate) fn library_write(params: &Value) -> Result<ResponseOutcome, PluginError> {
    match param_str(params, &["action"]).unwrap_or_default() {
        "like" | "unlike" => {
            target_native(params, Some("target"))?;
        }
        "playlist_add" | "playlist_remove" => {
            if target_native(params, Some("playlist"))? != "pl1" {
                return Err(PluginError::not_found("unknown playlist"));
            }
        }
        other => {
            return Err(PluginError::invalid_request(format!(
                "unknown library action {other}"
            )));
        }
    }
    Ok(ResponseOutcome::json(json!({})))
}

pub(crate) fn collections(params: &Value) -> Result<ResponseOutcome, PluginError> {
    let items = match param_str(params, &["collection_kind"]).unwrap_or("playlists") {
        "playlists" => catalog_items(&["pl1"]),
        "liked_tracks" => catalog_items(&["t1"]),
        "saved_albums" => catalog_items(&["al1"]),
        "followed_artists" => artist_item("ar1").into_iter().collect(),
        other => {
            return Err(PluginError::invalid_request(format!(
                "unknown collection kind {other}"
            )));
        }
    };
    let total = items.len();
    Ok(ResponseOutcome::json(json!({
        "items": items, "total": total, "has_more": false
    })))
}
