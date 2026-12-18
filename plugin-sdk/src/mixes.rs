//! The `mixes` response: personal stations and generated playlists.
//!
//! Both kinds are ordinary `playlist` items. A station is started by the host
//! with `station` `start` and the item's id in `station`; a playlist is read
//! with `collection_items`. Without an account a plugin answers with whatever
//! works anonymously, or an empty list, never with an error.

use serde::Serialize;
use serde_json::{Value, json};

/// One entry of a `mixes` response.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "mix", content = "item", rename_all = "snake_case")]
pub enum Mix {
    /// Endless station.
    Station(Value),
    /// Finite generated playlist.
    Playlist(Value),
}

/// Body of a `mixes` response.
pub fn mixes_response(mixes: &[Mix]) -> Value {
    json!({ "mixes": mixes })
}

/// Native id of the station a `station` `start` call asks for, if it names one.
pub fn requested_station(params: &Value) -> Option<&str> {
    params.get("station")?.get("native")?.as_str()
}
