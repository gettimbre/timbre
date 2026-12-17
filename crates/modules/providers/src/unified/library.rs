//! Local library and user favorites harvesting for unified search.
//!
//! Queries both the scanned local `Catalog` and the user's starred remote
//! entities (`Activity` + `Entities` under `IdScope::Federated`) so starred
//! tracks from any source lift to the top section without duplicating remote
//! hits below.

use super::dedup::RawCandidate;
use super::local_entities::{local_album_candidate, local_artist_candidate};
use super::normalize::{canonical_phrase, canonical_tokens};
use super::quality::{rank_local_track, rank_remote_snapshot};
use std::collections::{HashMap, HashSet};
use timbre_kernel::activity::{Activity, ItemKind};
use timbre_kernel::catalog::{Catalog, SearchWindow, SearchWindows, Track};
use timbre_kernel::entities::Entities;
use timbre_kernel::entity::{
    AccountView, ArtistCreditRef, Delivery, EntityKind, EntityRef, ProviderId,
};
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::{LIBRARY_SOURCE, ProviderHealth, SearchQuery};
use timbre_kernel::{Ctx, Fallible, IdScope, MAX_PAGE_LIMIT, PageRequest};

/// Cap on starred track ids scanned when matching user favorites.
const MAX_STARRED_TRACKS: usize = 500;
pub(super) const LIBRARY_SOURCE_NAME: &str = "Library";

/// Harvest local catalog matches and matching starred remote tracks in one
/// blocking turn, returning both the raw candidates and the user's starred track
/// id set for tagging live provider hits.
pub(crate) fn search_library_and_favorites(
    ctx: &Ctx,
    user: &UserName,
    query: &SearchQuery,
    limit: usize,
    accounts: &AccountView,
    provider_names: &HashMap<String, String>,
) -> Fallible<(Vec<RawCandidate>, HashSet<String>)> {
    let starred_ids = load_starred_track_ids(ctx, user);
    let mut candidates = Vec::new();
    let per_kind = limit.clamp(1, MAX_PAGE_LIMIT);

    if let Some(catalog) = ctx.ports().get::<dyn Catalog>() {
        let windows = SearchWindows {
            artists: SearchWindow {
                count: if query.wants(EntityKind::Artist) {
                    per_kind.min(10)
                } else {
                    0
                },
                offset: 0,
            },
            albums: SearchWindow {
                count: if query.wants(EntityKind::Album) {
                    per_kind.min(12)
                } else {
                    0
                },
                offset: 0,
            },
            tracks: SearchWindow {
                count: if query.wants(EntityKind::Track) {
                    per_kind
                } else {
                    0
                },
                offset: 0,
            },
        };
        let found = catalog.search(ctx, &query.text, windows)?;
        for (idx, track) in found.tracks.items.into_iter().enumerate() {
            let is_fav = starred_ids.contains(&track.id);
            candidates.push(local_track_candidate(track, is_fav, idx));
        }
        for (idx, album) in found.albums.items.into_iter().enumerate() {
            candidates.push(local_album_candidate(album, idx));
        }
        for (idx, artist) in found.artists.items.into_iter().enumerate() {
            candidates.push(local_artist_candidate(artist, idx));
        }
    }

    if query.wants(EntityKind::Track) && !starred_ids.is_empty() {
        candidates.extend(matching_starred_remote_tracks(
            ctx,
            user,
            &query.text,
            &starred_ids,
            accounts,
            provider_names,
            per_kind,
        ));
    }

    Ok((candidates, starred_ids))
}

/// Read up to [`MAX_STARRED_TRACKS`] starred track ids for `user` across both
/// local library and federated remote tracks.
pub(crate) fn load_starred_track_ids(ctx: &Ctx, user: &UserName) -> HashSet<String> {
    let Some(activity) = ctx.ports().get::<dyn Activity>() else {
        return HashSet::new();
    };
    let fed_ctx = ctx.with_id_scope(IdScope::Federated);
    let mut ids = HashSet::new();
    let mut cursor = None;
    while ids.len() < MAX_STARRED_TRACKS {
        let remaining = MAX_STARRED_TRACKS.saturating_sub(ids.len());
        let page_limit = remaining.min(MAX_PAGE_LIMIT);
        let Ok(page) = activity.starred(
            &fed_ctx,
            user,
            ItemKind::Track,
            PageRequest {
                limit: page_limit,
                cursor: cursor.as_ref(),
            },
        ) else {
            break;
        };
        if page.items.is_empty() {
            break;
        }
        for item in page.items {
            ids.insert(item.id);
        }
        cursor = page.next;
        if cursor.is_none() {
            break;
        }
    }
    ids
}

fn matching_starred_remote_tracks(
    ctx: &Ctx,
    user: &UserName,
    query_text: &str,
    starred_ids: &HashSet<String>,
    accounts: &AccountView,
    provider_names: &HashMap<String, String>,
    limit: usize,
) -> Vec<RawCandidate> {
    let Some(entities) = ctx.ports().get::<dyn Entities>() else {
        return Vec::new();
    };
    let remote_ids: Vec<&str> = starred_ids
        .iter()
        .map(String::as_str)
        .filter(|id| id.contains('~'))
        .collect();
    if remote_ids.is_empty() {
        return Vec::new();
    }
    let query_canon = canonical_phrase(query_text);
    let query_tokens = canonical_tokens(query_text);
    if query_canon.is_empty() && query_tokens.is_empty() {
        return Vec::new();
    }
    let fed_ctx = ctx.with_id_scope(IdScope::Federated);
    let mut out = Vec::new();
    for chunk in remote_ids.chunks(MAX_PAGE_LIMIT) {
        let Ok(resolved) = entities.resolve_stored(&fed_ctx, user, EntityKind::Track, chunk) else {
            continue;
        };
        for item in resolved {
            let Some(entity) = item.entity() else {
                continue;
            };
            if !snapshot_matches_query(&entity.snapshot, &query_canon, &query_tokens) {
                continue;
            }
            let Ok(eref) = EntityRef::parse_wire(EntityKind::Track, &entity.canonical_id) else {
                continue;
            };
            let Some(pid) = eref.source.provider() else {
                continue;
            };
            let delivery = entity
                .sources
                .iter()
                .find(|s| s.source.provider() == Some(pid))
                .map_or(Delivery::Bytes, |s| s.delivery);
            let provider_playable = provider_account_playable(accounts, pid);
            let (playable, quality) =
                rank_remote_snapshot(pid.as_str(), delivery, &entity.snapshot, provider_playable);
            let source_name = provider_names
                .get(pid.as_str())
                .cloned()
                .unwrap_or_else(|| pid.as_str().to_owned());
            let snap = &entity.snapshot;
            out.push(RawCandidate {
                id: entity.canonical_id.clone(),
                source: pid.as_str().to_owned(),
                source_name,
                kind: EntityKind::Track,
                title: snap.title.clone(),
                artists: snap.artists.clone(),
                album_ref: snap.album_ref.clone(),
                album_name: snap.album_name.clone(),
                duration_ms: snap.duration_ms,
                isrc: snap.isrc.clone(),
                art_id: snap.art_id.clone(),
                explicit: snap.explicit,
                track_number: snap.track_number,
                disc_number: snap.disc_number,
                year: snap.year,
                delivery,
                playable,
                is_preview: snap.meta.preview.is_some_and(|p| p.is_preview),
                quality,
                in_library: false,
                is_favorite: true,
                playable_formats: snap.playable_formats.clone(),
                provider_liked: snap.provider_liked,
                region: snap.region.clone(),
                meta: snap.meta.clone(),
                source_rank: out.len(),
            });
            if out.len() >= limit {
                return out;
            }
        }
    }
    out
}

fn provider_account_playable(accounts: &AccountView, pid: &ProviderId) -> bool {
    accounts
        .get(pid)
        .is_some_and(|st| st.health == ProviderHealth::Ready && (!st.requires_account || st.linked))
}

fn snapshot_matches_query(
    snap: &timbre_kernel::entity::EntitySnapshot,
    query_canon: &str,
    query_tokens: &[String],
) -> bool {
    let title = canonical_phrase(&snap.title);
    let artist = canonical_phrase(
        &snap
            .artists
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>()
            .join(" "),
    );
    let album = snap.album_name.as_deref().map_or_default(canonical_phrase);
    if title.contains(query_canon) || artist.contains(query_canon) || album.contains(query_canon) {
        return true;
    }
    let combined = format!("{title} {artist} {album}");
    !query_tokens.is_empty()
        && query_tokens
            .iter()
            .all(|token| combined.contains(token.as_str()))
}

fn local_track_candidate(track: Track, is_favorite: bool, rank: usize) -> RawCandidate {
    let quality = rank_local_track(&track);
    let artists: Vec<ArtistCreditRef> = if track.credits.is_empty() {
        if track.display_artist.trim().is_empty() {
            Vec::new()
        } else {
            vec![ArtistCreditRef {
                id: String::new(),
                name: track.display_artist.clone(),
                role: Some("main".to_owned()),
            }]
        }
    } else {
        track
            .credits
            .iter()
            .filter(|c| matches!(c.role.as_str(), "artist" | "albumartist" | "featured"))
            .map(|c| ArtistCreditRef {
                id: c.artist.id.clone(),
                name: c.artist.name.clone(),
                role: Some(if c.role == "artist" {
                    "main".to_owned()
                } else {
                    c.role.clone()
                }),
            })
            .collect()
    };
    let explicit = track
        .explicit_status
        .map(|s| matches!(s, timbre_kernel::catalog::ExplicitStatus::Explicit));
    RawCandidate {
        id: track.id,
        source: LIBRARY_SOURCE.to_owned(),
        source_name: LIBRARY_SOURCE_NAME.to_owned(),
        kind: EntityKind::Track,
        title: track.title,
        artists,
        album_ref: Some(track.album_id),
        album_name: Some(track.album),
        duration_ms: u64::try_from(track.duration.as_millis()).ok(),
        isrc: track.isrc.into_iter().next(),
        art_id: track.cover_art,
        explicit,
        track_number: track.track_number,
        disc_number: track.disc_number,
        year: track.year,
        delivery: Delivery::Bytes,
        playable: true,
        is_preview: false,
        quality,
        in_library: true,
        is_favorite,
        playable_formats: track.codec.into_iter().collect(),
        provider_liked: None,
        region: None,
        meta: timbre_kernel::entity::EntityMeta {
            genres: track.genres,
            tags: track.moods,
            bpm: track.bpm,
            mbid: track.musicbrainz_id,
            description: track.comment,
            ..timbre_kernel::entity::EntityMeta::default()
        },
        source_rank: rank,
    }
}
