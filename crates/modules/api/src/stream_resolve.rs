//! Playback source resolution and preview-status metadata for `/api/v1/stream`.

use crate::profile;
use std::time::Duration;
use timbre_edge_api::convert::stream_decision_wire;
use timbre_edge_api::envelope::json_ok;
use timbre_kernel::Ctx;
use timbre_kernel::catalog::{Catalog, MediaSource};
use timbre_kernel::entity::{EntityKind, EntityRef};
use timbre_kernel::http::Response;
use timbre_kernel::media::PlaybackDecision;
use timbre_kernel::providers::{FallbackTarget, PlaybackFallback, Providers, ResolvedFallback};

pub(crate) fn preview_header_value(is_preview: bool) -> &'static [u8] {
    if is_preview { b"true" } else { b"false" }
}

fn cached_fallback(ctx: &Ctx, track: &EntityRef) -> Option<ResolvedFallback> {
    let user = ctx.principal()?.user().clone();
    ctx.ports()
        .get::<dyn PlaybackFallback>()?
        .cached(&user, track)
}

/// Attach `X-Timbre-Playback-Source` (when substituted by Smart Source Resolver,
/// fallback, or a linked local copy) and `X-Timbre-Is-Preview` to a successful
/// stream `GET`/`HEAD` response.
pub(crate) async fn apply_playback_headers(ctx: &Ctx, id: &str, response: Response) -> Response {
    if response.status >= 400 {
        return response;
    }
    let Ok(track) = EntityRef::parse_wire(EntityKind::Track, id) else {
        return response.with_header("x-timbre-is-preview", b"false");
    };
    if track.is_local() {
        return response.with_header("x-timbre-is-preview", b"false");
    }
    if let Some(found) = cached_fallback(ctx, &track) {
        return response
            .with_header("x-timbre-playback-source", found.source_label().as_bytes())
            .with_header("x-timbre-is-preview", b"false");
    }
    if crate::links::linked_local(ctx, id).await.is_some() {
        return response
            .with_header("x-timbre-playback-source", b"library")
            .with_header("x-timbre-is-preview", b"false");
    }
    let is_preview = ctx
        .principal()
        .map(|p| p.user().clone())
        .zip(ctx.ports().get::<dyn Providers>())
        .and_then(|(user, providers)| providers.cached_snapshot(&user, &track))
        .is_some_and(|item| item.snapshot.meta.preview.is_some_and(|p| p.is_preview));
    response.with_header("x-timbre-is-preview", preview_header_value(is_preview))
}

/// Build the `POST /api/v1/stream/{id}/decision` response for a remote track
/// after `Media::decide` has run (which caches any Smart Source Resolver or
/// fallback target).
pub(crate) async fn remote_decision_response(
    ctx: &Ctx,
    id: &str,
    verdict: &PlaybackDecision,
) -> Response {
    let fallback = EntityRef::parse_wire(EntityKind::Track, id)
        .ok()
        .filter(|track| !track.is_local())
        .and_then(|track| cached_fallback(ctx, &track));

    if let Some(found) = fallback {
        let (source, resolved_id) = match &found.target {
            FallbackTarget::Library { track_id } => {
                let src = load_catalog_source(ctx, track_id)
                    .await
                    .unwrap_or_else(|| profile::remote_media_source(verdict));
                (src, track_id.clone())
            }
            FallbackTarget::Remote { track } => {
                let resolved_wire = track.encode_wire();
                let mut src = profile::remote_media_source(verdict);
                if let Some(snap) = profile::remote_snapshot(ctx, &resolved_wire).await {
                    profile::enrich_remote_source(&mut src, &snap);
                }
                if src.duration.is_zero()
                    && let Some(orig) = profile::remote_snapshot(ctx, id).await
                {
                    let orig_preview = orig.meta.preview.is_some_and(|p| p.is_preview);
                    let fallback_ms = orig
                        .meta
                        .preview
                        .and_then(|p| p.full_duration_ms)
                        .or_else(|| (!orig_preview).then_some(orig.duration_ms).flatten());
                    if let Some(ms) = fallback_ms {
                        src.duration = Duration::from_millis(ms);
                    }
                }
                (src, resolved_wire)
            }
        };
        let wire = stream_decision_wire(&source, verdict).with_resolution(
            false,
            Some(found.source_label().to_owned()),
            Some(resolved_id),
        );
        return json_ok(&wire)
            .with_header("x-timbre-playback-source", found.source_label().as_bytes())
            .with_header("x-timbre-is-preview", b"false");
    }

    let mut source = profile::remote_media_source(verdict);
    let snapshot = profile::remote_snapshot(ctx, id).await;
    if let Some(ref snap) = snapshot {
        profile::enrich_remote_source(&mut source, snap);
    }
    let is_preview = snapshot.is_some_and(|s| s.meta.preview.is_some_and(|p| p.is_preview));
    let wire = stream_decision_wire(&source, verdict).with_resolution(is_preview, None, None);
    json_ok(&wire).with_header("x-timbre-is-preview", preview_header_value(is_preview))
}

async fn load_catalog_source(ctx: &Ctx, track_id: &str) -> Option<MediaSource> {
    let catalog = ctx.ports().get::<dyn Catalog>()?;
    let work_ctx = ctx.clone();
    let id = track_id.to_owned();
    ctx.blocking(move || catalog.media_source(&work_ctx, &id))
        .await
        .ok()?
        .ok()
}
