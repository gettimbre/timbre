//! Protocol-independent audio streaming, transcoding, and playback negotiation.

#![warn(missing_docs)]

mod cache;
mod config;
mod decide;
mod direct;
pub mod failures;
mod fallback;
mod ledger;
mod local_link;
pub mod log_events;
mod permits;
mod pull;
mod remote;
mod transcode;

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use timbre_kernel::catalog::Catalog;
use timbre_kernel::entity::{EntityKind, EntityRef};
use timbre_kernel::media::{
    Asset, ClientCapabilities, Media, OpenedStream, PlaybackDecision, StreamProbe,
    TranscodeRequest, Transcoded,
};
use timbre_kernel::{BoxFuture, Ctx, Fallible, Port, Registry};

use crate::cache::{StreamCache, StreamCacheConfig};
use crate::config::Settings;
use crate::decide::decide_source;
use crate::direct::{DirectAsset, open_cached};
use crate::failures::StreamFailure;
use crate::permits::{PermitPool, permit_key, principal_user};
use crate::transcode::run_transcode;

struct Configured {
    settings: Settings,
    stream_cache: Arc<StreamCache>,
    direct_pool: Arc<PermitPool>,
    transcode_pool: Arc<PermitPool>,
}

#[derive(Default)]
struct StreamModule {
    configured: OnceLock<Configured>,
}

impl Port for StreamModule {}

impl StreamModule {
    fn configured(&self) -> Fallible<&Configured> {
        self.configured
            .get()
            .ok_or_else(|| StreamFailure::NotConfigured.boxed())
    }
}

trait StreamState: Port {
    fn module(&self) -> &StreamModule;
}

impl StreamState for StreamModule {
    fn module(&self) -> &StreamModule {
        self
    }
}

fn configure(ctx: &Ctx) -> Fallible {
    let holder = ctx
        .ports()
        .get::<dyn StreamState>()
        .ok_or_else(|| StreamFailure::NotConfigured.boxed())?;
    let settings = Settings::load(ctx)?;
    let stream_cache = StreamCache::new(StreamCacheConfig::load(ctx)?);
    let direct_pool = PermitPool::new(
        "direct",
        settings.max_concurrent_direct,
        settings.max_direct_per_user,
    );
    let transcode_pool = PermitPool::new(
        "transcode",
        settings.max_concurrent_transcodes,
        settings.max_transcodes_per_user,
    );
    let _ = holder.module().configured.set(Configured {
        settings,
        stream_cache,
        direct_pool,
        transcode_pool,
    });
    Ok(())
}

fn require_catalog(ctx: &Ctx) -> Fallible<Arc<dyn Catalog>> {
    ctx.ports()
        .get::<dyn Catalog>()
        .ok_or_else(|| StreamFailure::CatalogUnavailable.boxed())
}

fn parse_track_ref(track: &str) -> Fallible<EntityRef> {
    EntityRef::parse_wire(EntityKind::Track, track).map_err(|_| StreamFailure::InvalidTrack.boxed())
}

impl Media for StreamModule {
    fn open(&self, ctx: &Ctx, track: &str) -> BoxFuture<Fallible<Box<dyn Asset>>> {
        let ctx = ctx.clone();
        let track_id = track.to_owned();
        let configured = self
            .configured()
            .map(|c| (Arc::clone(&c.direct_pool), Arc::clone(&c.stream_cache)));

        Box::pin(async move {
            let (direct_pool, stream_cache) = configured?;
            if let Ok(parsed) = parse_track_ref(&track_id)
                && !parsed.is_local()
            {
                if let Some(asset) = open_linked(&ctx, &direct_pool, &track_id).await? {
                    return Ok(asset);
                }
                if let Some(asset) =
                    open_cached(&ctx, &stream_cache, &direct_pool, &track_id).await?
                {
                    return Ok(asset);
                }
                return match fallback::open_stream(
                    &ctx,
                    &direct_pool,
                    &stream_cache,
                    parsed,
                    track_id,
                    Duration::ZERO,
                )
                .await?
                {
                    OpenedStream::Asset(asset) => Ok(asset),
                    OpenedStream::Timed(_) => {
                        Err(StreamFailure::RemoteTranscodeUnsupported.boxed())
                    }
                };
            }
            open_local(&ctx, &direct_pool, track_id).await
        })
    }

    fn open_stream(
        &self,
        ctx: &Ctx,
        track: &str,
        offset: Duration,
    ) -> BoxFuture<Fallible<OpenedStream>> {
        let ctx = ctx.clone();
        let track_id = track.to_owned();
        let configured = self
            .configured()
            .map(|c| (Arc::clone(&c.direct_pool), Arc::clone(&c.stream_cache)));

        Box::pin(async move {
            let (direct_pool, stream_cache) = configured?;
            if let Ok(parsed) = parse_track_ref(&track_id)
                && !parsed.is_local()
            {
                if let Some(asset) = open_linked(&ctx, &direct_pool, &track_id).await? {
                    return Ok(OpenedStream::Asset(asset));
                }
                if offset.is_zero()
                    && let Some(asset) =
                        open_cached(&ctx, &stream_cache, &direct_pool, &track_id).await?
                {
                    return Ok(OpenedStream::Asset(asset));
                }
                return fallback::open_stream(
                    &ctx,
                    &direct_pool,
                    &stream_cache,
                    parsed,
                    track_id,
                    offset,
                )
                .await;
            }
            Ok(OpenedStream::Asset(
                open_local(&ctx, &direct_pool, track_id).await?,
            ))
        })
    }

    fn head_stream(&self, ctx: &Ctx, track: &str) -> BoxFuture<Fallible<StreamProbe>> {
        let ctx = ctx.clone();
        let track_id = track.to_owned();
        let configured = self
            .configured()
            .map(|c| (Arc::clone(&c.direct_pool), Arc::clone(&c.stream_cache)));

        Box::pin(async move {
            let (direct_pool, stream_cache) = configured?;
            if let Ok(parsed) = parse_track_ref(&track_id)
                && !parsed.is_local()
            {
                if let Some(asset) = open_linked(&ctx, &direct_pool, &track_id).await? {
                    return Ok(StreamProbe::Asset(asset));
                }
                if let Some(asset) =
                    open_cached(&ctx, &stream_cache, &direct_pool, &track_id).await?
                {
                    return Ok(StreamProbe::Asset(asset));
                }
                return fallback::head(&ctx, &direct_pool, parsed, track_id).await;
            }
            Ok(StreamProbe::Asset(
                open_local(&ctx, &direct_pool, track_id).await?,
            ))
        })
    }

    fn transcode(&self, ctx: &Ctx, req: TranscodeRequest) -> BoxFuture<Fallible<Transcoded>> {
        let ctx = ctx.clone();
        let configured = self.configured().map(|c| {
            (
                c.settings,
                Arc::clone(&c.direct_pool),
                Arc::clone(&c.transcode_pool),
            )
        });

        Box::pin(async move {
            let mut req = req;
            if let Ok(parsed) = parse_track_ref(&req.track_id)
                && !parsed.is_local()
            {
                req.track_id = match local_link::linked_local(&ctx, &req.track_id).await {
                    Some(local) => {
                        local_link::note_substitution(&ctx, &req.track_id, &local);
                        local
                    }
                    None => fallback::transcode_source(&ctx, &parsed)?,
                };
            }
            let (settings, direct_pool, transcode_pool) = configured?;
            let catalog = require_catalog(&ctx)?;
            run_transcode(ctx, catalog, settings, direct_pool, transcode_pool, req).await
        })
    }

    fn decide(
        &self,
        ctx: &Ctx,
        track: &str,
        caps: ClientCapabilities,
    ) -> BoxFuture<Fallible<PlaybackDecision>> {
        let ctx = ctx.clone();
        let track_id = track.to_owned();
        let configured = self
            .configured()
            .map(|c| (c.settings, Arc::clone(&c.stream_cache)));

        Box::pin(async move {
            let (settings, stream_cache) = configured?;
            let mut track_id = track_id;
            if let Ok(parsed) = parse_track_ref(&track_id)
                && !parsed.is_local()
            {
                let Some(local) = local_link::linked_local(&ctx, &track_id).await else {
                    if let Some(user) = ctx.principal().map(|p| p.user().as_str())
                        && let Some(meta) = stream_cache.lookup_meta(user, &track_id)
                    {
                        return Ok(PlaybackDecision::DirectPlay {
                            container: meta.container,
                            codec: meta.codec,
                            bitrate_kbps: meta.bitrate_kbps,
                            sample_rate: meta.sample_rate,
                            channels: meta.channels,
                        });
                    }
                    return fallback::decide(&ctx, parsed).await;
                };
                local_link::note_substitution(&ctx, &track_id, &local);
                track_id = local;
            }
            let catalog = require_catalog(&ctx)?;
            let blocking_ctx = ctx.clone();
            let source = ctx
                .blocking(move || catalog.media_source(&blocking_ctx, &track_id))
                .await??;
            Ok(decide_source(&source, &caps, settings))
        })
    }
}

/// Open the local file linked onto remote `track_id`, or `None` to stream remotely.
async fn open_linked(
    ctx: &Ctx,
    direct_pool: &Arc<PermitPool>,
    track_id: &str,
) -> Fallible<Option<Box<dyn Asset>>> {
    let Some(local) = local_link::linked_local(ctx, track_id).await else {
        return Ok(None);
    };
    match open_local(ctx, direct_pool, local.clone()).await {
        Ok(asset) => {
            local_link::note_substitution(ctx, track_id, &local);
            Ok(Some(asset))
        }
        Err(failure) if local_link::falls_back(&*failure) => Ok(None),
        Err(failure) => Err(failure),
    }
}

async fn open_local(
    ctx: &Ctx,
    direct_pool: &Arc<PermitPool>,
    track_id: String,
) -> Fallible<Box<dyn Asset>> {
    let started = Instant::now();
    let catalog = require_catalog(ctx)?;
    let key = permit_key(ctx);
    let user = principal_user(ctx);
    let permit = direct_pool.acquire(ctx, &key)?;
    let hold = Arc::clone(&permit);

    let blocking_ctx = ctx.clone();
    let blocking_track = track_id.clone();
    let (open_res, _hold) = ctx
        .blocking(move || {
            let result = (|| {
                let opened = catalog.open_media(&blocking_ctx, &blocking_track)?;
                let fs_meta = opened
                    .file
                    .metadata()
                    .map_err(|e| StreamFailure::Io(e).boxed())?;
                Ok((opened, fs_meta))
            })();
            // Tuple drops left-to-right on cancellation, closing `File`
            // before `hold` returns the permit.
            (result, hold)
        })
        .await?;
    let (opened, fs_meta) = open_res?;

    let asset = DirectAsset::from_opened(
        ctx.clone(),
        started,
        opened,
        &fs_meta,
        track_id,
        user,
        permit,
    );
    Ok(Box::new(asset) as Box<dyn Asset>)
}

/// Register the `stream` module's `[stream]` config validation and `Media` port.
///
/// # Errors
/// Returns a registration failure if the `Media` port was already registered.
pub fn register(registry: &mut Registry) -> Fallible {
    let module = Arc::new(StreamModule::default());
    registry.config_check(configure);
    registry.provide::<dyn Media>(module.clone())?;
    registry.provide::<dyn StreamState>(module)?;
    Ok(())
}
