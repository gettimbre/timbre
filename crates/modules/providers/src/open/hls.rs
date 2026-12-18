//! SSRF-guarded direct HLS (`Timed`) streaming with mid-track signed-manifest
//! re-resolution and `#EXT-X-KEY` DRM classification.

use super::http::build_stream_fetch_policy;
use super::locate_fresh;
use super::retry::{TRANSIENT_RETRY_DELAY, is_transient_failure, is_transient_http_status};
use crate::failures::ProvidersFailure;
use crate::log_events;
use crate::permits::PermitBoxChunks;
use crate::service::ProvidersCore;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use timbre_edge_fetch::failures::DRM_ENCRYPTED;
use timbre_edge_fetch::{
    FetchRequest, Fetcher, HlsContainer, HlsPlaylist, HlsRefreshTarget, HlsRefresher,
    HlsStreamRequest, parse_media_playlist, stream_hls_segments,
};
use timbre_edge_plugin::{LocateHls, LocateOutcome, UnavailableReason};
use timbre_kernel::entity::EntityRef;
use timbre_kernel::http::Chunks;
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::{FormatPref, Opened, TimedStream};
use timbre_kernel::{Ctx, Fallible, log};

/// Open a direct HLS media-playlist stream starting near `offset`.
pub(super) async fn open_hls(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    user: &UserName,
    track: &EntityRef,
    accept: &[FormatPref],
    initial: LocateHls,
    offset: Duration,
) -> Fallible<Opened> {
    let Some(provider) = track.source.provider() else {
        return Err(
            ProvidersFailure::BadRequest("Expected a remote track entity reference.").boxed(),
        );
    };
    let permit = core.permits()?.try_acquire(user, provider)?;
    let fetcher = Arc::new(Fetcher::new(build_stream_fetch_policy(
        core, ctx, provider,
    ))?);

    let (active, playlist) =
        fetch_and_parse_manifest(core, ctx, &fetcher, user, track, accept, initial).await?;

    let declared = HlsContainer::parse_hint(&active.container);
    let refresher = build_hls_refresher(
        Arc::clone(core),
        ctx.clone(),
        user.clone(),
        track.clone(),
        accept.to_vec(),
        active.format.clone(),
        active.variant.clone(),
    );

    let stream = stream_hls_segments(
        ctx.clone(),
        fetcher,
        HlsStreamRequest {
            playlist: playlist.clone(),
            declared_container: declared,
            offset,
            headers: active.headers,
            refresher,
        },
    )?;

    let body: Pin<Box<dyn Chunks + Send + Sync>> =
        Box::pin(PermitBoxChunks::new(stream.body, permit));
    Ok(Opened::Timed(TimedStream {
        mime: active.mime,
        container: stream.container.as_str().to_owned(),
        codec: active.codec,
        actual_start: stream.actual_start,
        duration: active
            .duration_ms
            .map(Duration::from_millis)
            .or(Some(playlist.total_duration)),
        seekable: active.seekable,
        body,
    }))
}

async fn fetch_and_parse_manifest(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    fetcher: &Fetcher,
    user: &UserName,
    track: &EntityRef,
    accept: &[FormatPref],
    initial: LocateHls,
) -> Fallible<(LocateHls, HlsPlaylist)> {
    let mut active = initial;
    let mut retried_transient = false;
    let mut relocated = false;
    for _ in 0_u8..3 {
        let req = FetchRequest::get(active.manifest_url.expose().clone())
            .with_headers(active.headers.clone());
        let resp = match fetcher.fetch_bytes(ctx, req).await {
            Ok(resp) => resp,
            Err(err) if !retried_transient && is_transient_failure(&*err) => {
                retried_transient = true;
                ctx.sleep(TRANSIENT_RETRY_DELAY).await;
                continue;
            }
            Err(err) => {
                if let Some(provider) = track.source.provider() {
                    core.breaker.record_failure(ctx, provider, &*err, false);
                }
                return Err(err);
            }
        };
        if matches!(resp.status, 401 | 403 | 410) && !relocated {
            relocated = true;
            active = relocate_hls(
                core,
                ctx,
                user,
                track,
                accept,
                &active.format,
                active.variant.as_deref(),
            )
            .await?;
            continue;
        }
        if is_transient_http_status(resp.status) && !retried_transient {
            retried_transient = true;
            ctx.sleep(TRANSIENT_RETRY_DELAY).await;
            continue;
        }
        if !(200..300).contains(&resp.status) {
            let err = ProvidersFailure::UpstreamError(format!(
                "HLS manifest returned HTTP {}",
                resp.status
            ))
            .boxed();
            if let Some(provider) = track.source.provider() {
                core.breaker.record_failure(ctx, provider, &*err, false);
            }
            return Err(err);
        }
        let text = std::str::from_utf8(&resp.bytes).map_err(|_| {
            ProvidersFailure::UpstreamError("HLS manifest is not valid UTF-8".to_owned()).boxed()
        })?;
        let playlist = match parse_media_playlist(resp.final_url.expose(), text) {
            Ok(pl) => pl,
            Err(err) if err.code() == DRM_ENCRYPTED => {
                core.locators
                    .put_unavailable(user, track, UnavailableReason::Drm);
                return Err(ProvidersFailure::TrackUnavailable {
                    reason: UnavailableReason::Drm,
                }
                .boxed());
            }
            Err(err) => return Err(err),
        };
        if let Some(provider) = track.source.provider() {
            core.breaker.record_success(ctx, provider);
        }
        return Ok((active, playlist));
    }
    Err(ProvidersFailure::UpstreamError("exhausted HLS manifest retries".to_owned()).boxed())
}

fn build_hls_refresher(
    core: Arc<ProvidersCore>,
    ctx: Ctx,
    user: UserName,
    track: EntityRef,
    accept: Vec<FormatPref>,
    expected_format: String,
    variant_pin: Option<String>,
) -> HlsRefresher {
    HlsRefresher::Resolve(Arc::new(move || {
        let core = Arc::clone(&core);
        let ctx = ctx.clone();
        let user = user.clone();
        let track = track.clone();
        let accept = accept.clone();
        let expected_format = expected_format.clone();
        let variant_pin = variant_pin.clone();
        Box::pin(async move {
            let fresh = relocate_hls(
                &core,
                &ctx,
                &user,
                &track,
                &accept,
                &expected_format,
                variant_pin.as_deref(),
            )
            .await?;
            Ok(HlsRefreshTarget {
                manifest_url: fresh.manifest_url,
                headers: fresh.headers,
            })
        })
    }))
}

async fn relocate_hls(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    user: &UserName,
    track: &EntityRef,
    accept: &[FormatPref],
    expected_format: &str,
    variant_pin: Option<&str>,
) -> Fallible<LocateHls> {
    core.locators.invalidate_track(user, track);
    let outcome = locate_fresh(core, ctx, user, track, accept, variant_pin).await?;
    let LocateOutcome::Hls(fresh) = outcome else {
        return Err(ProvidersFailure::FormatChanged(
            "re-located stream changed delivery class away from HLS".to_owned(),
        )
        .boxed());
    };
    if fresh.format != expected_format {
        return Err(ProvidersFailure::FormatChanged(format!(
            "re-located HLS format changed from `{expected_format}` to `{}`",
            fresh.format
        ))
        .boxed());
    }
    log!(
        ctx,
        info,
        log_events::LOCATOR_REFRESHED,
        track = track.encode_wire().as_str(),
        kind = "hls"
    );
    Ok(fresh)
}
