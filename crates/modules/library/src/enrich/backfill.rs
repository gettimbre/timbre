//! `timbre backfill-artwork`: batch cover art enrichment for existing local
//! library albums and singles missing embedded or folder artwork.

use crate::config::{Settings, shared_db};
use crate::enrich::{EnrichOutcome, Enricher, resolve_target, targets};
use crate::log_events::{ART_BACKFILL_FINISHED, ART_BACKFILL_STARTED, ART_ENRICH_FAILED};
use std::sync::Arc;
use std::time::Instant;
use timbre_edge_coverart::block_on_current_thread;
use timbre_kernel::failures::KernelFailure;
use timbre_kernel::{Ctx, Failure, Fallible, log};

/// Parsed CLI flags for `timbre backfill-artwork`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct BackfillArgs {
    pub(crate) limit: Option<usize>,
    pub(crate) retry_missing: bool,
    pub(crate) dry_run: bool,
}

const USAGE: &str = "backfill-artwork [--limit <N>] [--retry-missing] [--dry-run]";

/// Parse CLI arguments for `timbre backfill-artwork`.
pub(crate) fn parse_args(args: &[String]) -> Fallible<BackfillArgs> {
    let mut parsed = BackfillArgs::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--retry-missing" => parsed.retry_missing = true,
            "--dry-run" => parsed.dry_run = true,
            "--limit" => {
                let Some(raw) = iter.next() else {
                    return Err(Box::new(KernelFailure::Usage(USAGE)) as Box<dyn Failure>);
                };
                let value = raw
                    .parse::<usize>()
                    .ok()
                    .filter(|&n| n > 0)
                    .ok_or_else(|| Box::new(KernelFailure::Usage(USAGE)) as Box<dyn Failure>)?;
                parsed.limit = Some(value);
            }
            _ => return Err(Box::new(KernelFailure::Usage(USAGE)) as Box<dyn Failure>),
        }
    }
    Ok(parsed)
}

#[derive(Default)]
struct Summary {
    processed: u64,
    enriched_provider: u64,
    enriched_itunes: u64,
    enriched_deezer: u64,
    enriched_musicbrainz: u64,
    from_cache: u64,
    negative_cached: u64,
    missed: u64,
    transient_errors: u64,
    skipped: u64,
    failed: u64,
}

impl Summary {
    fn total_enriched(&self) -> u64 {
        self.enriched_provider
            + self.enriched_itunes
            + self.enriched_deezer
            + self.enriched_musicbrainz
            + self.from_cache
    }
}

/// Execute `timbre backfill-artwork` over the configured SQLite database.
pub(crate) fn run(
    ctx: &Ctx,
    enricher: &Enricher,
    settings: &Arc<Settings>,
    opts: BackfillArgs,
) -> Fallible {
    let started = Instant::now();
    let shared = shared_db(ctx)?;
    let db = shared.get(ctx)?;
    let before = targets::coverage_stats(db)?;
    let mut missing = targets::list_missing_targets(db)?;
    let total_missing = missing.len();
    if let Some(limit) = opts.limit {
        missing.truncate(limit);
    }

    log!(
        ctx,
        info,
        ART_BACKFILL_STARTED,
        missing_targets = u64::try_from(total_missing).unwrap_or(u64::MAX),
        selected = u64::try_from(missing.len()).unwrap_or(u64::MAX),
        dry_run = opts.dry_run,
        retry_missing = opts.retry_missing
    );

    let mut summary = Summary::default();
    block_on_current_thread(async {
        for target in missing {
            summary.processed = summary.processed.saturating_add(1);
            match resolve_target(
                enricher,
                ctx,
                settings,
                target,
                opts.retry_missing,
                opts.dry_run,
                false,
            )
            .await
            {
                Ok(EnrichOutcome::AlreadyPresent) => {}
                Ok(EnrichOutcome::Enriched { source, .. }) => match source.as_str() {
                    "provider" => summary.enriched_provider += 1,
                    "itunes" => summary.enriched_itunes += 1,
                    "deezer" => summary.enriched_deezer += 1,
                    "musicbrainz" => summary.enriched_musicbrainz += 1,
                    _ => summary.from_cache += 1,
                },
                Ok(EnrichOutcome::FromCache { .. }) => summary.from_cache += 1,
                Ok(EnrichOutcome::NegativeCached) => summary.negative_cached += 1,
                Ok(EnrichOutcome::Missed { transient: false }) => summary.missed += 1,
                Ok(EnrichOutcome::Missed { transient: true }) => summary.transient_errors += 1,
                Ok(EnrichOutcome::Skipped) => summary.skipped += 1,
                Err(err) => {
                    summary.failed += 1;
                    log!(ctx, warn, ART_ENRICH_FAILED, code = err.code().as_str());
                }
            }
        }
    })?;

    let after = targets::coverage_stats(db)?;
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    report_summary(ctx, opts, &summary, before, after, elapsed_ms)
}

fn report_summary(
    ctx: &Ctx,
    opts: BackfillArgs,
    summary: &Summary,
    before: targets::CoverageStats,
    after: targets::CoverageStats,
    elapsed_ms: u64,
) -> Fallible {
    log!(
        ctx,
        info,
        ART_BACKFILL_FINISHED,
        processed = summary.processed,
        enriched = summary.total_enriched(),
        itunes = summary.enriched_itunes,
        deezer = summary.enriched_deezer,
        musicbrainz = summary.enriched_musicbrainz,
        provider = summary.enriched_provider,
        cache = summary.from_cache,
        negative_cached = summary.negative_cached,
        missed = summary.missed,
        transient_errors = summary.transient_errors,
        failed = summary.failed,
        elapsed_ms = elapsed_ms
    );

    let mode = if opts.dry_run { " (dry-run)" } else { "" };
    ctx.say(format_args!(
        "Artwork backfill complete{mode}: processed={} enriched={} (provider={} itunes={} deezer={} musicbrainz={} cache={}) negative_cached={} missed={} transient={} skipped={} failed={}",
        summary.processed,
        summary.total_enriched(),
        summary.enriched_provider,
        summary.enriched_itunes,
        summary.enriched_deezer,
        summary.enriched_musicbrainz,
        summary.from_cache,
        summary.negative_cached,
        summary.missed,
        summary.transient_errors,
        summary.skipped,
        summary.failed
    ))?;
    ctx.say(format_args!(
        "Coverage: tracks {}/{} ({:.1}%) -> {}/{} ({:.1}%), albums {}/{} ({:.1}%) -> {}/{} ({:.1}%)",
        before.covered_tracks,
        before.total_tracks,
        pct(before.covered_tracks, before.total_tracks),
        after.covered_tracks,
        after.total_tracks,
        pct(after.covered_tracks, after.total_tracks),
        before.covered_albums,
        before.total_albums,
        pct(before.covered_albums, before.total_albums),
        after.covered_albums,
        after.total_albums,
        pct(after.covered_albums, after.total_albums),
    ))
}

#[expect(
    clippy::cast_precision_loss,
    reason = "human-readable percentage rounded to one decimal place"
)]
fn pct(part: u64, total: u64) -> f64 {
    if total == 0 {
        return 100.0;
    }
    (part as f64) * 100.0 / (total as f64)
}
