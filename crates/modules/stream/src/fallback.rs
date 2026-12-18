//! Remote tracks whose own source cannot deliver full audio play from the
//! fallback the [`PlaybackFallback`] port resolves: the local library or
//! the same recording on another provider.
//!
//! A fallback that is already known is used before the own source is asked
//! again, so the decision, `HEAD` and every range request of one playback
//! read the same bytes.

use crate::cache::StreamCache;
use crate::failures::StreamFailure;
use crate::log_events::{FALLBACK_RESOLVED, SOURCE_FAILED};
use crate::permits::PermitPool;
use crate::{open_local, remote, require_catalog};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};
use timbre_kernel::entity::EntityRef;
use timbre_kernel::identity::UserName;
use timbre_kernel::media::{OpenedStream, PlaybackDecision, StreamProbe};
use timbre_kernel::providers::{FallbackTarget, PlaybackFallback, ResolvedFallback};
use timbre_kernel::{Ctx, Failure, Fallible, log};

struct Fallback {
    port: Arc<dyn PlaybackFallback>,
    user: UserName,
}

fn fallback(ctx: &Ctx) -> Option<Fallback> {
    Some(Fallback {
        port: ctx.ports().get::<dyn PlaybackFallback>()?,
        user: ctx.principal()?.user().clone(),
    })
}

/// The library track a remote `track` currently plays from by fallback.
pub(crate) fn library_track(ctx: &Ctx, track: &EntityRef) -> Option<String> {
    let fb = fallback(ctx)?;
    match fb.port.cached(&fb.user, track)?.target {
        FallbackTarget::Library { track_id } => Some(track_id),
        FallbackTarget::Remote { .. } => None,
    }
}

/// Run `own` against the track's own source, or against its fallback when
/// one is known or `own` fails in a way a fallback answers. `serve` plays a
/// resolved fallback; when it fails, the fallback is forgotten and the
/// original failure, if any, is returned.
async fn with_fallback<T, Own, Serve, Fut>(
    ctx: &Ctx,
    track: &EntityRef,
    own: Own,
    serve: Serve,
) -> Fallible<T>
where
    Own: Future<Output = Fallible<T>>,
    Serve: Fn(ResolvedFallback) -> Fut,
    Fut: Future<Output = Fallible<T>>,
{
    let Some(fb) = fallback(ctx) else {
        return own.await;
    };
    if let Some(known) = fb.port.cached(&fb.user, track) {
        match serve(known).await {
            Ok(served) => return Ok(served),
            Err(_) => fb.port.forget(&fb.user, track),
        }
    }
    let started = Instant::now();
    if fb.port.skips_own(&fb.user, track)
        && let Ok(Some(found)) = fb.port.resolve(ctx, &fb.user, track).await
    {
        logged(ctx, track, &found, started);
        // The refusal may be stale, so a fallback that fails to play still
        // leaves the own source its turn.
        match serve(found).await {
            Ok(served) => return Ok(served),
            Err(_) => fb.port.forget(&fb.user, track),
        }
    }
    if let Ok(Some(found)) = fb.port.resolve_preferred(ctx, &fb.user, track).await {
        logged(ctx, track, &found, started);
        // Smart Source Resolver: if the higher-priority source fails or times
        // out, forget it and immediately fall back to the original source.
        match serve(found).await {
            Ok(served) => return Ok(served),
            Err(_) => fb.port.forget(&fb.user, track),
        }
    }
    let failure = match own.await {
        Ok(served) => return Ok(served),
        Err(failure) if fb.port.applies_to(&*failure) => failure,
        Err(failure) => {
            log_source_failed(ctx, track, &*failure, false);
            return Err(failure);
        }
    };
    let Ok(Some(found)) = fb.port.resolve(ctx, &fb.user, track).await else {
        log_source_failed(ctx, track, &*failure, true);
        return Err(failure);
    };
    logged(ctx, track, &found, started);
    serve_or_forget(ctx, &fb, track, serve(found).await, Some(failure))
}

fn log_source_failed(
    ctx: &Ctx,
    track: &EntityRef,
    failure: &dyn Failure,
    fallback_attempted: bool,
) {
    log!(
        ctx,
        warn,
        SOURCE_FAILED,
        source_provider = track.source.provider().map_or("", |p| p.as_str()),
        track = track.encode_wire().as_str(),
        code = failure.code().as_str(),
        reason = failure.reason().unwrap_or(""),
        status = u64::from(failure.status()),
        fallback_attempted = fallback_attempted,
    );
}

fn logged(ctx: &Ctx, track: &EntityRef, found: &ResolvedFallback, started: Instant) {
    log!(
        ctx,
        info,
        FALLBACK_RESOLVED,
        source_provider = track.source.provider().map_or("", |p| p.as_str()),
        resolved_source = found.source_label(),
        match_method = found.match_method.as_str(),
        elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    );
}

fn serve_or_forget<T>(
    ctx: &Ctx,
    fb: &Fallback,
    track: &EntityRef,
    served: Fallible<T>,
    original: Option<Box<dyn Failure>>,
) -> Fallible<T> {
    served.map_err(|failure| {
        fb.port.forget(&fb.user, track);
        let returned = original.unwrap_or(failure);
        log_source_failed(ctx, track, &*returned, true);
        returned
    })
}

/// Open remote `track` (`track_wire` in logs) for streaming.
pub(crate) async fn open_stream(
    ctx: &Ctx,
    direct_pool: &Arc<PermitPool>,
    stream_cache: &Arc<StreamCache>,
    track: EntityRef,
    track_wire: String,
    offset: Duration,
) -> Fallible<OpenedStream> {
    let orig_track = track.clone();
    let own = remote::open_remote(
        ctx,
        direct_pool,
        stream_cache,
        &orig_track,
        track.clone(),
        track_wire.clone(),
        offset,
    );
    with_fallback(ctx, &track, own, |found| {
        let track_wire = track_wire.clone();
        let orig_track = orig_track.clone();
        async move {
            match found.target {
                FallbackTarget::Library { track_id } => Ok(OpenedStream::Asset(
                    open_local(ctx, direct_pool, track_id).await?,
                )),
                FallbackTarget::Remote { track } => {
                    remote::open_remote(
                        ctx,
                        direct_pool,
                        stream_cache,
                        &orig_track,
                        track,
                        track_wire,
                        offset,
                    )
                    .await
                }
            }
        }
    })
    .await
}

/// Probe remote `track` for `HEAD`.
pub(crate) async fn head(
    ctx: &Ctx,
    direct_pool: &Arc<PermitPool>,
    track: EntityRef,
    track_wire: String,
) -> Fallible<StreamProbe> {
    let own = remote::head_remote(ctx, track.clone(), track_wire.clone());
    with_fallback(ctx, &track, own, |found| {
        let track_wire = track_wire.clone();
        async move {
            match found.target {
                FallbackTarget::Library { track_id } => Ok(StreamProbe::Asset(
                    open_local(ctx, direct_pool, track_id).await?,
                )),
                FallbackTarget::Remote { track } => {
                    remote::head_remote(ctx, track, track_wire).await
                }
            }
        }
    })
    .await
}

/// Decide playback of remote `track`. Remote tracks always play as they
/// are delivered, so a library fallback reports its file as direct play.
pub(crate) async fn decide(ctx: &Ctx, track: EntityRef) -> Fallible<PlaybackDecision> {
    let own = remote::decide_remote(ctx, track.clone());
    with_fallback(ctx, &track, own, |found| async move {
        match found.target {
            FallbackTarget::Library { track_id } => {
                let catalog = require_catalog(ctx)?;
                let work_ctx = ctx.clone();
                let source = ctx
                    .blocking(move || catalog.media_source(&work_ctx, &track_id))
                    .await??;
                Ok(PlaybackDecision::DirectPlay {
                    container: source.container,
                    codec: source.codec,
                    bitrate_kbps: source.bitrate_kbps,
                    sample_rate: source.sample_rate,
                    channels: source.channels,
                })
            }
            FallbackTarget::Remote { track } => remote::decide_remote(ctx, track).await,
        }
    })
    .await
}

/// A remote id transcodes only through a local file.
pub(crate) fn transcode_source(ctx: &Ctx, track: &EntityRef) -> Fallible<String> {
    library_track(ctx, track).ok_or_else(|| StreamFailure::RemoteTranscodeUnsupported.boxed())
}
