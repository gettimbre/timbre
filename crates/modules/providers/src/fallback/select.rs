//! Explicit mid-track source selection (`?prefer_provider=<p>`): resolves a
//! local or remote track onto the exact provider requested by the listener.

use super::library::from_library;
use super::matching::TrackFacts;
use super::musicbrainz;
use super::resolve::{
    SEARCH_TIMEOUT, fallback_queries, from_provider, search_queries, track_facts,
};
use crate::open;
use crate::service::ProvidersCore;
use std::sync::Arc;
use timbre_kernel::catalog::Catalog;
use timbre_kernel::entity::{EntityRef, ProviderId};
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::{
    FallbackTarget, LIBRARY_SOURCE, MatchMethod, ResolvedFallback, StreamHead,
};
use timbre_kernel::{Ctx, Fallible};

/// Resolve `track` specifically onto `target` (`"library"` / `"local"`, or a
/// validated remote provider id). Returns `Ok(None)` when no playable copy is
/// available on that source.
pub(super) async fn resolve_explicit_provider(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    user: &UserName,
    track: &EntityRef,
    target: &str,
) -> Fallible<Option<ResolvedFallback>> {
    if target.eq_ignore_ascii_case(LIBRARY_SOURCE) || target.eq_ignore_ascii_case("local") {
        if track.is_local() {
            return Ok(Some(ResolvedFallback {
                target: FallbackTarget::Library {
                    track_id: track.native.as_str().to_owned(),
                },
                match_method: MatchMethod::Isrc,
            }));
        }
        let Some(facts) = resolve_facts(core, ctx, user, track).await else {
            return Ok(None);
        };
        return match from_library(ctx, &facts).await? {
            Some(Ok(found)) => Ok(Some(found)),
            _ => Ok(None),
        };
    }

    let Ok(provider) = ProviderId::parse(target) else {
        return Ok(None);
    };

    if track.source.provider() == Some(&provider) {
        return match open::probe_head(core, ctx, user, track, &[]).await {
            Ok(StreamHead::Bytes(_) | StreamHead::Timed { .. }) => Ok(Some(ResolvedFallback {
                target: FallbackTarget::Remote {
                    track: track.clone(),
                },
                match_method: MatchMethod::Isrc,
            })),
            _ => Ok(None),
        };
    }

    let Some(facts) = resolve_facts(core, ctx, user, track).await else {
        return Ok(None);
    };
    let queries = fallback_queries(&facts);
    if !queries.is_empty()
        && let Ok(found) = from_provider(
            core,
            ctx,
            user,
            provider.clone(),
            &queries,
            &facts,
            SEARCH_TIMEOUT,
        )
        .await
    {
        return Ok(Some(found));
    }

    let Some(isrc) = facts.isrc.as_deref() else {
        return Ok(None);
    };
    let credits = core.fallbacks.musicbrainz.lookup(ctx, isrc).await;
    for alt_facts in musicbrainz::alternate_facts(&facts, &credits) {
        let alt_queries = search_queries(&alt_facts);
        if alt_queries.is_empty() {
            continue;
        }
        if let Ok(found) = from_provider(
            core,
            ctx,
            user,
            provider.clone(),
            &alt_queries,
            &alt_facts,
            SEARCH_TIMEOUT,
        )
        .await
        {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

async fn resolve_facts(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    user: &UserName,
    track: &EntityRef,
) -> Option<TrackFacts> {
    if track.is_local() {
        return local_track_facts(ctx, track.native.as_str()).await;
    }
    track_facts(core, ctx, user, track).await
}

async fn local_track_facts(ctx: &Ctx, track_id: &str) -> Option<TrackFacts> {
    let catalog = ctx.ports().get::<dyn Catalog>()?;
    let work_ctx = ctx.clone();
    let id = track_id.to_owned();
    let track = ctx
        .blocking(move || catalog.track(&work_ctx, &id))
        .await
        .ok()?
        .ok()?;
    let duration_ms = u64::try_from(track.duration.as_millis())
        .ok()
        .filter(|&ms| ms > 0);
    let artist = (!track.display_artist.trim().is_empty()).then_some(track.display_artist.as_str());
    TrackFacts::new(
        &track.title,
        artist,
        duration_ms,
        track.isrc.first().map(String::as_str),
    )
}
