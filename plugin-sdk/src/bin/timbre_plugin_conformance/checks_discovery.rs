//! Extended item metadata shape and the optional discovery operations
//! (`lyrics`, `album`, `artist`, `related`, `station`, `mixes`, typed `collections`).
//! Library writes are never exercised: they would change a real account.

use crate::args::{CheckResult, CliOptions};
use crate::checks_ops::{fail, pass, skip};
use crate::session::{PluginSession, RpcOutcome};
use serde_json::{Value, json};
use timbre_provider_sdk::{Capability, PluginHello};

/// Ids the earlier checks saw, used as targets for discovery calls.
#[derive(Default)]
pub(crate) struct Seen {
    pub(crate) tracks: Vec<String>,
    pub(crate) albums: Vec<String>,
    pub(crate) artists: Vec<String>,
    pub(crate) items: Vec<Value>,
}

impl Seen {
    pub(crate) fn absorb(&mut self, items: &[Value]) {
        for item in items {
            let native = item
                .get("native")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            match (item.get("kind").and_then(Value::as_str), native) {
                (Some("track"), Some(id)) if !self.tracks.contains(&id) => self.tracks.push(id),
                (Some("album"), Some(id)) if !self.albums.contains(&id) => self.albums.push(id),
                (Some("artist"), Some(id)) if !self.artists.contains(&id) => self.artists.push(id),
                _ => {}
            }
            for artist in item
                .get("artists")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(id) = artist.get("id").and_then(Value::as_str)
                    && !self.artists.iter().any(|a| a == id)
                {
                    self.artists.push(id.to_owned());
                }
            }
            self.items.push(item.clone());
        }
    }
}

fn is_text_list(v: &Value) -> bool {
    v.as_array()
        .is_some_and(|items| items.iter().all(Value::is_string))
}

/// Why `key` has the wrong JSON type, if it does. The host keeps mistyped
/// values in `ext`, so they would never reach a client field.
fn meta_type_error(key: &str, v: &Value) -> Option<&'static str> {
    let ok = match key {
        "release_date" => v.as_str().is_some_and(|s| {
            let parts: Vec<&str> = s.split('-').collect();
            (1..=3).contains(&parts.len())
                && parts.iter().all(|p| p.chars().all(|c| c.is_ascii_digit()))
        }),
        "genres" | "tags" => is_text_list(v),
        "bpm" | "track_count" | "play_count" | "like_count" => v.is_u64(),
        "musical_key" | "mbid" | "label" | "upc" | "album_type" | "permalink_url"
        | "description" => v.is_string(),
        "has_lyrics" | "has_synced_lyrics" | "provider_liked" => v.is_boolean(),
        "loudness" => v
            .as_object()
            .is_some_and(|m| m.values().all(Value::is_number)),
        "preview" => v.get("is_preview").is_some_and(Value::is_boolean),
        "formats" => v.as_array().is_some_and(|fs| {
            fs.iter()
                .all(|f| f.get("codec").is_some_and(Value::is_string))
        }),
        "ext" => v.is_object(),
        _ => return None,
    };
    (!ok).then_some("has the wrong JSON type")
}

pub(crate) fn check_item_metadata(seen: &Seen) -> CheckResult {
    let mut problems = Vec::new();
    for item in &seen.items {
        let Some(map) = item.as_object() else {
            continue;
        };
        for (key, value) in map {
            if let Some(why) = meta_type_error(key, value) {
                problems.push(format!("`{key}` {why}"));
            }
        }
        for artist in map
            .get("artists")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if artist.get("role").is_some_and(|r| !r.is_string()) {
                problems.push("`artists[].role` must be a string".to_owned());
            }
        }
    }
    problems.sort();
    problems.dedup();
    if problems.is_empty() {
        pass(
            "items.metadata_types",
            format!("{} item(s) carry well-typed metadata", seen.items.len()),
        )
    } else {
        fail("items.metadata_types", problems.join("; "))
    }
}

fn call(
    session: &mut PluginSession,
    opts: &CliOptions,
    op: &str,
    params: &Value,
) -> Result<Value, String> {
    match session.rpc(op, opts.account.as_ref(), params, opts.timeout)? {
        RpcOutcome::Resp(val, _) => Ok(val),
        RpcOutcome::Err(val, _) => Err(format!("{op} failed: {val}")),
    }
}

fn target(id: &str, kind: &str) -> Value {
    json!({ "id": id, "native": id.split_once('~').map_or(id, |(_, n)| n), "kind": kind })
}

fn check_lyrics(session: &mut PluginSession, opts: &CliOptions, seen: &Seen) -> CheckResult {
    let Some(track) = seen.tracks.first() else {
        return skip("ops.lyrics", "no track ids");
    };
    let val = match call(session, opts, "lyrics", &target(track, "track")) {
        Ok(v) => v,
        Err(e) => return fail("ops.lyrics", e),
    };
    let Some(entries) = val.get("lyrics").and_then(Value::as_array) else {
        return fail("ops.lyrics", "response missing `lyrics` array");
    };
    for entry in entries {
        let lines = entry.get("lines").and_then(Value::as_array);
        if lines.is_none() && !entry.get("text").is_some_and(Value::is_string) {
            return fail("ops.lyrics", "each entry needs `lines` or a `text` string");
        }
        let starts: Vec<u64> = lines
            .into_iter()
            .flatten()
            .filter_map(|l| l.get("start_ms").and_then(Value::as_u64))
            .collect();
        if starts.windows(2).any(|w| w.first() > w.get(1)) {
            return fail(
                "ops.lyrics",
                "synced `start_ms` values must not go backwards",
            );
        }
    }
    pass(
        "ops.lyrics",
        format!("{} lyrics entr(y/ies)", entries.len()),
    )
}

fn check_page(
    session: &mut PluginSession,
    opts: &CliOptions,
    id: &'static str,
    op: &str,
    params: &Value,
    head: &str,
) -> CheckResult {
    match call(session, opts, op, params) {
        Ok(val) if val.get(head).is_some_and(Value::is_object) => {
            pass(id, format!("`{head}` present"))
        }
        Ok(_) => fail(id, format!("response missing `{head}` object")),
        Err(e) => fail(id, e),
    }
}

fn check_station(session: &mut PluginSession, opts: &CliOptions) -> CheckResult {
    let start = match call(session, opts, "station", &json!({ "action": "start" })) {
        Ok(v) => v,
        Err(e) => return fail("ops.station", e),
    };
    let Some(session_id) = start.get("session").and_then(Value::as_str) else {
        return fail("ops.station", "start returned no `session` string");
    };
    let params = json!({ "action": "next", "session": session_id });
    match call(session, opts, "station", &params) {
        Ok(next) if next.get("items").is_some_and(Value::is_array) => {
            pass("ops.station", "start and next returned a session and items")
        }
        Ok(_) => fail("ops.station", "next response missing `items` array"),
        Err(e) => fail("ops.station", e),
    }
}

/// Read the feed, then open its first station and its first playlist the way
/// a client does.
fn check_mixes(session: &mut PluginSession, opts: &CliOptions) -> CheckResult {
    const ID: &str = "ops.mixes";
    let val = match call(session, opts, "mixes", &json!({})) {
        Ok(v) => v,
        Err(e) => return fail(ID, e),
    };
    let Some(mixes) = val.get("mixes").and_then(Value::as_array) else {
        return fail(ID, "response missing `mixes` array");
    };
    let mut first_station = None;
    let mut first_playlist = None;
    for entry in mixes {
        let item = entry.get("item").unwrap_or(&Value::Null);
        let field = |key: &str| item.get(key).and_then(Value::as_str);
        let Some(native) = field("native").filter(|n| is_native(n)) else {
            return fail(ID, "each `item.native` must match [A-Za-z0-9._-]{1,128}");
        };
        if field("kind") != Some("playlist") || field("title").is_none_or(str::is_empty) {
            return fail(ID, format!("`{native}` must be a titled `playlist` item"));
        }
        let first = match entry.get("mix").and_then(Value::as_str) {
            Some("station") => &mut first_station,
            Some("playlist") => &mut first_playlist,
            _ => return fail(ID, format!("`{native}` has an unknown `mix` kind")),
        };
        first.get_or_insert_with(|| target(native, "playlist"));
    }
    if let Some(station) = first_station {
        let params = json!({ "action": "start", "station": station });
        match call(session, opts, "station", &params) {
            Ok(v) if v.get("session").is_some_and(Value::is_string) => {}
            Ok(_) => return fail(ID, "a listed station started without a `session`"),
            Err(e) => return fail(ID, e),
        }
    }
    if let Some(mut params) = first_playlist {
        if let Some(map) = params.as_object_mut() {
            let id = map.get("native").cloned().unwrap_or_default();
            map.insert("collection".to_owned(), id);
            map.insert("limit".to_owned(), json!(5));
            map.insert("offset".to_owned(), json!(0));
        }
        match call(session, opts, "collection_items", &params) {
            Ok(v) if v.get("items").is_some_and(Value::is_array) => {}
            Ok(_) => return fail(ID, "a listed playlist has no `items` array"),
            Err(e) => return fail(ID, e),
        }
    }
    pass(ID, format!("{} mix(es) listed", mixes.len()))
}

fn is_native(raw: &str) -> bool {
    (1..=128).contains(&raw.len())
        && !matches!(raw, "." | "..")
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Run every discovery check the plugin's capabilities ask for.
pub(crate) fn run(
    session: &mut PluginSession,
    opts: &CliOptions,
    hello: &PluginHello,
    seen: &Seen,
    results: &mut Vec<CheckResult>,
) {
    let has = |c: Capability| hello.capabilities.contains(&c);
    results.push(check_item_metadata(seen));
    results.push(if has(Capability::Lyrics) {
        check_lyrics(session, opts, seen)
    } else {
        skip("ops.lyrics", "capability not declared")
    });
    results.push(match (has(Capability::Album), seen.albums.first()) {
        (true, Some(album)) => check_page(
            session,
            opts,
            "ops.album",
            "album",
            &target(album, "album"),
            "album",
        ),
        _ => skip("ops.album", "capability not declared or no album ids"),
    });
    results.push(match (has(Capability::Artist), seen.artists.first()) {
        (true, Some(artist)) => check_page(
            session,
            opts,
            "ops.artist",
            "artist",
            &target(artist, "artist"),
            "artist",
        ),
        _ => skip("ops.artist", "capability not declared or no artist ids"),
    });
    results.push(match (has(Capability::Related), seen.tracks.first()) {
        (true, Some(track)) => {
            let mut params = target(track, "track");
            if let Some(map) = params.as_object_mut() {
                map.insert("limit".to_owned(), json!(5));
                map.insert("offset".to_owned(), json!(0));
            }
            match call(session, opts, "related", &params) {
                Ok(v) if v.get("items").is_some_and(Value::is_array) => {
                    pass("ops.related", "items returned")
                }
                Ok(_) => fail("ops.related", "response missing `items` array"),
                Err(e) => fail("ops.related", e),
            }
        }
        _ => skip("ops.related", "capability not declared or no track ids"),
    });
    results.push(if has(Capability::Station) {
        check_station(session, opts)
    } else {
        skip("ops.station", "capability not declared")
    });
    results.push(if has(Capability::Mixes) {
        check_mixes(session, opts)
    } else {
        skip("ops.mixes", "capability not declared")
    });
    results.push(if has(Capability::TypedCollections) {
        let params = json!({ "collection_kind": "liked_tracks", "limit": 5, "offset": 0 });
        match call(session, opts, "collections", &params) {
            Ok(v) if v.get("items").is_some_and(Value::is_array) => {
                pass("ops.typed_collections", "liked_tracks listed")
            }
            Ok(_) => fail("ops.typed_collections", "response missing `items` array"),
            Err(_) if opts.account.is_none() => skip(
                "ops.typed_collections",
                "requires linked account (--account-file)",
            ),
            Err(e) => fail("ops.typed_collections", e),
        }
    } else {
        skip("ops.typed_collections", "capability not declared")
    });
    results.push(skip(
        "ops.library_write",
        "writes change a real account and are not exercised",
    ));
}
