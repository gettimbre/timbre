//! Synced-first cascade execution, persistent cache check/commit, and
//! single-flight coalescing.

use super::LyricsEnricherState;
use super::match_item::{ProviderLyricsOutcome, TrackMeta};
use super::providers_search::{try_cross_providers, try_origin_provider};
use super::store::{self, CacheHit};
use crate::config::{Settings, shared_db};
use crate::log_events::{LYRICS_ENRICH_FAILED, LYRICS_ENRICH_MISSED, LYRICS_ENRICHED};
use std::sync::Arc;
use timbre_edge_lyrics::{LyricsQuery, LyricsResolver, ResolveOutcome, run_in_tokio};
use timbre_kernel::catalog::Lyrics;
use timbre_kernel::entity::EntityRef;
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::{ProviderStatus, Providers};
use timbre_kernel::{Ctx, Fallible, log};

#[derive(Clone)]
pub(super) struct FlightResult {
    pub(super) lyrics: Vec<Lyrics>,
    pub(super) synced: bool,
}

#[expect(
    clippy::too_many_arguments,
    reason = "coordinates cache lookup, single-flight coalescing, and cascade parameters"
)]
pub(super) async fn run_enriched(
    state: &LyricsEnricherState,
    ctx: &Ctx,
    settings: &Arc<Settings>,
    user: Option<&UserName>,
    origin_track: Option<&EntityRef>,
    meta: &TrackMeta,
    query: LyricsQuery,
    lookup_key: String,
    has_local_plain: bool,
) -> Fallible<FlightResult> {
    if let Some(hit) = check_cache_async(ctx, &lookup_key).await? {
        return Ok(cache_hit_to_flight(hit));
    }

    let resolver = state.resolver(ctx, settings)?;
    let ctx_f = ctx.clone();
    let settings_f = Arc::clone(settings);
    let user_f = user.cloned();
    let origin_f = origin_track.cloned();
    let meta_f = meta.clone();
    let key_f = lookup_key.clone();

    state
        .flight
        .run(ctx, lookup_key, move || {
            Box::pin(async move {
                execute_cascade(
                    &ctx_f,
                    &settings_f,
                    resolver,
                    user_f.as_ref(),
                    origin_f.as_ref(),
                    &meta_f,
                    query,
                    &key_f,
                    has_local_plain,
                )
                .await
            })
        })
        .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "executes the 5-stage synced-first enrichment cascade inside single-flight"
)]
async fn execute_cascade(
    ctx: &Ctx,
    settings: &Settings,
    resolver: Arc<LyricsResolver>,
    user: Option<&UserName>,
    origin_track: Option<&EntityRef>,
    meta: &TrackMeta,
    query: LyricsQuery,
    lookup_key: &str,
    has_local_plain: bool,
) -> Fallible<FlightResult> {
    if let Some(hit) = check_cache_async(ctx, lookup_key).await? {
        return Ok(cache_hit_to_flight(hit));
    }

    let neg_ttl = settings.enrich_lyrics_negative_ttl_secs;
    let mut had_transient = false;
    let mut best_plain: Option<(String, Vec<Lyrics>)> = None;
    let statuses = match user {
        Some(u) => load_provider_statuses(ctx, u).await,
        None => Vec::new(),
    };

    // Priority 2: origin provider for remote tracks.
    if let (Some(u), Some(track)) = (user, origin_track) {
        match try_origin_provider(ctx, u, track, &statuses).await {
            ProviderLyricsOutcome::Synced { source, lyrics } => {
                return commit_and_return(ctx, lookup_key, &source, true, lyrics, None).await;
            }
            ProviderLyricsOutcome::Plain {
                source,
                lyrics,
                had_transient: t,
            } => {
                had_transient |= t;
                best_plain = Some((source, lyrics));
            }
            ProviderLyricsOutcome::Miss {
                had_transient: t, ..
            } => had_transient |= t,
        }
    }

    // Priority 3: cross-provider search (`apple` -> `yandex` -> `tidal` -> `ytm`),
    // skipping open-circuit and unready providers in 0ms.
    if let Some(u) = user {
        let origin_pid = origin_track.and_then(|t| t.source.provider());
        match try_cross_providers(ctx, u, origin_pid, meta, &statuses).await {
            ProviderLyricsOutcome::Synced { source, lyrics } => {
                return commit_and_return(ctx, lookup_key, &source, true, lyrics, None).await;
            }
            ProviderLyricsOutcome::Plain {
                source,
                lyrics,
                had_transient: t,
            } => {
                had_transient |= t;
                if best_plain.is_none() {
                    best_plain = Some((source, lyrics));
                }
            }
            ProviderLyricsOutcome::Miss {
                had_transient: t, ..
            } => had_transient |= t,
        }
    }

    // Priority 4 & 5: LRCLIB -> NetEase (synced-first).
    if let Some(synced) = run_external_step(
        ctx,
        resolver,
        query,
        lookup_key,
        &mut best_plain,
        &mut had_transient,
    )
    .await?
    {
        return Ok(synced);
    }

    finalize_non_synced(
        ctx,
        lookup_key,
        has_local_plain,
        best_plain,
        had_transient,
        neg_ttl,
    )
    .await
}

async fn run_external_step(
    ctx: &Ctx,
    resolver: Arc<LyricsResolver>,
    query: LyricsQuery,
    lookup_key: &str,
    best_plain: &mut Option<(String, Vec<Lyrics>)>,
    had_transient: &mut bool,
) -> Fallible<Option<FlightResult>> {
    let ext_outcome = run_in_tokio({
        let ctx_t = ctx.clone();
        async move { resolver.resolve(&ctx_t, &query).await }
    })
    .await;
    match ext_outcome {
        Ok(ResolveOutcome::Found {
            resolved,
            had_transient: t,
        }) => {
            *had_transient |= t;
            let source = resolved.source.as_str().to_owned();
            if resolved.lyrics.synced {
                return Ok(Some(
                    commit_and_return(ctx, lookup_key, &source, true, vec![resolved.lyrics], None)
                        .await?,
                ));
            }
            if best_plain.is_none() {
                *best_plain = Some((source, vec![resolved.lyrics]));
            }
        }
        Ok(ResolveOutcome::NotFound) => {}
        Ok(ResolveOutcome::TransientFailure) => *had_transient = true,
        Err(err) => {
            *had_transient = true;
            log!(
                ctx,
                warn,
                LYRICS_ENRICH_FAILED,
                lookup_key = lookup_key,
                code = err.code().as_str()
            );
        }
    }
    Ok(None)
}

async fn finalize_non_synced(
    ctx: &Ctx,
    lookup_key: &str,
    has_local_plain: bool,
    best_plain: Option<(String, Vec<Lyrics>)>,
    had_transient: bool,
    neg_ttl: u64,
) -> Fallible<FlightResult> {
    if !has_local_plain && let Some((source, plain)) = best_plain {
        if !had_transient {
            return commit_and_return(ctx, lookup_key, &source, false, plain, Some(neg_ttl)).await;
        }
        return Ok(FlightResult {
            lyrics: plain,
            synced: false,
        });
    }
    // Never poison the negative cache when any upstream returned 429/5xx/timeout.
    if !had_transient {
        let n_ctx = ctx.clone();
        let key_c = lookup_key.to_owned();
        let _ = ctx
            .blocking(move || {
                let shared = shared_db(&n_ctx)?;
                let db = shared.get(&n_ctx)?;
                store::record_negative(db, &key_c, neg_ttl)
            })
            .await;
    }
    log!(
        ctx,
        debug,
        LYRICS_ENRICH_MISSED,
        lookup_key = lookup_key,
        transient = had_transient
    );
    Ok(FlightResult {
        lyrics: Vec::new(),
        synced: false,
    })
}

async fn commit_and_return(
    ctx: &Ctx,
    lookup_key: &str,
    source: &str,
    synced: bool,
    lyrics: Vec<Lyrics>,
    ttl_secs: Option<u64>,
) -> Fallible<FlightResult> {
    let w_ctx = ctx.clone();
    let key_c = lookup_key.to_owned();
    let source_c = source.to_owned();
    let lyrics_c = lyrics.clone();
    if let Err(err) = ctx
        .blocking(move || {
            let shared = shared_db(&w_ctx)?;
            let db = shared.get(&w_ctx)?;
            store::save_found(db, &key_c, &source_c, synced, &lyrics_c, ttl_secs)
        })
        .await?
    {
        log!(
            ctx,
            warn,
            LYRICS_ENRICH_FAILED,
            lookup_key = lookup_key,
            code = err.code().as_str()
        );
    }
    log!(
        ctx,
        info,
        LYRICS_ENRICHED,
        source = source,
        lookup_key = lookup_key,
        synced = synced
    );
    Ok(FlightResult { lyrics, synced })
}

async fn check_cache_async(ctx: &Ctx, lookup_key: &str) -> Fallible<Option<CacheHit>> {
    let c_ctx = ctx.clone();
    let key_c = lookup_key.to_owned();
    ctx.blocking(move || {
        let shared = shared_db(&c_ctx)?;
        let db = shared.get(&c_ctx)?;
        store::check_cache(db, &key_c)
    })
    .await?
}

fn cache_hit_to_flight(hit: CacheHit) -> FlightResult {
    match hit {
        CacheHit::FoundSynced(lyrics) => FlightResult {
            lyrics,
            synced: true,
        },
        CacheHit::FoundPlain(lyrics) => FlightResult {
            lyrics,
            synced: false,
        },
        CacheHit::Negative => FlightResult {
            lyrics: Vec::new(),
            synced: false,
        },
    }
}

pub(super) async fn load_provider_statuses(ctx: &Ctx, user: &UserName) -> Vec<ProviderStatus> {
    let Some(providers) = ctx.ports().get::<dyn Providers>() else {
        return Vec::new();
    };
    providers.status(ctx, user).await.unwrap_or_default()
}
