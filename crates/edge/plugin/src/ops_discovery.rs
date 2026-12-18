//! Optional `timbre-provider-v1` operations: `lyrics`, `album`, `artist`,
//! `related`, `station`, `mixes` and `library.write`.

use crate::PluginCollectionPage;
use crate::ops_parse::{WireCollectionPageResp, WireItem, malformed, parse_item};
use crate::rpc::PluginAccount;
use crate::supervisor::PluginClient;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use timbre_kernel::Fallible;
use timbre_kernel::catalog::{LyricLine, Lyrics};
use timbre_kernel::entity::{EntityKind, EntityRef, ProviderId};
use timbre_kernel::providers::{
    AlbumPage, ArtistPage, LibraryWrite, Mix, MixKind, ProviderItem, StationBatch, StationRequest,
};

const MAX_LYRIC_TRACKS: usize = 8;
const MAX_LYRIC_LINES: usize = 4096;
const MAX_SECTION_ITEMS: usize = 500;
const MAX_MIXES: usize = 100;

#[derive(Deserialize)]
struct WireLyricsResp {
    #[serde(default)]
    lyrics: Vec<WireLyrics>,
}

#[derive(Deserialize)]
struct WireLyrics {
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    lines: Vec<WireLyricLine>,
}

#[derive(Deserialize)]
struct WireLyricLine {
    #[serde(default)]
    start_ms: Option<u64>,
    text: String,
}

#[derive(Deserialize)]
struct WireAlbumResp {
    album: WireItem,
    #[serde(default)]
    tracks: Vec<WireItem>,
}

#[derive(Deserialize)]
struct WireArtistResp {
    artist: WireItem,
    #[serde(default)]
    top_tracks: Vec<WireItem>,
    #[serde(default)]
    albums: Vec<WireItem>,
    #[serde(default)]
    similar: Vec<WireItem>,
}

#[derive(Deserialize)]
struct WireStationResp {
    session: String,
    #[serde(default)]
    items: Vec<WireItem>,
}

#[derive(Deserialize)]
struct WireMixesResp {
    mixes: Vec<WireMix>,
}

#[derive(Deserialize)]
struct WireMix {
    mix: String,
    item: WireItem,
}

fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Fallible<T> {
    serde_json::from_value(value).map_err(|_| malformed())
}

fn parse_all(provider: &ProviderId, raw: Vec<WireItem>) -> Fallible<Vec<ProviderItem>> {
    raw.into_iter()
        .take(MAX_SECTION_ITEMS)
        .map(|item| parse_item(provider, item))
        .collect()
}

/// `None` for a mix kind this host does not know, so a newer plugin keeps the
/// rest of its feed.
fn parse_mix(provider: &ProviderId, raw: WireMix) -> Fallible<Option<Mix>> {
    let Some(kind) = MixKind::parse(&raw.mix) else {
        return Ok(None);
    };
    let item = parse_item(provider, raw.item)?;
    if item.entity_ref.kind != EntityKind::Playlist {
        return Err(malformed());
    }
    Ok(Some(Mix { kind, item }))
}

fn ref_params(target: &EntityRef) -> Value {
    json!({
        "id": target.encode_wire(),
        "native": target.native.as_str(),
        "kind": target.kind.as_str(),
    })
}

fn lyrics_from_wire(raw: WireLyrics) -> Option<Lyrics> {
    let timed: Vec<LyricLine> = raw
        .lines
        .into_iter()
        .take(MAX_LYRIC_LINES)
        .map(|line| LyricLine {
            start: line.start_ms.map(Duration::from_millis),
            text: Arc::from(line.text),
            words: Vec::new(),
        })
        .collect();
    let lines = if timed.is_empty() {
        raw.text?
            .lines()
            .take(MAX_LYRIC_LINES)
            .map(|text| LyricLine {
                start: None,
                text: Arc::from(text),
                words: Vec::new(),
            })
            .collect()
    } else {
        timed
    };
    if lines.is_empty() {
        return None;
    }
    Some(Lyrics {
        language: raw.language.filter(|l| !l.is_empty()),
        description: raw.description.filter(|d| !d.is_empty()),
        synced: lines.iter().all(|l| l.start.is_some()),
        lines,
    })
}

impl PluginClient {
    /// `lyrics`: plain and synced lyrics of `track`.
    ///
    /// # Errors
    /// Returns the plugin failure or a malformed-payload violation.
    pub async fn lyrics(
        &self,
        account: Option<PluginAccount>,
        track: &EntityRef,
        deadline: Duration,
    ) -> Fallible<Vec<Lyrics>> {
        let value = self
            .call("lyrics", account, ref_params(track), deadline)
            .await?;
        let wire: WireLyricsResp = decode(value)?;
        Ok(wire
            .lyrics
            .into_iter()
            .take(MAX_LYRIC_TRACKS)
            .filter_map(lyrics_from_wire)
            .collect())
    }

    /// `album`: album metadata and tracklist.
    ///
    /// # Errors
    /// Returns the plugin failure or a malformed-payload violation.
    pub async fn album(
        &self,
        provider: &ProviderId,
        account: Option<PluginAccount>,
        album: &EntityRef,
        deadline: Duration,
    ) -> Fallible<AlbumPage> {
        let value = self
            .call("album", account, ref_params(album), deadline)
            .await?;
        let wire: WireAlbumResp = decode(value)?;
        Ok(AlbumPage {
            album: parse_item(provider, wire.album)?,
            tracks: parse_all(provider, wire.tracks)?,
        })
    }

    /// `artist`: artist metadata, top tracks, discography and similar artists.
    ///
    /// # Errors
    /// Returns the plugin failure or a malformed-payload violation.
    pub async fn artist(
        &self,
        provider: &ProviderId,
        account: Option<PluginAccount>,
        artist: &EntityRef,
        deadline: Duration,
    ) -> Fallible<ArtistPage> {
        let value = self
            .call("artist", account, ref_params(artist), deadline)
            .await?;
        let wire: WireArtistResp = decode(value)?;
        Ok(ArtistPage {
            artist: parse_item(provider, wire.artist)?,
            top_tracks: parse_all(provider, wire.top_tracks)?,
            albums: parse_all(provider, wire.albums)?,
            similar: parse_all(provider, wire.similar)?,
        })
    }

    /// `related`: tracks similar to `seed`.
    ///
    /// # Errors
    /// Returns the plugin failure or a malformed-payload violation.
    pub async fn related(
        &self,
        provider: &ProviderId,
        account: Option<PluginAccount>,
        seed: &EntityRef,
        limit: usize,
        offset: usize,
        deadline: Duration,
    ) -> Fallible<PluginCollectionPage> {
        let mut params = ref_params(seed);
        if let Some(map) = params.as_object_mut() {
            map.insert("limit".to_owned(), json!(limit));
            map.insert("offset".to_owned(), json!(offset));
        }
        let value = self.call("related", account, params, deadline).await?;
        let wire: WireCollectionPageResp = decode(value)?;
        Ok(PluginCollectionPage {
            items: parse_all(provider, wire.items)?,
            total: wire.total,
            has_more: wire.has_more,
        })
    }

    /// `station`: start, continue or give feedback to a radio session.
    ///
    /// # Errors
    /// Returns the plugin failure or a malformed-payload violation.
    pub async fn station(
        &self,
        account: Option<PluginAccount>,
        request: &StationRequest,
        deadline: Duration,
    ) -> Fallible<StationBatch> {
        let mut params = serde_json::Map::new();
        params.insert("action".to_owned(), json!(request.action.as_str()));
        if let Some(seed) = &request.seed {
            params.insert("seed".to_owned(), ref_params(seed));
        }
        if let Some(station) = &request.station {
            params.insert("station".to_owned(), ref_params(station));
        }
        if let Some(session) = &request.session {
            params.insert("session".to_owned(), json!(session));
        }
        if let Some(event) = request.event {
            params.insert("event".to_owned(), json!(event.as_str()));
        }
        if let Some(track) = &request.track {
            params.insert("track".to_owned(), ref_params(track));
        }
        if let Some(position) = request.position_ms {
            params.insert("position_ms".to_owned(), json!(position));
        }
        let value = self
            .call("station", account, Value::Object(params), deadline)
            .await?;
        let wire: WireStationResp = decode(value)?;
        if wire.session.is_empty() {
            return Err(malformed());
        }
        Ok(StationBatch {
            session: wire.session,
            items: parse_all(&request.provider, wire.items)?,
        })
    }

    /// `mixes`: personal stations and generated playlists.
    ///
    /// # Errors
    /// Returns the plugin failure or a malformed-payload violation.
    pub async fn mixes(
        &self,
        provider: &ProviderId,
        account: Option<PluginAccount>,
        deadline: Duration,
    ) -> Fallible<Vec<Mix>> {
        let value = self.call("mixes", account, json!({}), deadline).await?;
        let wire: WireMixesResp = decode(value)?;
        wire.mixes
            .into_iter()
            .take(MAX_MIXES)
            .filter_map(|raw| parse_mix(provider, raw).transpose())
            .collect()
    }

    /// `library.write`: like/unlike or edit a playlist on the provider account.
    ///
    /// # Errors
    /// Returns the plugin failure.
    pub async fn library_write(
        &self,
        account: Option<PluginAccount>,
        change: &LibraryWrite,
        deadline: Duration,
    ) -> Fallible {
        let params = match change {
            LibraryWrite::Like { target, liked } => json!({
                "action": if *liked { "like" } else { "unlike" },
                "target": ref_params(target),
            }),
            LibraryWrite::PlaylistTracks {
                playlist,
                tracks,
                add,
            } => json!({
                "action": if *add { "playlist_add" } else { "playlist_remove" },
                "playlist": ref_params(playlist),
                "tracks": tracks.iter().map(ref_params).collect::<Vec<_>>(),
            }),
        };
        self.call("library.write", account, params, deadline)
            .await?;
        Ok(())
    }
}
