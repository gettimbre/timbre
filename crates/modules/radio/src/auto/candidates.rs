//! Multi-source candidate harvesting for Auto-Radio:
//! 1. Native `station` sessions (e.g. Yandex "My Wave" or seeded stations)
//! 2. Native `related` track graphs (YTM, TIDAL, `SoundCloud`, Yandex)
//! 3. Cross-provider seed bridging when the seed is local or lacks discovery
//! 4. Local library mixing and Smart Source Resolver hints (`local.rs`)

use super::local::{SeedMeta, annotate_resolved_sources, items_to_tracks, local_candidates};
use timbre_kernel::Ctx;
use timbre_kernel::catalog::{TrackKey, normalize_key};
use timbre_kernel::entity::{EntityKind, EntityRef, ProviderId};
use timbre_kernel::identity::UserName;
use timbre_kernel::page::{Cursor, PageRequest};
use timbre_kernel::providers::{
    LIBRARY_SOURCE, PlaybackFallback, ProviderCapability, ProviderDiscovery, ProviderHealth,
    ProviderHealthState, ProviderStatus, Providers, SearchQuery, StationAction, StationRequest,
};
use timbre_kernel::radio::AutoRadioTrack;

/// Active upstream `Station` session state mirrored inside an Auto-Radio session.
#[derive(Clone, Debug)]
pub(crate) struct UpstreamStation {
    pub(crate) provider: ProviderId,
    pub(crate) session: String,
}

/// Candidates gathered for one Auto-Radio step.
pub(crate) struct Harvested {
    pub(crate) source: String,
    pub(crate) station: Option<UpstreamStation>,
    pub(crate) related_cursor: Option<String>,
    pub(crate) candidates: Vec<AutoRadioTrack>,
}

/// Gather candidates from active station, native related graph, bridged
/// discovery provider, and local library mix-in.
pub(crate) async fn harvest(
    ctx: &Ctx,
    user: &UserName,
    seed: Option<&SeedMeta>,
    active_station: Option<&UpstreamStation>,
    related_cursor: Option<&str>,
    limit: usize,
) -> Harvested {
    let mut candidates = Vec::new();
    let mut next_station = active_station.cloned();
    let mut next_cursor = None;
    let mut sources: Vec<String> = Vec::new();

    if let Some(st) = active_station
        && let Some((updated, items)) = call_station_next(ctx, user, st).await
    {
        sources.push(st.provider.as_str().to_owned());
        next_station = Some(updated);
        candidates.extend(items);
    } else if active_station.is_none()
        && let Some((opened, items)) = try_start_station(ctx, user, seed).await
    {
        sources.push(opened.provider.as_str().to_owned());
        next_station = Some(opened);
        candidates.extend(items);
    }

    if candidates.len() < limit
        && let Some(meta) = seed
        && let Some(remote) = &meta.remote_ref
        && let Some((src, items, cursor)) = try_related(ctx, user, remote, related_cursor).await
    {
        if !sources.contains(&src) {
            sources.push(src);
        }
        next_cursor = cursor;
        candidates.extend(items);
    }

    if candidates.len() < limit
        && let Some(meta) = seed
        && let Some((src, items)) = bridge_to_discovery(ctx, user, meta).await
    {
        if !sources.contains(&src) {
            sources.push(src);
        }
        candidates.extend(items);
    }

    let local_budget = if candidates.is_empty() {
        limit.saturating_mul(2).max(16)
    } else {
        (limit / 3).max(2)
    };
    let local = local_candidates(ctx, seed, local_budget).await;
    if !local.is_empty() {
        if !sources.iter().any(|s| s == LIBRARY_SOURCE) {
            sources.push(LIBRARY_SOURCE.to_owned());
        }
        candidates.extend(local);
    }

    annotate_resolved_sources(ctx, user, &mut candidates).await;

    let source = match sources.as_slice() {
        [] => LIBRARY_SOURCE.to_owned(),
        [only] => only.clone(),
        _ => "mixed".to_owned(),
    };
    Harvested {
        source,
        station: next_station,
        related_cursor: next_cursor,
        candidates,
    }
}

async fn provider_statuses(ctx: &Ctx, user: &UserName) -> Vec<ProviderStatus> {
    let Some(providers) = ctx.ports().get::<dyn Providers>() else {
        return Vec::new();
    };
    providers.status(ctx, user).await.unwrap_or_default()
}

fn provider_refused_for_user(ctx: &Ctx, user: &UserName, provider: &ProviderId) -> bool {
    ctx.ports()
        .get::<dyn PlaybackFallback>()
        .is_some_and(|fb| fb.is_provider_refused(user, provider))
}

fn provider_ready_for_user(
    ctx: &Ctx,
    user: &UserName,
    p: &ProviderStatus,
    cap: ProviderCapability,
) -> bool {
    p.health == ProviderHealth::Ready
        && p.health_state == ProviderHealthState::Healthy
        && p.descriptor.supports(cap)
        && (p.descriptor.account_optional || p.account_linked)
        && !provider_refused_for_user(ctx, user, &p.descriptor.id)
}

async fn try_start_station(
    ctx: &Ctx,
    user: &UserName,
    seed: Option<&SeedMeta>,
) -> Option<(UpstreamStation, Vec<AutoRadioTrack>)> {
    let discovery = ctx.ports().get::<dyn ProviderDiscovery>()?;
    let statuses = provider_statuses(ctx, user).await;
    let (provider, seed_ref) = if let Some(remote) = seed.and_then(|s| s.remote_ref.as_ref()) {
        let pid = remote.source.provider()?.clone();
        let ok = statuses.iter().any(|p| {
            p.descriptor.id == pid
                && provider_ready_for_user(ctx, user, p, ProviderCapability::Station)
        });
        ok.then_some((pid, Some(remote.clone())))?
    } else {
        let mut station_providers: Vec<&ProviderStatus> = statuses
            .iter()
            .filter(|p| provider_ready_for_user(ctx, user, p, ProviderCapability::Station))
            .collect();
        station_providers.sort_by_key(|p| {
            (
                !p.account_linked,
                p.descriptor.id.as_str() != "yandex",
                p.descriptor.id.as_str(),
            )
        });
        let chosen = station_providers.first()?;
        (chosen.descriptor.id.clone(), None)
    };
    let req = StationRequest {
        provider: provider.clone(),
        action: StationAction::Start,
        seed: seed_ref,
        station: None,
        session: None,
        event: None,
        track: None,
        position_ms: None,
    };
    let batch = discovery.station(ctx, user, req).await.ok()?;
    let items = items_to_tracks(provider.as_str(), batch.items);
    Some((
        UpstreamStation {
            provider,
            session: batch.session,
        },
        items,
    ))
}

async fn call_station_next(
    ctx: &Ctx,
    user: &UserName,
    st: &UpstreamStation,
) -> Option<(UpstreamStation, Vec<AutoRadioTrack>)> {
    if provider_refused_for_user(ctx, user, &st.provider) {
        return None;
    }
    let discovery = ctx.ports().get::<dyn ProviderDiscovery>()?;
    let req = StationRequest {
        provider: st.provider.clone(),
        action: StationAction::Next,
        seed: None,
        station: None,
        session: Some(st.session.clone()),
        event: None,
        track: None,
        position_ms: None,
    };
    let batch = discovery.station(ctx, user, req).await.ok()?;
    let items = items_to_tracks(st.provider.as_str(), batch.items);
    Some((
        UpstreamStation {
            provider: st.provider.clone(),
            session: batch.session,
        },
        items,
    ))
}

async fn try_related(
    ctx: &Ctx,
    user: &UserName,
    seed: &EntityRef,
    cursor: Option<&str>,
) -> Option<(String, Vec<AutoRadioTrack>, Option<String>)> {
    let discovery = ctx.ports().get::<dyn ProviderDiscovery>()?;
    let pid = seed.source.provider()?.clone();
    if provider_refused_for_user(ctx, user, &pid) {
        return None;
    }
    let cur = cursor.map(Cursor::new);
    let page = discovery
        .related(
            ctx,
            user,
            seed.clone(),
            PageRequest {
                limit: 25,
                cursor: cur.as_ref(),
            },
        )
        .await
        .ok()?;
    let items = items_to_tracks(pid.as_str(), page.items);
    let next = page.next.map(|c| c.as_str().to_owned());
    Some((pid.as_str().to_owned(), items, next))
}

async fn bridge_to_discovery(
    ctx: &Ctx,
    user: &UserName,
    seed: &SeedMeta,
) -> Option<(String, Vec<AutoRadioTrack>)> {
    let providers = ctx.ports().get::<dyn Providers>()?;
    let discovery = ctx.ports().get::<dyn ProviderDiscovery>()?;
    let query_text = match (seed.artist.as_deref(), seed.title.trim()) {
        (Some(artist), title) if !title.is_empty() => format!("{artist} {title}"),
        (_, title) if !title.is_empty() => title.to_owned(),
        _ => return None,
    };
    let origin = seed.remote_ref.as_ref().and_then(|r| r.source.provider());
    let statuses = provider_statuses(ctx, user).await;
    let mut candidates: Vec<&ProviderStatus> = statuses
        .iter()
        .filter(|p| {
            origin != Some(&p.descriptor.id)
                && p.descriptor.supports_search
                && provider_ready_for_user(ctx, user, p, ProviderCapability::Related)
        })
        .collect();
    candidates.sort_by_key(|p| {
        let rank = match p.descriptor.id.as_str() {
            "ytm" => 0_u8,
            "tidal" => 1,
            "yandex" => 2,
            "soundcloud" => 3,
            _ => 4,
        };
        (rank, p.descriptor.id.as_str())
    });
    let seed_isrc = seed
        .isrc
        .as_deref()
        .and_then(|raw| normalize_key(TrackKey::Isrc, raw));
    let query = SearchQuery {
        text: query_text,
        kinds: vec![EntityKind::Track],
    };
    for status in candidates.into_iter().take(2) {
        let pid = &status.descriptor.id;
        let Ok(page) = providers.search(ctx, user, pid, query.clone(), 5, 0).await else {
            continue;
        };
        let matched = page.items.items.into_iter().find(|item| {
            item.entity_ref.kind == EntityKind::Track
                && match (&seed_isrc, item.snapshot.isrc.as_deref()) {
                    (Some(s), Some(c)) => normalize_key(TrackKey::Isrc, c).is_some_and(|n| n == *s),
                    _ => true,
                }
        });
        let Some(hit) = matched else {
            continue;
        };
        let Ok(rel) = discovery
            .related(
                ctx,
                user,
                hit.entity_ref,
                PageRequest {
                    limit: 20,
                    cursor: None,
                },
            )
            .await
        else {
            continue;
        };
        let items = items_to_tracks(pid.as_str(), rel.items);
        if !items.is_empty() {
            return Some((pid.as_str().to_owned(), items));
        }
    }
    None
}
