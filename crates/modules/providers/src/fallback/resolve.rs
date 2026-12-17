//! Finding a playable copy of a remote track: the local library first, then
//! other ready providers.

use super::matching::{Candidate, TrackFacts, Verdict, assess};
use crate::browse;
use crate::log_events::{FALLBACK_SOURCE_FAILED, FALLBACK_UNRESOLVED};
use crate::open;
use crate::service::ProvidersCore;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;
use timbre_kernel::catalog::{Catalog, SearchWindow, SearchWindows, TrackKey};
use timbre_kernel::entities::Entities;
use timbre_kernel::entity::{Delivery, EntityKind, EntityRef, EntitySnapshot, ProviderId};
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::{
    FallbackTarget, LIBRARY_SOURCE, MatchMethod, ProviderHealth, ProviderItem, ResolvedFallback,
    SearchQuery, StreamHead,
};
use timbre_kernel::{Ctx, Failure, Fallible, log};

const SEARCH_LIMIT: usize = 10;
/// One slow provider must not hold playback for long.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(4);
/// Best-scored candidates of one provider whose stream is probed.
const PROBED_PER_PROVIDER: usize = 3;
const NO_MATCH: &str = "no_match";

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
        && let Some(hit) = catalog
            .tracks_by_key(ctx, TrackKey::Isrc, &[isrc.as_str()])?
            .into_iter()
            .next()
    {
        return Ok(Some(library(hit.track_id, MatchMethod::Isrc)));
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
                assess(facts, &candidate).map(|verdict| (verdict, track.id.clone()))
            })
            .max_by_key(|(verdict, _)| verdict.score);
        if let Some((verdict, id)) = best {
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
    let queries: Vec<SearchQuery> = facts
        .queries()
        .into_iter()
        .map(|text| SearchQuery {
            text,
            kinds: vec![EntityKind::Track],
        })
        .collect();
    let searches = eligible_providers(core, user, track.source.provider())
        .into_iter()
        .map(|provider| from_provider(core, ctx, user, provider, &queries, facts))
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
            SEARCH_TIMEOUT,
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

/// Runs every search at once and answers with the first hit in list order:
/// a later provider that finishes sooner waits for the ones before it, and
/// the searches after the answer are dropped. Without a hit, every miss in
/// list order.
async fn first_in_order<F, T, E>(searches: Vec<F>) -> Result<T, Vec<E>>
where
    F: Future<Output = Result<T, E>>,
{
    let mut running: Vec<Option<Pin<Box<F>>>> =
        searches.into_iter().map(|f| Some(Box::pin(f))).collect();
    let mut outcomes: Vec<Option<Result<T, E>>> = running.iter().map(|_| None).collect();
    poll_fn(|cx| {
        for (slot, outcome) in running.iter_mut().zip(outcomes.iter_mut()) {
            if let Some(search) = slot
                && let Poll::Ready(found) = search.as_mut().poll(cx)
            {
                *outcome = Some(found);
                *slot = None;
            }
        }
        for outcome in &mut outcomes {
            match outcome {
                None => return Poll::Pending,
                Some(Ok(_)) => {
                    if let Some(Ok(found)) = outcome.take() {
                        return Poll::Ready(Ok(found));
                    }
                }
                Some(Err(_)) => {}
            }
        }
        Poll::Ready(Err(outcomes
            .iter_mut()
            .filter_map(|outcome| match outcome.take() {
                Some(Err(miss)) => Some(miss),
                _ => None,
            })
            .collect()))
    })
    .await
}

/// Ready providers other than `origin` that can search and stream for `user`,
/// the configured order first and the rest by id.
fn eligible_providers(
    core: &ProvidersCore,
    user: &UserName,
    origin: Option<&ProviderId>,
) -> Vec<ProviderId> {
    let order = core
        .settings()
        .map_or_else(|_| Vec::new(), |settings| settings.fallback_order.clone());
    let mut eligible: Vec<ProviderId> = core
        .supervisor
        .summaries()
        .into_iter()
        .filter(|slot| {
            let id = &slot.descriptor.id;
            origin != Some(id)
                && slot.health == ProviderHealth::Ready
                && slot.descriptor.supports_search
                && slot
                    .descriptor
                    .deliveries
                    .iter()
                    .any(|d| matches!(d, Delivery::Bytes | Delivery::Timed))
                && (!slot.requires_account || core.accounts.get(user, id).is_some())
        })
        .map(|slot| slot.descriptor.id)
        .collect();
    eligible.sort_by_key(|id| {
        (
            order
                .iter()
                .position(|first| first == id)
                .unwrap_or(usize::MAX),
            id.clone(),
        )
    });
    eligible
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
