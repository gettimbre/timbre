//! Finding a playable copy of a remote track: the local library first, then
//! other ready providers.

use super::matching::{Candidate, TrackFacts, Verdict, assess};
use super::priority::{eligible_providers, higher_priority_providers, local_quality_rank};
use super::race::first_in_order;
use crate::browse;
use crate::log_events::{FALLBACK_SOURCE_FAILED, FALLBACK_UNRESOLVED};
use crate::open;
use crate::service::ProvidersCore;
use std::sync::Arc;
use std::time::Duration;
use timbre_kernel::catalog::{Catalog, SearchWindow, SearchWindows, TrackKey};
use timbre_kernel::entities::Entities;
use timbre_kernel::entity::{Delivery, EntityKind, EntityRef, EntitySnapshot, ProviderId};
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::{
    FallbackTarget, LIBRARY_SOURCE, MatchMethod, ProviderItem, ResolvedFallback, SearchQuery,
    StreamHead,
};
use timbre_kernel::{Ctx, Failure, Fallible, log};

const SEARCH_LIMIT: usize = 10;
/// One slow provider must not hold playback for long while still letting
/// anonymous sources warm up on cold fallback searches.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(6);
/// Tighter budget when proactively checking a higher-priority lossless source.
const PREFERRED_SEARCH_TIMEOUT: Duration = Duration::from_secs(2);
/// Best-scored candidates of one provider whose stream is probed.
const PROBED_PER_PROVIDER: usize = 3;
const NO_MATCH: &str = "no_match";

/// Smart Source Resolver: proactively look up a strictly higher-priority
/// source (`Local (FLAC/ALAC > lossy) -> Lossless providers -> lower tiers`).
pub(super) async fn resolve_preferred(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    user: &UserName,
    track: &EntityRef,
) -> Fallible<Option<ResolvedFallback>> {
    let Some(facts) = track_facts(core, ctx, user, track).await else {
        return Ok(None);
    };
    if let Some(Ok(found)) = from_library(ctx, &facts).await? {
        return Ok(Some(found));
    }
    let Some(origin) = track.source.provider() else {
        return Ok(None);
    };
    let higher = higher_priority_providers(core, user, origin);
    if higher.is_empty() {
        return Ok(None);
    }
    let queries = search_queries(&facts);
    if queries.is_empty() {
        return Ok(None);
    }
    let searches = higher
        .into_iter()
        .map(|p| {
            from_provider(
                core,
                ctx,
                user,
                p,
                &queries,
                &facts,
                PREFERRED_SEARCH_TIMEOUT,
            )
        })
        .collect();
    Ok(first_in_order(searches).await.ok())
}

fn search_queries(facts: &TrackFacts) -> Vec<SearchQuery> {
    facts
        .queries()
        .into_iter()
        .filter(|text| !text.is_empty())
        .map(|text| SearchQuery {
            text,
            kinds: vec![EntityKind::Track],
        })
        .collect()
}

pub(super) fn fallback_queries(facts: &TrackFacts) -> Vec<SearchQuery> {
    let mut queries = search_queries(facts);
    if let Some(isrc) = &facts.isrc
        && !queries.iter().any(|q| q.text == *isrc)
    {
        queries.push(SearchQuery {
            text: isrc.clone(),
            kinds: vec![EntityKind::Track],
        });
    }
    queries
}

pub(super) async fn resolve(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    user: &UserName,
    track: &EntityRef,
) -> Fallible<Option<ResolvedFallback>> {
    let Some(facts) = track_facts(core, ctx, user, track).await else {
        unresolved(ctx, track, &["track=no_metadata".to_owned()]);
        return Ok(None);
    };
    let mut misses = Vec::new();
    match from_library(ctx, &facts).await? {
        Some(Ok(found)) => return Ok(Some(found)),
        Some(Err(miss)) => misses.push(miss),
        None => {}
    }
    match from_providers(core, ctx, user, track, &facts).await {
        Ok(found) => Ok(Some(found)),
        Err(more) => {
            misses.extend(more);
            unresolved(ctx, track, &misses);
            Ok(None)
        }
    }
}

/// `source=reason` of a source that gave no playable copy.
fn miss(source: &str, reason: &str) -> String {
    format!("{source}={reason}")
}

fn unresolved(ctx: &Ctx, track: &EntityRef, misses: &[String]) {
    log!(
        ctx,
        info,
        FALLBACK_UNRESOLVED,
        track = track.encode_wire(),
        sources = if misses.is_empty() {
            "none".to_owned()
        } else {
            misses.join(" ")
        }
    );
}

/// Metadata of `track` from memory, then stored entities, then the
/// provider's own metadata call.
async fn track_facts(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    user: &UserName,
    track: &EntityRef,
) -> Option<TrackFacts> {
    if let Some(item) = core.snapshots().and_then(|cache| cache.get(user, track))
        && let Some(facts) = facts_of(&item.snapshot)
    {
        return Some(facts);
    }
    if let Some(snapshot) = stored_snapshot(ctx, user, track).await
        && let Some(facts) = facts_of(&snapshot)
    {
        return Some(facts);
    }
    let fetched = browse::fetch(core, ctx, user, vec![track.clone()])
        .await
        .ok()?;
    fetched
        .iter()
        .find(|item| item.entity_ref == *track)
        .and_then(|item| facts_of(&item.snapshot))
}

fn facts_of(snapshot: &EntitySnapshot) -> Option<TrackFacts> {
    let duration_ms = match snapshot.meta.preview {
        Some(preview) if preview.is_preview => preview.full_duration_ms,
        _ => snapshot.duration_ms,
    };
    TrackFacts::new(
        &snapshot.title,
        snapshot.artists.first().map(|credit| credit.name.as_str()),
        duration_ms,
        snapshot.isrc.as_deref(),
    )
}

async fn stored_snapshot(ctx: &Ctx, user: &UserName, track: &EntityRef) -> Option<EntitySnapshot> {
    let entities = ctx.ports().get::<dyn Entities>()?;
    let id = track.encode_wire();
    let user = user.clone();
    let work_ctx = ctx.clone();
    let resolved = ctx
        .blocking(move || entities.resolve_stored(&work_ctx, &user, EntityKind::Track, &[&id]))
        .await
        .ok()?
        .ok()?;
    resolved
        .into_iter()
        .next()?
        .entity()
        .map(|entity| entity.snapshot.clone())
}

/// `None` when there is no library to ask.
async fn from_library(
    ctx: &Ctx,
    facts: &TrackFacts,
) -> Fallible<Option<Result<ResolvedFallback, String>>> {
    let Some(catalog) = ctx.ports().get::<dyn Catalog>() else {
        return Ok(None);
    };
    let facts = facts.clone();
    let work_ctx = ctx.clone();
    let found = ctx
        .blocking(move || library_match(&work_ctx, &*catalog, &facts))
        .await?;
    Ok(Some(match found {
        Ok(Some(found)) => Ok(found),
        Ok(None) => Err(miss(LIBRARY_SOURCE, NO_MATCH)),
        Err(failure) => {
            skipped(ctx, LIBRARY_SOURCE, &*failure);
            Err(miss(LIBRARY_SOURCE, failure.code().as_str()))
        }
    }))
}

fn library_match(
    ctx: &Ctx,
    catalog: &dyn Catalog,
    facts: &TrackFacts,
) -> Fallible<Option<ResolvedFallback>> {
    let library = |track_id: String, match_method: MatchMethod| ResolvedFallback {
        target: FallbackTarget::Library { track_id },
        match_method,
    };
    if let Some(isrc) = &facts.isrc
        && let Some((_, track_id)) = catalog
            .tracks_by_key(ctx, TrackKey::Isrc, &[isrc.as_str()])?
            .into_iter()
            .map(|hit| {
                let rank = catalog
                    .track(ctx, &hit.track_id)
                    .ok()
                    .map_or((0_u8, 0_u32), |tr| local_quality_rank(&tr));
                (rank, hit.track_id)
            })
            .max_by_key(|(rank, _)| *rank)
    {
        return Ok(Some(library(track_id, MatchMethod::Isrc)));
    }
    for query in facts.queries() {
        if query.is_empty() {
            continue;
        }
        let windows = SearchWindows {
            tracks: SearchWindow {
                count: SEARCH_LIMIT,
                offset: 0,
            },
            ..SearchWindows::default()
        };
        let found = catalog.search(ctx, &query, windows)?;
        let best = found
            .tracks
            .items
            .iter()
            .filter_map(|track| {
                let candidate = Candidate {
                    title: &track.title,
                    artist: &track.display_artist,
                    duration_ms: u64::try_from(track.duration.as_millis()).ok(),
                    isrcs: &track.isrc,
                    preview: false,
                };
                assess(facts, &candidate)
                    .map(|verdict| (local_quality_rank(track), verdict, track.id.clone()))
            })
            .max_by_key(|(quality, verdict, _)| (*quality, verdict.score));
        if let Some((_, verdict, id)) = best {
            return Ok(Some(library(id, verdict.method)));
        }
    }
    Ok(None)
}

async fn from_providers(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    user: &UserName,
    track: &EntityRef,
    facts: &TrackFacts,
) -> Result<ResolvedFallback, Vec<String>> {
    let queries = fallback_queries(facts);
    let order = core
        .settings()
        .map_or_else(|_| Vec::new(), |settings| settings.fallback_order.clone());
    let searches = eligible_providers(core, user, track.source.provider(), &order)
        .into_iter()
        .map(|p| from_provider(core, ctx, user, p, &queries, facts, SEARCH_TIMEOUT))
        .collect();
    first_in_order(searches).await
}

async fn from_provider(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    user: &UserName,
    provider: ProviderId,
    queries: &[SearchQuery],
    facts: &TrackFacts,
    timeout: Duration,
) -> Result<ResolvedFallback, String> {
    let mut ranked: Vec<(Verdict, EntityRef)> = Vec::new();
    for query in queries {
        let page = match browse::search_within(
            core,
            ctx,
            user,
            &provider,
            query,
            (SEARCH_LIMIT, 0),
            timeout,
        )
        .await
        {
            Ok(page) => page,
            Err(failure) => {
                skipped(ctx, provider.as_str(), &*failure);
                return Err(miss(provider.as_str(), failure.code().as_str()));
            }
        };
        ranked.extend(
            page.items
                .items
                .iter()
                .filter_map(|item| judge(facts, item).map(|v| (v, item.entity_ref.clone()))),
        );
        if !ranked.is_empty() {
            break;
        }
    }
    ranked.sort_by_key(|(verdict, _)| std::cmp::Reverse(verdict.score));
    let mut reason = NO_MATCH;
    for (verdict, candidate) in ranked.into_iter().take(PROBED_PER_PROVIDER) {
        match open::probe_head(core, ctx, user, &candidate, &[]).await {
            Ok(StreamHead::Bytes(_) | StreamHead::Timed { .. }) => {
                return Ok(ResolvedFallback {
                    target: FallbackTarget::Remote { track: candidate },
                    match_method: verdict.method,
                });
            }
            Ok(StreamHead::ClientDrm(_)) => reason = "client_drm",
            Err(failure) => {
                skipped(ctx, provider.as_str(), &*failure);
                reason = failure.code().as_str();
            }
        }
    }
    Err(miss(provider.as_str(), reason))
}

fn judge(facts: &TrackFacts, item: &ProviderItem) -> Option<Verdict> {
    if item.entity_ref.kind != EntityKind::Track || item.delivery == Delivery::ClientDrm {
        return None;
    }
    let snapshot = &item.snapshot;
    let artist = snapshot
        .artists
        .iter()
        .map(|credit| credit.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let isrcs: Vec<String> = snapshot.isrc.iter().cloned().collect();
    let candidate = Candidate {
        title: &snapshot.title,
        artist: &artist,
        duration_ms: snapshot.duration_ms,
        isrcs: &isrcs,
        preview: snapshot.meta.preview.is_some_and(|p| p.is_preview),
    };
    assess(facts, &candidate)
}

fn skipped(ctx: &Ctx, source: &str, failure: &dyn Failure) {
    log!(
        ctx,
        debug,
        FALLBACK_SOURCE_FAILED,
        source = source,
        code = failure.code().as_str()
    );
}
