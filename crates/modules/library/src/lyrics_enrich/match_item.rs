//! Metadata extraction, candidate ranking, and lyrics classification helpers
//! for origin and cross-provider lyrics resolution.

use timbre_edge_lyrics::{
    CandidateMeta, MAX_TIMESTAMP_OVERFLOW_MS, primary_artist, score_track_candidate,
    strip_edition_noise,
};
use timbre_kernel::catalog::{Lyrics, TrackKey, normalize_key};
use timbre_kernel::entities::Entities;
use timbre_kernel::entity::{EntityKind, EntityRef, EntitySnapshot};
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::{ProviderHealth, ProviderItem, ProviderStatus, Providers};
use timbre_kernel::{Ctx, Failure};

/// Normalized track metadata used across provider search and public APIs.
#[derive(Clone, Debug)]
pub(crate) struct TrackMeta {
    pub(crate) artist: String,
    pub(crate) title: String,
    pub(crate) album: Option<String>,
    pub(crate) duration_ms: Option<u64>,
    pub(crate) isrc: Vec<String>,
}

/// Outcome from querying origin or cross-provider lyrics.
pub(crate) enum ProviderLyricsOutcome {
    Synced {
        source: String,
        lyrics: Vec<Lyrics>,
    },
    Plain {
        source: String,
        lyrics: Vec<Lyrics>,
        had_transient: bool,
    },
    Miss {
        had_transient: bool,
        fatal_if_unmatched: Option<Box<dyn Failure>>,
    },
}

/// Returns `true` when `list` contains at least one synced track with timed lines.
pub(crate) fn has_synced(list: &[Lyrics]) -> bool {
    list.iter()
        .any(|item| item.synced && item.lines.iter().any(|line| line.start.is_some()))
}

/// Reorder `list` so synced transcriptions always precede plain ones.
pub(crate) fn order_synced_first(mut list: Vec<Lyrics>) -> Vec<Lyrics> {
    list.sort_by_key(|item| {
        let is_synced = item.synced && item.lines.iter().any(|line| line.start.is_some());
        std::cmp::Reverse(is_synced)
    });
    list
}

/// Return `true` when the provider's circuit breaker currently rejects calls.
pub(crate) fn is_circuit_open(status: &ProviderStatus) -> bool {
    status.retry_after_secs.is_some_and(|secs| secs > 0)
}

/// Load remote track metadata from memory snapshot cache, stored entities, or
/// (only if needed and not open-circuit) `Providers::fetch`.
pub(crate) async fn load_remote_meta(
    ctx: &Ctx,
    user: &UserName,
    track: &EntityRef,
    statuses: &[ProviderStatus],
) -> Option<TrackMeta> {
    if let Some(providers) = ctx.ports().get::<dyn Providers>()
        && let Some(item) = providers.cached_snapshot(user, track)
        && let Some(meta) = meta_from_snapshot(&item.snapshot)
    {
        return Some(meta);
    }
    if let Some(entities) = ctx.ports().get::<dyn Entities>() {
        let id = track.encode_wire();
        let user_c = user.clone();
        let e_ctx = ctx.clone();
        if let Ok(Ok(resolved)) = ctx
            .blocking(move || entities.resolve_stored(&e_ctx, &user_c, EntityKind::Track, &[&id]))
            .await
            && let Some(entity) = resolved
                .into_iter()
                .next()
                .and_then(|o| o.entity().cloned())
            && let Some(meta) = meta_from_snapshot(&entity.snapshot)
        {
            return Some(meta);
        }
    }
    let origin = track.source.provider()?;
    if statuses
        .iter()
        .find(|s| &s.descriptor.id == origin)
        .is_some_and(|s| is_circuit_open(s) || s.health != ProviderHealth::Ready)
    {
        return None;
    }
    let providers = ctx.ports().get::<dyn Providers>()?;
    let fetched = providers.fetch(ctx, user, vec![track.clone()]).await.ok()?;
    fetched
        .iter()
        .find(|item| item.entity_ref == *track)
        .and_then(|item| meta_from_snapshot(&item.snapshot))
}

fn meta_from_snapshot(snapshot: &EntitySnapshot) -> Option<TrackMeta> {
    if snapshot.title.trim().is_empty() {
        return None;
    }
    let artist = snapshot
        .artists
        .iter()
        .map(|c| c.name.as_str())
        .filter(|s| !s.trim().is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    let duration_ms = match snapshot.meta.preview {
        Some(preview) if preview.is_preview => preview.full_duration_ms.or(snapshot.duration_ms),
        _ => snapshot.duration_ms,
    };
    let isrc: Vec<String> = snapshot
        .isrc
        .as_deref()
        .and_then(|raw| normalize_key(TrackKey::Isrc, raw))
        .into_iter()
        .collect();
    Some(TrackMeta {
        artist,
        title: snapshot.title.clone(),
        album: snapshot.album_name.clone(),
        duration_ms,
        isrc,
    })
}

pub(crate) fn build_search_text(meta: &TrackMeta) -> String {
    let artist = primary_artist(&meta.artist);
    let title = strip_edition_noise(&meta.title);
    match (artist.trim(), title.trim()) {
        ("", t) => t.to_owned(),
        (a, "") => a.to_owned(),
        (a, t) => format!("{a} {t}"),
    }
}

pub(crate) fn rank_provider_items(meta: &TrackMeta, items: &[ProviderItem]) -> Vec<EntityRef> {
    let mut ranked: Vec<(u32, EntityRef)> = Vec::new();
    for item in items {
        if item.entity_ref.kind != EntityKind::Track {
            continue;
        }
        if let Some(score) = score_provider_item(meta, &item.snapshot) {
            ranked.push((score, item.entity_ref.clone()));
        }
    }
    ranked.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    ranked.into_iter().map(|(_, r)| r).collect()
}

fn score_provider_item(meta: &TrackMeta, snap: &EntitySnapshot) -> Option<u32> {
    if let Some(cand_isrc) = snap
        .isrc
        .as_deref()
        .and_then(|raw| normalize_key(TrackKey::Isrc, raw))
        && meta.isrc.iter().any(|want| want == &cand_isrc)
    {
        return Some(1_000);
    }
    let artist = snap
        .artists
        .iter()
        .map(|c| c.name.as_str())
        .filter(|s| !s.trim().is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    let aliases: Vec<String> = snap
        .artists
        .iter()
        .map(|c| c.name.clone())
        .filter(|s| !s.trim().is_empty())
        .collect();
    let cand_dur = match snap.meta.preview {
        Some(preview) if preview.is_preview => preview.full_duration_ms.or(snap.duration_ms),
        _ => snap.duration_ms,
    };
    score_track_candidate(
        &meta.artist,
        &meta.title,
        meta.album.as_deref(),
        meta.duration_ms,
        CandidateMeta {
            artist: &artist,
            artist_aliases: &aliases,
            title: &snap.title,
            album: snap.album_name.as_deref(),
            duration_ms: cand_dur,
        },
    )
}

pub(crate) fn classify_provider_lyrics(
    source: &str,
    list: Vec<Lyrics>,
    max_duration_ms: Option<u64>,
) -> ProviderLyricsOutcome {
    let cap_ms = max_duration_ms
        .filter(|&d| d > 0)
        .map(|d| d.saturating_add(MAX_TIMESTAMP_OVERFLOW_MS));
    let mut synced_list = Vec::new();
    let mut plain_list = Vec::new();

    for entry in list {
        let non_empty = entry
            .lines
            .iter()
            .filter(|l| !l.text.trim().is_empty())
            .count();
        if non_empty == 0 {
            continue;
        }
        let has_timed = entry.synced && entry.lines.iter().any(|l| l.start.is_some());
        if has_timed {
            let within_cap = cap_ms.is_none_or(|cap| {
                entry
                    .lines
                    .iter()
                    .filter_map(|l| l.start)
                    .all(|t| u64::try_from(t.as_millis()).unwrap_or(u64::MAX) <= cap)
            });
            if within_cap {
                synced_list.push(entry);
            }
        } else {
            plain_list.push(entry);
        }
    }

    if !synced_list.is_empty() {
        return ProviderLyricsOutcome::Synced {
            source: source.to_owned(),
            lyrics: synced_list,
        };
    }
    if !plain_list.is_empty() {
        return ProviderLyricsOutcome::Plain {
            source: source.to_owned(),
            lyrics: plain_list,
            had_transient: false,
        };
    }
    ProviderLyricsOutcome::Miss {
        had_transient: false,
        fatal_if_unmatched: None,
    }
}
