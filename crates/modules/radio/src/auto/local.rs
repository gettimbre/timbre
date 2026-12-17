//! Seed hydration, local catalog mix-in, and lightweight Smart Source Resolver
//! annotations for Auto-Radio candidates.

use timbre_kernel::Ctx;
use timbre_kernel::catalog::{
    Catalog, RandomTracksFilter, SearchWindow, SearchWindows, Track, TrackKey, normalize_key,
};
use timbre_kernel::entities::Entities;
use timbre_kernel::entity::{ArtistCreditRef, EntityKind, EntityRef};
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::{LIBRARY_SOURCE, PlaybackFallback, ProviderItem, Providers};
use timbre_kernel::radio::AutoRadioTrack;

/// Resolved metadata of the seed track driving an Auto-Radio session.
#[derive(Clone, Debug, Default)]
pub(crate) struct SeedMeta {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) artist: Option<String>,
    pub(crate) genre: Option<String>,
    pub(crate) isrc: Option<String>,
    pub(crate) remote_ref: Option<EntityRef>,
}

/// Look up metadata for a local or remote seed track id.
pub(crate) async fn load_seed(ctx: &Ctx, user: &UserName, seed_id: &str) -> Option<SeedMeta> {
    if let Ok(remote) = EntityRef::parse_wire(EntityKind::Track, seed_id)
        && !remote.is_local()
    {
        return Some(load_remote_seed(ctx, user, seed_id, remote).await);
    }
    let catalog = ctx.ports().get::<dyn Catalog>()?;
    let work_ctx = ctx.clone();
    let id = seed_id.to_owned();
    let track = ctx
        .blocking(move || catalog.track(&work_ctx, &id))
        .await
        .ok()?
        .ok()?;
    Some(SeedMeta {
        id: track.id.clone(),
        title: track.title.clone(),
        artist: (!track.display_artist.trim().is_empty()).then(|| track.display_artist.clone()),
        genre: track.genres.first().cloned(),
        isrc: track.isrc.first().cloned(),
        remote_ref: None,
    })
}

async fn load_remote_seed(
    ctx: &Ctx,
    user: &UserName,
    seed_id: &str,
    remote: EntityRef,
) -> SeedMeta {
    if let Some(providers) = ctx.ports().get::<dyn Providers>()
        && let Some(item) = providers.cached_snapshot(user, &remote)
    {
        return seed_from_item(seed_id, remote, &item);
    }
    if let Some(entities) = ctx.ports().get::<dyn Entities>() {
        let work_ctx = ctx.clone();
        let user_c = user.clone();
        let id = seed_id.to_owned();
        if let Ok(Ok(resolved)) = ctx
            .blocking(move || {
                entities.resolve_stored(&work_ctx, &user_c, EntityKind::Track, &[&id])
            })
            .await
            && let Some(entity) = resolved
                .into_iter()
                .next()
                .and_then(|r| r.entity().cloned())
        {
            return SeedMeta {
                id: seed_id.to_owned(),
                title: entity.snapshot.title,
                artist: entity.snapshot.artists.first().map(|a| a.name.clone()),
                genre: entity.snapshot.meta.genres.first().cloned(),
                isrc: entity.snapshot.isrc,
                remote_ref: Some(remote),
            };
        }
    }
    if let Some(providers) = ctx.ports().get::<dyn Providers>()
        && let Ok(items) = providers.fetch(ctx, user, vec![remote.clone()]).await
        && let Some(item) = items.into_iter().next()
    {
        return seed_from_item(seed_id, remote, &item);
    }
    SeedMeta {
        id: seed_id.to_owned(),
        remote_ref: Some(remote),
        ..SeedMeta::default()
    }
}

fn seed_from_item(seed_id: &str, remote: EntityRef, item: &ProviderItem) -> SeedMeta {
    SeedMeta {
        id: seed_id.to_owned(),
        title: item.snapshot.title.clone(),
        artist: item.snapshot.artists.first().map(|a| a.name.clone()),
        genre: item.snapshot.meta.genres.first().cloned(),
        isrc: item.snapshot.isrc.clone(),
        remote_ref: Some(remote),
    }
}

/// Mix in local catalog tracks sharing the seed's genre or artist (or random
/// catalog tracks when no external providers are connected).
pub(crate) async fn local_candidates(
    ctx: &Ctx,
    seed: Option<&SeedMeta>,
    budget: usize,
) -> Vec<AutoRadioTrack> {
    let Some(catalog) = ctx.ports().get::<dyn Catalog>() else {
        return Vec::new();
    };
    let work_ctx = ctx.clone();
    let genre = seed.and_then(|s| s.genre.clone());
    let artist = seed.and_then(|s| s.artist.clone());
    ctx.blocking(move || {
        let mut out = Vec::new();
        if let Some(g) = genre.as_deref()
            && let Ok(tracks) = catalog.random_tracks(
                &work_ctx,
                RandomTracksFilter {
                    genre: Some(g),
                    ..RandomTracksFilter::default()
                },
                budget,
            )
        {
            out.extend(tracks.into_iter().map(local_track_to_auto));
        }
        if let Some(a) = artist.as_deref()
            && let Ok(res) = catalog.search(
                &work_ctx,
                a,
                SearchWindows {
                    tracks: SearchWindow {
                        count: budget,
                        offset: 0,
                    },
                    ..SearchWindows::default()
                },
            )
        {
            out.extend(res.tracks.items.into_iter().map(local_track_to_auto));
        }
        if out.is_empty()
            && let Ok(tracks) =
                catalog.random_tracks(&work_ctx, RandomTracksFilter::default(), budget)
        {
            out.extend(tracks.into_iter().map(local_track_to_auto));
        }
        out
    })
    .await
    .unwrap_or_default()
}

/// Tag remote candidates that already have a cached Smart Source Resolver hit
/// or a matching local library ISRC with `resolved_source`.
pub(crate) async fn annotate_resolved_sources(
    ctx: &Ctx,
    user: &UserName,
    items: &mut [AutoRadioTrack],
) {
    let fallback = ctx.ports().get::<dyn PlaybackFallback>();
    let mut isrc_lookup: Vec<(usize, String)> = Vec::new();
    for (idx, item) in items.iter_mut().enumerate() {
        if item.discovery_source == LIBRARY_SOURCE {
            continue;
        }
        if let Some(fb) = &fallback
            && let Ok(eref) = EntityRef::parse_wire(EntityKind::Track, &item.id)
            && let Some(cached) = fb.cached(user, &eref)
        {
            item.resolved_source = Some(cached.source_label().to_owned());
            continue;
        }
        if let Some(isrc) = item
            .isrc
            .as_deref()
            .and_then(|raw| normalize_key(TrackKey::Isrc, raw))
        {
            isrc_lookup.push((idx, isrc));
        }
    }
    if isrc_lookup.is_empty() {
        return;
    }
    let Some(catalog) = ctx.ports().get::<dyn Catalog>() else {
        return;
    };
    let keys: Vec<String> = isrc_lookup.iter().map(|(_, k)| k.clone()).collect();
    let work_ctx = ctx.clone();
    let hits = ctx
        .blocking(move || {
            let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
            catalog.tracks_by_key(&work_ctx, TrackKey::Isrc, &refs).ok()
        })
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    for (idx, isrc) in isrc_lookup {
        if hits.iter().any(|h| h.value == isrc)
            && let Some(item) = items.get_mut(idx)
        {
            item.resolved_source = Some(LIBRARY_SOURCE.to_owned());
        }
    }
}

pub(crate) fn items_to_tracks(source: &str, items: Vec<ProviderItem>) -> Vec<AutoRadioTrack> {
    items
        .into_iter()
        .filter(|i| i.entity_ref.kind == EntityKind::Track)
        .map(|i| AutoRadioTrack {
            id: i.entity_ref.encode_wire(),
            title: i.snapshot.title,
            artists: i.snapshot.artists,
            album_ref: i.snapshot.album_ref,
            album_name: i.snapshot.album_name,
            duration_ms: i.snapshot.duration_ms,
            isrc: i.snapshot.isrc,
            art_id: i.snapshot.art_id,
            explicit: i.snapshot.explicit,
            year: i.snapshot.year,
            discovery_source: source.to_owned(),
            resolved_source: None,
        })
        .collect()
}

fn local_track_to_auto(track: Track) -> AutoRadioTrack {
    let artists = if track.credits.is_empty() {
        if track.display_artist.trim().is_empty() {
            Vec::new()
        } else {
            vec![ArtistCreditRef {
                id: String::new(),
                name: track.display_artist,
                role: Some("main".to_owned()),
            }]
        }
    } else {
        track
            .credits
            .into_iter()
            .map(|c| ArtistCreditRef {
                id: c.artist.id,
                name: c.artist.name,
                role: Some(c.role.as_str().to_owned()),
            })
            .collect()
    };
    AutoRadioTrack {
        id: track.id,
        title: track.title,
        artists,
        album_ref: (!track.album_id.is_empty()).then_some(track.album_id),
        album_name: (!track.album.is_empty()).then_some(track.album),
        duration_ms: u64::try_from(track.duration.as_millis()).ok(),
        isrc: track.isrc.into_iter().next(),
        art_id: track.cover_art,
        explicit: None,
        year: track.year,
        discovery_source: LIBRARY_SOURCE.to_owned(),
        resolved_source: Some(LIBRARY_SOURCE.to_owned()),
    }
}
