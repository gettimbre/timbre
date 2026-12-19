//! Playback source resolution and preview-status metadata for `/api/v1/stream`.

use crate::profile;
use crate::support::ApiError;
use std::time::Duration;
use timbre_edge_api::convert::stream_decision_wire;
use timbre_edge_api::envelope::json_ok;
use timbre_kernel::Ctx;
use timbre_kernel::catalog::{Catalog, MediaSource};
use timbre_kernel::entity::{EntityKind, EntityRef, ProviderId};
use timbre_kernel::http::Response;
use timbre_kernel::media::PlaybackDecision;
use timbre_kernel::providers::{
    FallbackTarget, LIBRARY_SOURCE, PlaybackFallback, Providers, ResolvedFallback,
};

pub(crate) fn preview_header_value(is_preview: bool) -> &'static [u8] {
    if is_preview { b"true" } else { b"false" }
}

/// Resolve an explicit `?prefer_provider=<p>` override into the effective track
/// wire id and `X-Timbre-Playback-Source` label.
pub(crate) async fn resolve_prefer_provider(
    ctx: &Ctx,
    id: &str,
    prefer: &str,
) -> Result<(String, String), ApiError> {
    let trimmed = prefer.trim();
    let is_local_req =
        trimmed.eq_ignore_ascii_case(LIBRARY_SOURCE) || trimmed.eq_ignore_ascii_case("local");
    if !is_local_req && ProviderId::parse(trimmed).is_err() {
        return Err(ApiError::invalid_param(
            "Query parameter `prefer_provider` is not a valid provider id.",
        ));
    }
    let Some(user) = ctx.principal().map(|p| p.user().clone()) else {
        return Err(ApiError::unavailable(
            "Authentication is required to select a playback provider.",
        ));
    };
    let Some(fallback) = ctx.ports().get::<dyn PlaybackFallback>() else {
        return Err(ApiError::unavailable(
            "Provider switching is not enabled on this server.",
        ));
    };
    let track = EntityRef::parse_wire(EntityKind::Track, id)
        .or_else(|_| EntityRef::local(EntityKind::Track, id))
        .map_err(|_| ApiError::invalid_param("Invalid track identifier."))?;
    let found = fallback
        .select_source(ctx, &user, &track, trimmed)
        .await
        .map_err(ApiError::Domain)?;
    let Some(resolved) = found else {
        return Err(ApiError::not_found(
            "This track was not found on the selected provider.",
        ));
    };
    let label = resolved.source_label().to_owned();
    let effective_id = match resolved.target {
        FallbackTarget::Library { track_id } => track_id,
        FallbackTarget::Remote { track } => track.encode_wire(),
    };
    Ok((effective_id, label))
}

/// Optional `?prefer_provider=<p>` resolution for `/api/v1/stream/{id}`.
pub(crate) async fn resolve_optional_prefer(
    ctx: &Ctx,
    req: &timbre_kernel::http::Request,
    id: &str,
) -> Result<(String, Option<String>), ApiError> {
    let prefer = timbre_edge_api::params::opt_str(req, "prefer_provider")
        .map_err(ApiError::from)?
        .map(str::to_owned);
    match prefer.as_deref().filter(|p| !p.trim().is_empty()) {
        Some(p) => resolve_prefer_provider(ctx, id, p)
            .await
            .map(|(resolved_id, label)| (resolved_id, Some(label))),
        None => Ok((id.to_owned(), None)),
    }
}

fn cached_fallback(ctx: &Ctx, track: &EntityRef) -> Option<ResolvedFallback> {
    let user = ctx.principal()?.user().clone();
    ctx.ports()
        .get::<dyn PlaybackFallback>()?
        .cached(&user, track)
}

/// Attach `X-Timbre-Playback-Source` (when substituted by Smart Source Resolver,
/// fallback, explicit `prefer_provider`, or a linked local copy) and
/// `X-Timbre-Is-Preview` to a successful stream `GET`/`HEAD` response.
pub(crate) async fn apply_playback_headers(
    ctx: &Ctx,
    id: &str,
    forced_source: Option<&str>,
    response: Response,
) -> Response {
    if response.status >= 400 {
        return response;
    }
    if let Some(source) = forced_source {
        return response
            .with_header("x-timbre-playback-source", source.as_bytes())
            .with_header("x-timbre-is-preview", b"false");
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

pub(crate) struct TranscodeQuery {
    pub(crate) codec: Option<timbre_kernel::media::TargetCodec>,
    pub(crate) bitrate: Option<u32>,
    pub(crate) offset_ms: u64,
    pub(crate) estimate_length: bool,
    pub(crate) max_channels: Option<u8>,
    pub(crate) max_sample_rate: Option<u32>,
}

pub(crate) fn parse_transcode_query(
    req: &timbre_kernel::http::Request,
) -> Result<TranscodeQuery, ApiError> {
    use timbre_edge_api::params;
    use timbre_kernel::media::TargetCodec;
    let codec = match params::opt_str(req, "codec")? {
        Some(raw) => Some(
            TargetCodec::parse(raw)
                .ok_or_else(|| ApiError::invalid_param("Unsupported `codec` parameter."))?,
        ),
        None => None,
    };
    let bitrate = params::opt_u32(req, "bitrate")?;
    if bitrate == Some(0) {
        return Err(ApiError::invalid_param(
            "Query parameter `bitrate` must be positive.",
        ));
    }
    let offset_ms = params::opt_u64(req, "offset_ms")?.unwrap_or(0);
    let estimate_length = params::opt_bool(req, "estimate_length")?.unwrap_or(false);
    let max_channels = params::opt_u8(req, "max_channels")?;
    if max_channels == Some(0) {
        return Err(ApiError::invalid_param(
            "Query parameter `max_channels` must be positive.",
        ));
    }
    let max_sample_rate = params::opt_u32(req, "max_sample_rate")?;
    if max_sample_rate == Some(0) {
        return Err(ApiError::invalid_param(
            "Query parameter `max_sample_rate` must be positive.",
        ));
    }
    Ok(TranscodeQuery {
        codec,
        bitrate,
        offset_ms,
        estimate_length,
        max_channels,
        max_sample_rate,
    })
}
