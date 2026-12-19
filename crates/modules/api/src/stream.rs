//! Audio streaming, playback decision, and transcoding endpoints.

use crate::profile;
use crate::stream_resolve::{
    apply_playback_headers, preview_header_value, remote_decision_response, resolve_optional_prefer,
};
use crate::support::{ApiError, client_label, from_failure, path_param};
use std::time::Duration;
use timbre_edge_api::convert::stream_decision_wire;
use timbre_edge_api::envelope::{MAX_CODEC_ARRAY_LEN, json_ok, parse_optional_json_body};
use timbre_edge_api::model_stream::StreamDecisionRequest;
use timbre_edge_api::params;
use timbre_edge_byteserve::{
    ServeOptions, serve_asset, serve_timed, serve_timed_head, serve_transcoded,
};
use timbre_kernel::artwork::ArtworkEnricher;
use timbre_kernel::catalog::{Catalog, MediaSource};
use timbre_kernel::directory::{StreamFormat, StreamProfile};
use timbre_kernel::entity::{EntityKind, EntityRef};
use timbre_kernel::http::{Method, Request, Response};
use timbre_kernel::media::{
    ClientCapabilities, CodecProfile, Media, OpenedStream, StreamProbe, TargetCodec,
    TranscodeRequest,
};
use timbre_kernel::{BoxFuture, Ctx, Fallible};

/// Maximum direct-play codec entries accepted in one decision request.
const MAX_CODEC_ENTRIES: usize = MAX_CODEC_ARRAY_LEN;

/// `GET` and `HEAD /api/v1/stream/{id}`.
pub(crate) fn direct(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    Box::pin(async move {
        let Some(media) = ctx.ports().get::<dyn Media>() else {
            return Ok(
                ApiError::unavailable("Streaming service is not available.").into_response(&ctx)
            );
        };
        let id = match path_param(&req, "id") {
            Ok(id) => id.to_owned(),
            Err(err) => return Ok(err.into_response(&ctx)),
        };
        if req.method != Method::Head {
            enqueue_local_art(&ctx, &id);
        }
        let offset_ms = match params::opt_u64(&req, "offset_ms") {
            Ok(v) => v.unwrap_or(0),
            Err(err) => return Ok(ApiError::from(err).into_response(&ctx)),
        };
        let (target_id, forced_source) = match resolve_optional_prefer(&ctx, &req, &id).await {
            Ok(pair) => pair,
            Err(err) => return Ok(err.into_response(&ctx)),
        };
        let opts = ServeOptions {
            client: Some(client_label(&req)),
            download_filename: None,
        };
        let src = forced_source.as_deref();
        if req.method == Method::Head {
            return match media.head_stream(&ctx, &target_id).await {
                Ok(StreamProbe::Asset(asset)) => {
                    Ok(
                        apply_playback_headers(&ctx, &id, src, serve_asset(&req, asset, &opts))
                            .await,
                    )
                }
                Ok(StreamProbe::Timed { mime }) => {
                    Ok(apply_playback_headers(&ctx, &id, src, serve_timed_head(&mime)).await)
                }
                Err(failure) => Ok(from_failure(&ctx, &*failure)),
            };
        }
        match media
            .open_stream(&ctx, &target_id, Duration::from_millis(offset_ms))
            .await
        {
            Ok(OpenedStream::Asset(asset)) => {
                Ok(apply_playback_headers(&ctx, &id, src, serve_asset(&req, asset, &opts)).await)
            }
            Ok(OpenedStream::Timed(timed)) => {
                Ok(apply_playback_headers(&ctx, &id, src, serve_timed(timed)).await)
            }
            Err(failure) => Ok(from_failure(&ctx, &*failure)),
        }
    })
}

/// `POST /api/v1/stream/{id}/decision`.
pub(crate) fn decision(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    Box::pin(async move {
        let Some(media) = ctx.ports().get::<dyn Media>() else {
            return Ok(
                ApiError::unavailable("Streaming service is not available.").into_response(&ctx)
            );
        };
        let id = match path_param(&req, "id") {
            Ok(id) => id.to_owned(),
            Err(err) => return Ok(err.into_response(&ctx)),
        };
        if req.method != Method::Head {
            enqueue_local_art(&ctx, &id);
        }
        let body: StreamDecisionRequest = match parse_optional_json_body(&req) {
            Ok(body) => body,
            Err(err) => return Ok(ApiError::from(err).into_response(&ctx)),
        };
        let parsed = match validate_decision_request(&body) {
            Ok(parsed) => parsed,
            Err(err) => return Ok(err.into_response(&ctx)),
        };

        let remote = EntityRef::parse_wire(EntityKind::Track, &id).is_ok_and(|r| !r.is_local());
        // A remote id with a linked local file decides as that file.
        let linked = if remote {
            crate::links::linked_local(&ctx, &id).await
        } else {
            None
        };
        if remote && linked.is_none() {
            return match media.decide(&ctx, &id, ClientCapabilities::default()).await {
                Ok(verdict) => Ok(remote_decision_response(&ctx, &id, &verdict).await),
                Err(failure) => Ok(from_failure(&ctx, &*failure)),
            };
        }
        let target_id = linked.clone().unwrap_or(id);
        enqueue_local_art(&ctx, &target_id);

        let Some(catalog) = ctx.ports().get::<dyn Catalog>() else {
            return Ok(
                ApiError::unavailable("Catalog service is not available.").into_response(&ctx)
            );
        };

        let work_ctx = ctx.clone();
        let src_id = target_id.clone();
        let source = match ctx
            .blocking(move || catalog.media_source(&work_ctx, &src_id))
            .await
        {
            Ok(Ok(source)) => source,
            Ok(Err(failure)) | Err(failure) => return Ok(from_failure(&ctx, &*failure)),
        };

        let effective = profile::effective(
            &ctx,
            StreamProfile {
                max_bitrate_kbps: body.max_bitrate_kbps,
                format: None,
            },
        )
        .await;
        let caps = build_capabilities(&body, &parsed, &source, effective);

        match media.decide(&ctx, &target_id, caps).await {
            Ok(verdict) => {
                let wire = if let Some(local_id) = linked {
                    stream_decision_wire(&source, &verdict).with_resolution(
                        false,
                        Some("library".to_owned()),
                        Some(local_id),
                    )
                } else {
                    stream_decision_wire(&source, &verdict)
                };
                let mut resp =
                    json_ok(&wire).with_header("x-timbre-is-preview", preview_header_value(false));
                if wire.resolved_source.is_some() {
                    resp = resp.with_header("x-timbre-playback-source", b"library");
                }
                Ok(resp)
            }
            Err(failure) => Ok(from_failure(&ctx, &*failure)),
        }
    })
}

/// `GET` and `HEAD /api/v1/stream/{id}/transcode`.
pub(crate) fn transcode(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    Box::pin(async move {
        let Some(media) = ctx.ports().get::<dyn Media>() else {
            return Ok(
                ApiError::unavailable("Streaming service is not available.").into_response(&ctx)
            );
        };
        let id = match path_param(&req, "id") {
            Ok(id) => id.to_owned(),
            Err(err) => return Ok(err.into_response(&ctx)),
        };
        if req.method != Method::Head {
            enqueue_local_art(&ctx, &id);
        }
        let parsed = match parse_transcode_query(&req) {
            Ok(parsed) => parsed,
            Err(err) => return Ok(err.into_response(&ctx)),
        };
        let asked = StreamProfile {
            max_bitrate_kbps: parsed.bitrate,
            format: parsed.codec.map(StreamFormat::Transcode),
        };
        let effective = profile::effective(&ctx, asked).await;
        let codec = parsed
            .codec
            .or(match effective.format {
                Some(StreamFormat::Transcode(c)) => Some(c),
                Some(StreamFormat::Raw) | None => None,
            })
            .unwrap_or(TargetCodec::Opus);
        let bitrate_kbps = parsed.bitrate.or(effective.max_bitrate_kbps);
        let head_only = req.method == Method::Head;
        if !head_only {
            enqueue_local_art(&ctx, &id);
        }
        let transcode_req = TranscodeRequest {
            track_id: id,
            codec,
            bitrate_kbps,
            max_sample_rate: parsed.max_sample_rate,
            max_channels: parsed.max_channels,
            time_offset: Duration::from_millis(parsed.offset_ms),
            estimate_content_length: parsed.estimate_length,
            head_only,
            client: Some(client_label(&req)),
        };
        match media.transcode(&ctx, transcode_req).await {
            Ok(transcoded) => Ok(serve_transcoded(transcoded, head_only)),
            Err(failure) => Ok(from_failure(&ctx, &*failure)),
        }
    })
}

fn enqueue_local_art(ctx: &Ctx, id: &str) {
    if !id.contains('~')
        && let Some(enricher) = ctx.ports().get::<dyn ArtworkEnricher>()
    {
        enricher.enqueue_track(ctx, id);
    }
}

struct TranscodeQuery {
    codec: Option<TargetCodec>,
    bitrate: Option<u32>,
    offset_ms: u64,
    estimate_length: bool,
    max_channels: Option<u8>,
    max_sample_rate: Option<u32>,
}

fn parse_transcode_query(req: &Request) -> Result<TranscodeQuery, ApiError> {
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

struct ValidatedDecision {
    transcode_targets: Option<Vec<TargetCodec>>,
}

fn validate_decision_request(body: &StreamDecisionRequest) -> Result<ValidatedDecision, ApiError> {
    if body.max_bitrate_kbps == Some(0) {
        return Err(ApiError::invalid_param(
            "Field `max_bitrate_kbps` must be positive.",
        ));
    }
    if body.max_channels == Some(0) {
        return Err(ApiError::invalid_param(
            "Field `max_channels` must be positive.",
        ));
    }
    if body.max_sample_rate == Some(0) {
        return Err(ApiError::invalid_param(
            "Field `max_sample_rate` must be positive.",
        ));
    }
    if body
        .direct_play_codecs
        .as_ref()
        .is_some_and(|list| list.len() > MAX_CODEC_ENTRIES)
    {
        return Err(ApiError::invalid_param(
            "Field `direct_play_codecs` has too many entries.",
        ));
    }
    let transcode_targets = match body.transcode_targets.as_ref() {
        Some(raw) if raw.len() > MAX_CODEC_ENTRIES => {
            return Err(ApiError::invalid_param(
                "Field `transcode_targets` has too many entries.",
            ));
        }
        Some(raw) => {
            let mut targets = Vec::with_capacity(raw.len());
            for label in raw {
                let codec = TargetCodec::parse(label).ok_or_else(|| {
                    ApiError::invalid_param("Unsupported codec in `transcode_targets`.")
                })?;
                targets.push(codec);
            }
            Some(targets)
        }
        None => None,
    };
    Ok(ValidatedDecision { transcode_targets })
}

fn build_capabilities(
    body: &StreamDecisionRequest,
    parsed: &ValidatedDecision,
    source: &MediaSource,
    effective: StreamProfile,
) -> ClientCapabilities {
    let max_bitrate_kbps =
        if body.max_bitrate_kbps.is_none() && effective.format == Some(StreamFormat::Raw) {
            None
        } else {
            body.max_bitrate_kbps.or(effective.max_bitrate_kbps)
        };

    let transcode_targets = match effective.format {
        Some(StreamFormat::Transcode(forced)) => vec![forced],
        Some(StreamFormat::Raw) | None => match parsed.transcode_targets.as_ref() {
            Some(list) if !list.is_empty() => list.clone(),
            _ => vec![TargetCodec::Opus, TargetCodec::Aac, TargetCodec::Mp3],
        },
    };

    let direct_play = match body.direct_play_codecs.as_ref() {
        Some(codecs) => {
            let profiles = profile::expand_codec_profiles(codecs);
            match effective.format {
                Some(StreamFormat::Transcode(target)) => {
                    let wanted = target.codec_name();
                    profiles
                        .into_iter()
                        .filter(|profile| {
                            profile
                                .codecs
                                .iter()
                                .any(|codec| codec.eq_ignore_ascii_case(wanted))
                        })
                        .collect()
                }
                Some(StreamFormat::Raw) | None => profiles,
            }
        }
        None => match effective.format {
            Some(StreamFormat::Raw) => vec![CodecProfile {
                container: source.container.clone(),
                codecs: vec![source.codec.clone()],
                max_bitrate_kbps: None,
                max_channels: None,
                max_sample_rate: None,
            }],
            Some(StreamFormat::Transcode(_)) | None => Vec::new(),
        },
    };

    ClientCapabilities {
        direct_play,
        transcode_targets,
        max_bitrate_kbps,
        max_transcode_bitrate_kbps: max_bitrate_kbps,
        max_channels: body.max_channels,
        max_transcode_channels: body.max_channels,
        max_sample_rate: body.max_sample_rate,
        max_transcode_sample_rate: body.max_sample_rate,
    }
}
