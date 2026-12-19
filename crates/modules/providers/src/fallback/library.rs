//! Local library lookup for fallback and Smart Source resolution.

use super::matching::{Candidate, TrackFacts, assess};
use super::priority::local_quality_rank;
use super::resolve::{NO_MATCH, SEARCH_LIMIT, miss, skipped};
use timbre_kernel::catalog::{Catalog, SearchWindow, SearchWindows, TrackKey};
use timbre_kernel::providers::{FallbackTarget, LIBRARY_SOURCE, MatchMethod, ResolvedFallback};
use timbre_kernel::{Ctx, Fallible};

/// `None` when there is no library to ask.
pub(super) async fn from_library(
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
