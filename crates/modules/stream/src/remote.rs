//! Remote provider audio streaming (`Bytes`, `Timed`, `HEAD` probe, and
//! `409 stream.client_drm` enforcement) with full `stream.audio_served`
//! ledger accounting.

use crate::cache::StreamCache;
use crate::cache::tee::RemoteCacheTarget;
use crate::failures::StreamFailure;
use crate::ledger::Ledger;
use crate::permits::{PermitGuard, PermitPool, permit_key};
use crate::remote_chunks::{LoggedChunks, ReadState, RemoteByteChunks};
use std::borrow::Cow;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use timbre_kernel::entity::EntityRef;
use timbre_kernel::http::Chunks;
use timbre_kernel::media::{
    Asset, AssetMeta, ByteSpan, OpenedStream, Outcome, PlaybackDecision, RangeAsk, StreamProbe,
};
use timbre_kernel::providers::{ByteSource, Opened, Providers, SourceMeta, StreamHead};
use timbre_kernel::{Ctx, Fallible};

fn require_providers(ctx: &Ctx) -> Fallible<Arc<dyn Providers>> {
    ctx.ports()
        .get::<dyn Providers>()
        .ok_or_else(|| StreamFailure::ProvidersUnavailable.boxed())
}

fn require_user(ctx: &Ctx) -> Fallible<timbre_kernel::identity::UserName> {
    ctx.principal()
        .map(|p| p.user().clone())
        .ok_or_else(|| StreamFailure::Unauthenticated.boxed())
}

fn asset_meta_from_source(meta: &SourceMeta) -> AssetMeta {
    AssetMeta {
        size: meta.size,
        // Remote streams have no filesystem mtime: omit Last-Modified & skip IMS.
        modified: None,
        validator: meta.validator.clone(),
        mime: Cow::Owned(meta.mime.clone()),
        container: meta.container.clone(),
        codec: meta.codec.clone(),
    }
}

/// Probe remote stream metadata for `HEAD` via `Providers::probe_head` without
/// calling `Providers::open` or acquiring a stream read permit.
pub(crate) async fn head_remote(
    ctx: &Ctx,
    track: EntityRef,
    track_wire: String,
) -> Fallible<StreamProbe> {
    let started = Instant::now();
    let user = require_user(ctx)?;
    let providers = require_providers(ctx)?;
    let head = providers.probe_head(ctx, &user, track, Vec::new()).await?;
    match head {
        StreamHead::Bytes(source_meta) => {
            let meta = asset_meta_from_source(&source_meta);
            let ledger = Ledger::for_direct(
                ctx.clone(),
                started,
                track_wire,
                Some(user.as_str().to_owned()),
                source_meta.codec,
                source_meta.bitrate_kbps.unwrap_or(0),
            );
            Ok(StreamProbe::Asset(Box::new(RemoteHeadAsset {
                meta,
                ledger,
            })))
        }
        StreamHead::Timed { mime, codec, .. } => {
            let mut ledger = Ledger::for_remote_timed(
                ctx.clone(),
                started,
                track_wire,
                Some(user.as_str().to_owned()),
                codec,
                Outcome::HeadOnly.as_str(),
            );
            ledger.mark_done();
            drop(ledger);
            Ok(StreamProbe::Timed { mime })
        }
        StreamHead::ClientDrm(_) => Err(StreamFailure::ClientDrm.boxed()),
    }
}

/// Open a remote track (`Bytes` or `Timed`) for streaming.
pub(crate) async fn open_remote(
    ctx: &Ctx,
    direct_pool: &Arc<PermitPool>,
    stream_cache: &Arc<StreamCache>,
    orig_track: &EntityRef,
    track: EntityRef,
    track_wire: String,
    offset: Duration,
) -> Fallible<OpenedStream> {
    open_remote_inner(
        ctx,
        direct_pool,
        Some((stream_cache, orig_track)),
        track,
        track_wire,
        offset,
    )
    .await
}

/// Open a remote track strictly from its own provider without reading or
/// writing the disk stream cache.
pub(crate) async fn open_remote_direct(
    ctx: &Ctx,
    direct_pool: &Arc<PermitPool>,
    track: EntityRef,
    track_wire: String,
    offset: Duration,
) -> Fallible<OpenedStream> {
    open_remote_inner(ctx, direct_pool, None, track, track_wire, offset).await
}

async fn open_remote_inner(
    ctx: &Ctx,
    direct_pool: &Arc<PermitPool>,
    cache: Option<(&Arc<StreamCache>, &EntityRef)>,
    track: EntityRef,
    track_wire: String,
    offset: Duration,
) -> Fallible<OpenedStream> {
    let started = Instant::now();
    let user = require_user(ctx)?;
    let providers = require_providers(ctx)?;
    let key = permit_key(ctx);
    let permit = direct_pool.acquire(ctx, &key)?;
    let cache_target = cache.map(|(stream_cache, orig_track)| {
        RemoteCacheTarget::from_providers(
            stream_cache,
            &*providers,
            &user,
            orig_track,
            &track,
            track_wire.clone(),
        )
    });

    let opened = providers
        .open(ctx, &user, track, Vec::new(), offset)
        .await?;
    match opened {
        Opened::Bytes(source) => {
            let meta = asset_meta_from_source(source.meta());
            let ledger = Ledger::for_direct(
                ctx.clone(),
                started,
                track_wire,
                Some(user.as_str().to_owned()),
                source.meta().codec.clone(),
                source.meta().bitrate_kbps.unwrap_or(0),
            );
            Ok(OpenedStream::Asset(Box::new(RemoteByteAsset {
                ctx: ctx.clone(),
                source,
                meta,
                ledger,
                permit,
                cache_target,
            })))
        }
        Opened::Timed(mut timed) => {
            let writer = offset
                .is_zero()
                .then(|| cache_target.as_ref()?.start_timed(ctx, &timed))
                .flatten();
            let ledger = Ledger::for_remote_timed(
                ctx.clone(),
                started,
                track_wire,
                Some(user.as_str().to_owned()),
                timed.codec.clone(),
                Outcome::Full.as_str(),
            );
            timed.body = Box::pin(LoggedChunks {
                inner: timed.body,
                ledger,
                _permit: permit,
                writer: Mutex::new(writer),
                finished: false,
            });
            Ok(OpenedStream::Timed(timed))
        }
        Opened::ClientDrm(_) => Err(StreamFailure::ClientDrm.boxed()),
    }
}

/// Evaluate playback decision for a remote track without touching `Catalog`.
pub(crate) async fn decide_remote(ctx: &Ctx, track: EntityRef) -> Fallible<PlaybackDecision> {
    let user = require_user(ctx)?;
    let providers = require_providers(ctx)?;
    let head = providers.probe_head(ctx, &user, track, Vec::new()).await?;
    match head {
        StreamHead::Bytes(m) => Ok(PlaybackDecision::DirectPlay {
            container: m.container,
            codec: m.codec,
            bitrate_kbps: m.bitrate_kbps,
            sample_rate: m.sample_rate,
            channels: m.channels,
        }),
        StreamHead::Timed {
            container, codec, ..
        } => Ok(PlaybackDecision::DirectPlay {
            container,
            codec,
            bitrate_kbps: None,
            sample_rate: None,
            channels: None,
        }),
        StreamHead::ClientDrm(_) => Err(StreamFailure::ClientDrm.boxed()),
    }
}

/// Bodyless remote `Asset` returned strictly for `HEAD` probes.
struct RemoteHeadAsset {
    meta: AssetMeta,
    ledger: Ledger,
}

impl Asset for RemoteHeadAsset {
    fn meta(&self) -> &AssetMeta {
        &self.meta
    }

    fn deliver(
        mut self: Box<Self>,
        outcome: Outcome,
        asked: RangeAsk,
        client: Option<&str>,
    ) -> Option<Pin<Box<dyn Chunks + Send + Sync>>> {
        self.ledger.set_delivery(outcome, asked, client, Some(0));
        self.ledger.mark_done();
        None
    }
}

/// Remote random-access `Asset` wrapping a [`ByteSource`].
struct RemoteByteAsset {
    ctx: Ctx,
    source: Box<dyn ByteSource>,
    meta: AssetMeta,
    ledger: Ledger,
    permit: Arc<PermitGuard>,
    cache_target: Option<RemoteCacheTarget>,
}

impl Asset for RemoteByteAsset {
    fn meta(&self) -> &AssetMeta {
        &self.meta
    }

    fn deliver(
        mut self: Box<Self>,
        outcome: Outcome,
        asked: RangeAsk,
        client: Option<&str>,
    ) -> Option<Pin<Box<dyn Chunks + Send + Sync>>> {
        let (span, full_transfer) = match outcome {
            Outcome::NotModified | Outcome::Unsatisfiable | Outcome::HeadOnly => {
                self.ledger.set_delivery(outcome, asked, client, Some(0));
                self.ledger.mark_done();
                return None;
            }
            Outcome::Full => {
                let remaining = self.meta.size;
                self.ledger
                    .set_delivery(outcome, asked, client, Some(remaining));
                if remaining == 0 {
                    self.ledger.mark_done();
                    return None;
                }
                (ByteSpan::new(0, remaining.saturating_sub(1))?, true)
            }
            Outcome::Partial(span) => {
                self.ledger
                    .set_delivery(outcome, asked, client, Some(span.len()));
                let covers_all = span.start() == 0 && span.len() == self.meta.size;
                (span, covers_all)
            }
        };
        let writer = full_transfer
            .then(|| {
                self.cache_target
                    .as_ref()?
                    .start_bytes(&self.ctx, self.source.meta())
            })
            .flatten();
        let opening = self.source.read(&self.ctx, span);
        Some(Box::pin(RemoteByteChunks {
            state: Mutex::new(ReadState::Opening {
                _source: self.source,
                fut: opening,
            }),
            writer: Mutex::new(writer),
            ledger: self.ledger,
            _permit: self.permit,
        }))
    }
}
