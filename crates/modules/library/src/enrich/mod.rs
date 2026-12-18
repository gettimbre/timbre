//! Cover art enrichment coordinator: Priority 1 (embedded/sidecar) ->
//! Priority 2 (linked provider art) -> Priority 3 (iTunes -> Deezer ->
//! MusicBrainz / Cover Art Archive), backed by single-flight deduplication,
//! persistent disk/SQLite caching, and negative cache TTL.

pub(crate) mod backfill;
pub(crate) mod disk;
pub(crate) mod flight;
mod port;
pub(crate) mod store;
pub(crate) mod targets;

pub(crate) use port::LibraryEnricher;

use crate::config::{CoverArtOverride, Settings, shared_db};
use crate::log_events::{ART_ENRICH_MISSED, ART_ENRICHED};
use flight::SingleFlight;
use std::collections::HashSet;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex, OnceLock};
use store::{CommitEnriched, LookupCacheHit};
use targets::{EnrichTarget, TargetKind};
use timbre_edge_coverart::{CoverArtResolver, ResolveOutcome, ResolverConfig, run_in_tokio};
use timbre_kernel::{Ctx, Fallible, log};

/// Short negative-cache TTL (5 min) when all upstreams failed transiently.
const TRANSIENT_NEGATIVE_TTL_SECS: u64 = 300;

/// Result of resolving one album or single target.
#[derive(Clone, Debug)]
pub(crate) enum EnrichOutcome {
    AlreadyPresent,
    Enriched { cover_art: String, source: String },
    FromCache { cover_art: String },
    NegativeCached,
    Missed { transient: bool },
    Skipped,
}

#[derive(Clone)]
pub(super) enum FlightResult {
    Found {
        hash: String,
        provider: String,
        source_url: String,
        file_name: String,
        bytes_len: u64,
        width: u32,
        height: u32,
    },
    Missed {
        transient: bool,
    },
}

/// Shared enrichment coordinator owned by `Library`.
#[derive(Default)]
pub(crate) struct Enricher {
    resolver: OnceLock<Arc<CoverArtResolver>>,
    flight: SingleFlight<String, FlightResult>,
    pub(super) bg_inflight: AtomicUsize,
    pub(super) bg_queued: Mutex<HashSet<i64>>,
}

impl Enricher {
    fn resolver(&self, ctx: &Ctx) -> Fallible<Arc<CoverArtResolver>> {
        if let Some(override_cfg) = ctx.resource::<CoverArtOverride>() {
            return Ok(Arc::new(CoverArtResolver::new(override_cfg.0.clone())?));
        }
        if let Some(existing) = self.resolver.get() {
            return Ok(Arc::clone(existing));
        }
        let created = Arc::new(CoverArtResolver::new(ResolverConfig::default())?);
        let _ = self.resolver.set(Arc::clone(&created));
        Ok(self.resolver.get().map_or(created, Arc::clone))
    }
}

/// Run Priority 1 -> Priority 2 -> Cache -> Priority 3 enrichment for `target`.
///
/// When `use_single_flight` is `true` (HTTP on-demand and background playback),
/// concurrent lookups sharing `lookup_key` coalesce onto one detached leader.
/// When `false` (`timbre backfill-artwork`), resolution awaits directly on the
/// caller's Tokio runtime so sequential batches avoid spawning extra threads.
pub(crate) async fn resolve_target(
    enricher: &Enricher,
    ctx: &Ctx,
    settings: &Settings,
    target: EnrichTarget,
    bypass_negative: bool,
    dry_run: bool,
    use_single_flight: bool,
) -> Fallible<EnrichOutcome> {
    if target
        .existing_cover
        .as_deref()
        .is_some_and(|c| !c.is_empty())
    {
        return Ok(EnrichOutcome::AlreadyPresent);
    }

    let Some(lookup_key) = target.lookup_key.clone() else {
        return Ok(EnrichOutcome::Skipped);
    };
    let max_cache_bytes = settings.enrich_max_cache_mb.saturating_mul(1024 * 1024);

    // Priority 2: linked remote provider artwork (zero public API quota).
    if let Some(found) =
        port::try_provider_art(ctx, &target, &lookup_key, max_cache_bytes, dry_run).await?
    {
        return Ok(found);
    }

    // Persistent lookup cache (positive reuse + negative TTL).
    let cache_ctx = ctx.clone();
    let key_c = lookup_key.clone();
    let cached = ctx
        .blocking(move || {
            let shared = shared_db(&cache_ctx)?;
            let db = shared.get(&cache_ctx)?;
            store::check_lookup_cache(db, &key_c, bypass_negative)
        })
        .await??;

    match cached {
        Some(LookupCacheHit::Found { hash }) => {
            let cover_art = if dry_run {
                preview_cover_id(&target.kind, &hash)
            } else {
                let bind_ctx = ctx.clone();
                let kind_c = target.kind.clone();
                let hash_c = hash.clone();
                let key_b = lookup_key.clone();
                ctx.blocking(move || {
                    let shared = shared_db(&bind_ctx)?;
                    let db = shared.get(&bind_ctx)?;
                    store::bind_cached(db, &kind_c, &hash_c, &key_b)
                })
                .await??
            };
            return Ok(EnrichOutcome::FromCache { cover_art });
        }
        Some(LookupCacheHit::Negative) => return Ok(EnrichOutcome::NegativeCached),
        None => {}
    }

    // Priority 3: public cover art APIs (iTunes -> Deezer -> MusicBrainz/CAA).
    let resolver = enricher.resolver(ctx)?;
    let neg_ttl = settings.enrich_negative_ttl_secs;
    let flight_result = if use_single_flight {
        let ctx_f = ctx.clone();
        let query_f = target.query.clone();
        let key_f = lookup_key.clone();
        enricher
            .flight
            .run(ctx, lookup_key.clone(), move || {
                Box::pin(async move {
                    run_upstream(ctx_f, resolver, query_f, key_f, neg_ttl, dry_run).await
                })
            })
            .await?
    } else {
        run_upstream(
            ctx.clone(),
            resolver,
            target.query.clone(),
            lookup_key.clone(),
            neg_ttl,
            dry_run,
        )
        .await?
    };

    finalize_flight(
        ctx,
        &target.kind,
        &lookup_key,
        flight_result,
        max_cache_bytes,
        dry_run,
    )
    .await
}

async fn run_upstream(
    ctx: Ctx,
    resolver: Arc<CoverArtResolver>,
    query: timbre_edge_coverart::CoverQuery,
    lookup_key: String,
    neg_ttl: u64,
    dry_run: bool,
) -> Fallible<FlightResult> {
    let outcome = run_in_tokio({
        let ctx_t = ctx.clone();
        async move { resolver.resolve(&ctx_t, &query).await }
    })
    .await?;
    match outcome {
        ResolveOutcome::Found(cover) => {
            let bytes_len = u64::try_from(cover.image.bytes.len()).unwrap_or(u64::MAX);
            let file_name = if dry_run {
                format!("{}.jpg", cover.image.hash)
            } else {
                let w_ctx = ctx.clone();
                let hash_w = cover.image.hash.clone();
                let bytes_w = cover.image.bytes;
                ctx.blocking(move || {
                    let shared = shared_db(&w_ctx)?;
                    let db = shared.get(&w_ctx)?;
                    disk::write_original(db.path(), &hash_w, &bytes_w)
                })
                .await??
            };
            Ok(FlightResult::Found {
                hash: cover.image.hash,
                provider: cover.source.as_str().to_owned(),
                source_url: cover.source_url,
                file_name,
                bytes_len,
                width: cover.image.width,
                height: cover.image.height,
            })
        }
        ResolveOutcome::NotFound => {
            if !dry_run {
                let n_ctx = ctx.clone();
                let k = lookup_key;
                let _ = ctx
                    .blocking(move || {
                        let shared = shared_db(&n_ctx)?;
                        let db = shared.get(&n_ctx)?;
                        store::record_negative(db, &k, neg_ttl)
                    })
                    .await;
            }
            Ok(FlightResult::Missed { transient: false })
        }
        ResolveOutcome::TransientFailure => {
            if !dry_run {
                let n_ctx = ctx.clone();
                let k = lookup_key;
                let ttl = neg_ttl.min(TRANSIENT_NEGATIVE_TTL_SECS);
                let _ = ctx
                    .blocking(move || {
                        let shared = shared_db(&n_ctx)?;
                        let db = shared.get(&n_ctx)?;
                        store::record_negative(db, &k, ttl)
                    })
                    .await;
            }
            Ok(FlightResult::Missed { transient: true })
        }
    }
}

async fn finalize_flight(
    ctx: &Ctx,
    kind: &TargetKind,
    lookup_key: &str,
    flight_result: FlightResult,
    max_cache_bytes: u64,
    dry_run: bool,
) -> Fallible<EnrichOutcome> {
    match flight_result {
        FlightResult::Found {
            hash,
            provider,
            source_url,
            file_name,
            bytes_len,
            width,
            height,
        } => {
            let cover_art = if dry_run {
                preview_cover_id(kind, &hash)
            } else {
                let c_ctx = ctx.clone();
                let kind_c = kind.clone();
                let key_c = lookup_key.to_owned();
                let hash_c = hash.clone();
                let prov_c = provider.clone();
                let url_c = source_url.clone();
                let fname_c = file_name.clone();
                ctx.blocking(move || {
                    let shared = shared_db(&c_ctx)?;
                    let db = shared.get(&c_ctx)?;
                    store::commit_enriched(
                        db,
                        &CommitEnriched {
                            target: &kind_c,
                            lookup_key: &key_c,
                            hash: &hash_c,
                            provider: &prov_c,
                            source_url: Some(&url_c),
                            file_name: &fname_c,
                            bytes_len,
                            width,
                            height,
                            max_cache_bytes,
                        },
                    )
                })
                .await??
            };
            log!(
                ctx,
                info,
                ART_ENRICHED,
                source = provider.as_str(),
                cover_art = cover_art.as_str(),
                width = width,
                height = height
            );
            Ok(EnrichOutcome::Enriched {
                cover_art,
                source: provider,
            })
        }
        FlightResult::Missed { transient } => {
            log!(
                ctx,
                debug,
                ART_ENRICH_MISSED,
                lookup_key = lookup_key,
                transient = transient
            );
            Ok(EnrichOutcome::Missed { transient })
        }
    }
}

pub(super) fn preview_cover_id(kind: &TargetKind, hash: &str) -> String {
    match *kind {
        TargetKind::Album { album_id } => format!("al-{album_id}-{hash}"),
        TargetKind::Track { track_id } => format!("tr-{track_id}-{hash}"),
    }
}
