//! Unified deduplicated search coordinator implementing
//! [`timbre_kernel::providers::UnifiedSearch`] on [`ProvidersService`].

pub(crate) mod dedup;
pub(crate) mod fanout;
mod library;
mod local_entities;
pub(crate) mod normalize;
pub(crate) mod quality;
mod targets;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_dedup;
#[cfg(test)]
mod tests_fanout;

use crate::browse;
use crate::failures::ProvidersFailure;
use crate::log_events;
use crate::service::{ProvidersCore, ProvidersService};
use dedup::{RawCandidate, deduplicate_and_rank};
use fanout::{degraded_summary, join_all, join_two, run_source_within};
use library::{load_starred_track_ids, search_library_and_favorites};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use targets::{partition_providers, remote_item_candidate, resolve_single_provider};
use timbre_kernel::entity::{AccountView, ProviderId};
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::{
    LIBRARY_SOURCE, Providers, SearchQuery, UnifiedSearch, UnifiedSearchRequest,
    UnifiedSearchResponse, UnifiedSearchScope, UnifiedSourceState, UnifiedSourceStatus,
};
use timbre_kernel::{BoxFuture, Ctx, Fallible, MAX_PAGE_LIMIT, log};

/// Default per-provider timeout so cold anonymous plugins succeed while slow
/// ones cannot stall federated search.
const DEFAULT_PROVIDER_TIMEOUT: Duration = Duration::from_secs(8);
const MIN_PROVIDER_TIMEOUT: Duration = Duration::from_millis(200);
const MAX_PROVIDER_TIMEOUT: Duration = Duration::from_secs(15);
const INITIAL_BOOT_WAIT_CAP: Duration = Duration::from_secs(2);
const DEFAULT_LIMIT: usize = 30;
const PER_PROVIDER_FETCH_CAP: usize = 25;

impl UnifiedSearch for ProvidersService {
    fn unified_search(
        &self,
        ctx: &Ctx,
        user: &UserName,
        request: UnifiedSearchRequest,
    ) -> BoxFuture<Fallible<UnifiedSearchResponse>> {
        let core = Arc::clone(&self.core);
        let accounts = self.account_view(user);
        let ctx = ctx.clone();
        let user = user.clone();
        Box::pin(async move { execute_unified_search(&core, &ctx, &user, accounts, request).await })
    }
}

async fn execute_unified_search(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    user: &UserName,
    accounts: AccountView,
    request: UnifiedSearchRequest,
) -> Fallible<UnifiedSearchResponse> {
    let started = Instant::now();
    let trimmed = request.query.trim().to_owned();
    if trimmed.is_empty() {
        return Err(ProvidersFailure::BadRequest("Search query must not be empty.").boxed());
    }
    let limit = if request.limit == 0 {
        DEFAULT_LIMIT
    } else {
        request.limit.min(MAX_PAGE_LIMIT)
    };
    let timeout = request
        .provider_timeout
        .unwrap_or(DEFAULT_PROVIDER_TIMEOUT)
        .clamp(MIN_PROVIDER_TIMEOUT, MAX_PROVIDER_TIMEOUT);
    let search_query = SearchQuery {
        text: trimmed.clone(),
        kinds: request.kinds.clone(),
    };
    let scope_label = request.scope.as_str().to_owned();
    let source_priority = core
        .settings()
        .map_or_else(|_| Vec::new(), |s| s.source_priority.clone());

    core.supervisor
        .wait_initial_startup(ctx, timeout.min(INITIAL_BOOT_WAIT_CAP))
        .await;
    let slots = core.supervisor.summaries();
    let provider_names: HashMap<String, String> = slots
        .iter()
        .map(|s| {
            (
                s.descriptor.id.as_str().to_owned(),
                s.descriptor.display_name.clone(),
            )
        })
        .collect();

    let (raw_candidates, source_statuses) = match &request.scope {
        UnifiedSearchScope::Library => {
            search_library_scope(ctx, user, search_query, limit, accounts, provider_names).await?
        }
        UnifiedSearchScope::Provider(pid) => {
            search_provider_scope(core, ctx, user, pid, search_query, limit, timeout).await?
        }
        UnifiedSearchScope::All => {
            search_all_scope(
                core,
                ctx,
                user,
                &slots,
                search_query,
                limit,
                timeout,
                accounts,
                provider_names,
            )
            .await
        }
    };

    let items = deduplicate_and_rank(raw_candidates, &trimmed, &source_priority, limit);
    let degraded = degraded_summary(&source_statuses);
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    log!(
        ctx,
        info,
        log_events::UNIFIED_SEARCH,
        user = user.as_str(),
        scope = scope_label.as_str(),
        sources = u64::try_from(source_statuses.len()).unwrap_or(u64::MAX),
        items = u64::try_from(items.len()).unwrap_or(u64::MAX),
        degraded = degraded.is_some(),
        elapsed_ms = elapsed_ms
    );

    Ok(UnifiedSearchResponse {
        query: trimmed,
        scope: scope_label,
        items,
        sources: source_statuses,
        degraded,
        elapsed_ms,
    })
}

async fn search_library_scope(
    ctx: &Ctx,
    user: &UserName,
    query: SearchQuery,
    limit: usize,
    accounts: AccountView,
    provider_names: HashMap<String, String>,
) -> Fallible<(Vec<RawCandidate>, Vec<UnifiedSourceStatus>)> {
    let started = Instant::now();
    let (cands, _) =
        run_library_blocking(ctx, user, query, limit, accounts, provider_names).await?;
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let status = UnifiedSourceStatus {
        source: LIBRARY_SOURCE.to_owned(),
        source_name: "Library".to_owned(),
        state: UnifiedSourceState::Ok,
        item_count: cands.len(),
        elapsed_ms,
        error: None,
    };
    Ok((cands, vec![status]))
}

async fn search_provider_scope(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    user: &UserName,
    pid: &ProviderId,
    query: SearchQuery,
    limit: usize,
    timeout: Duration,
) -> Fallible<(Vec<RawCandidate>, Vec<UnifiedSourceStatus>)> {
    let target = resolve_single_provider(core, user, pid)?;
    let star_ctx = ctx.clone();
    let star_user = user.clone();
    let stars_fut = async move {
        let work_ctx = star_ctx.clone();
        star_ctx
            .blocking(move || load_starred_track_ids(&work_ctx, &star_user))
            .await
            .unwrap_or_default()
    };
    let fetch_limit = limit.min(PER_PROVIDER_FETCH_CAP);
    let started = Instant::now();
    let (page_res, starred_ids) = join_two(
        browse::search_within(
            core,
            ctx,
            user,
            &target.id,
            &query,
            (fetch_limit, 0),
            timeout,
        ),
        stars_fut,
    )
    .await;
    let page = page_res?;
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let count = page.items.items.len();
    let cands = page
        .items
        .items
        .into_iter()
        .enumerate()
        .map(|(idx, item)| remote_item_candidate(item, &target, |id| starred_ids.contains(id), idx))
        .collect();
    let status = UnifiedSourceStatus {
        source: target.id.as_str().to_owned(),
        source_name: target.display_name,
        state: UnifiedSourceState::Ok,
        item_count: count,
        elapsed_ms,
        error: page.degraded,
    };
    Ok((cands, vec![status]))
}

#[expect(
    clippy::too_many_arguments,
    reason = "fan-out coordinates core, context, user, provider slots, query, limits, timeout, and accounts"
)]
async fn search_all_scope(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    user: &UserName,
    slots: &[crate::supervisor::SlotSummary],
    query: SearchQuery,
    limit: usize,
    timeout: Duration,
    accounts: AccountView,
    provider_names: HashMap<String, String>,
) -> (Vec<RawCandidate>, Vec<UnifiedSourceStatus>) {
    let (targets, skipped) = partition_providers(core, user, slots);
    let fetch_limit = limit.clamp(10, PER_PROVIDER_FETCH_CAP);

    let lib_ctx = ctx.clone();
    let lib_user = user.clone();
    let lib_query = query.clone();
    let lib_future = async move {
        let started = Instant::now();
        let res = run_library_blocking(
            &lib_ctx,
            &lib_user,
            lib_query,
            limit,
            accounts,
            provider_names,
        )
        .await;
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        (res, elapsed_ms)
    };

    let provider_futures: Vec<_> = targets
        .into_iter()
        .map(|target| {
            let core = Arc::clone(core);
            let ctx = ctx.clone();
            let user = user.clone();
            let query = query.clone();
            let src_id = target.id.as_str().to_owned();
            let src_name = target.display_name.clone();
            async move {
                run_source_within(&ctx, src_id, src_name, timeout, async {
                    let page = browse::search_within(
                        &core,
                        &ctx,
                        &user,
                        &target.id,
                        &query,
                        (fetch_limit, 0),
                        timeout,
                    )
                    .await?;
                    Ok(page
                        .items
                        .items
                        .into_iter()
                        .enumerate()
                        .map(|(idx, item)| remote_item_candidate(item, &target, |_| false, idx))
                        .collect::<Vec<_>>())
                })
                .await
            }
        })
        .collect();

    let ((lib_res, lib_elapsed), provider_outcomes) =
        join_two(lib_future, join_all(provider_futures)).await;
    collect_fanout_results(ctx, lib_res, lib_elapsed, provider_outcomes, skipped)
}

fn collect_fanout_results(
    ctx: &Ctx,
    lib_res: Fallible<(Vec<RawCandidate>, HashSet<String>)>,
    lib_elapsed: u64,
    provider_outcomes: Vec<fanout::SourceOutcome<RawCandidate>>,
    skipped: Vec<UnifiedSourceStatus>,
) -> (Vec<RawCandidate>, Vec<UnifiedSourceStatus>) {
    let mut statuses = Vec::with_capacity(provider_outcomes.len() + skipped.len() + 1);
    let mut candidates = Vec::new();
    let mut starred_ids = HashSet::new();

    match lib_res {
        Ok((lib_cands, stars)) => {
            statuses.push(UnifiedSourceStatus {
                source: LIBRARY_SOURCE.to_owned(),
                source_name: "Library".to_owned(),
                state: UnifiedSourceState::Ok,
                item_count: lib_cands.len(),
                elapsed_ms: lib_elapsed,
                error: None,
            });
            candidates.extend(lib_cands);
            starred_ids = stars;
        }
        Err(failure) => {
            log!(
                ctx,
                warn,
                log_events::UNIFIED_SEARCH_SOURCE_FAILED,
                source = LIBRARY_SOURCE,
                code = failure.code().as_str(),
                elapsed_ms = lib_elapsed
            );
            statuses.push(UnifiedSourceStatus {
                source: LIBRARY_SOURCE.to_owned(),
                source_name: "Library".to_owned(),
                state: UnifiedSourceState::Failed,
                item_count: 0,
                elapsed_ms: lib_elapsed,
                error: Some(failure.code().as_str().to_owned()),
            });
        }
    }

    for outcome in provider_outcomes {
        if outcome.status.state != UnifiedSourceState::Ok {
            log!(
                ctx,
                warn,
                log_events::UNIFIED_SEARCH_SOURCE_FAILED,
                source = outcome.source.as_str(),
                code = outcome.status.error.as_deref().unwrap_or("unknown"),
                elapsed_ms = outcome.status.elapsed_ms
            );
        }
        for mut cand in outcome.items {
            if starred_ids.contains(&cand.id) {
                cand.is_favorite = true;
            }
            candidates.push(cand);
        }
        statuses.push(outcome.status);
    }
    statuses.extend(skipped);
    (candidates, statuses)
}

async fn run_library_blocking(
    ctx: &Ctx,
    user: &UserName,
    query: SearchQuery,
    limit: usize,
    accounts: AccountView,
    provider_names: HashMap<String, String>,
) -> Fallible<(Vec<RawCandidate>, HashSet<String>)> {
    let work_ctx = ctx.clone();
    let work_user = user.clone();
    ctx.blocking(move || {
        search_library_and_favorites(
            &work_ctx,
            &work_user,
            &query,
            limit,
            &accounts,
            &provider_names,
        )
    })
    .await?
}
