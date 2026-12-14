//! Single-step HLS resource fetch with optional manifest refresh on HTTP
//! `401`/`403`/`410`, container byte-sniffing, and fMP4 HE-AAC guarding.

use super::sniff::{canonical_init_map_key, detect_he_aac_fmp4, sniff_container};
use super::{
    HlsContainer, HlsParseOptions, HlsPlaylist, HlsRefresher, parse_media_playlist_with_options,
    verify_playlist_compatible_with_container,
};
use crate::body::collect_chunks_capped;
use crate::client::{FetchMethod, FetchRequest, FetchResponse, Fetcher};
use crate::failures::FetchFailure;
use crate::headers::validate_plugin_headers;
use crate::log_events::FETCH_HLS_REFRESH;
use crate::url::{Origin, ParsedUrl};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use timbre_kernel::http::Chunks;
use timbre_kernel::media::ByteSpan;
use timbre_kernel::{Ctx, Fallible, Secret, log};

/// Hard cap for a buffered fMP4 `#EXT-X-MAP` initialization segment (1 MiB).
const MAX_INIT_MAP_BYTES: u64 = 1024 * 1024;

pub(super) struct FetchedStep {
    pub(super) body: Pin<Box<dyn Chunks + Send + Sync>>,
    pub(super) refreshed_playlist: Option<HlsPlaylist>,
    pub(super) refreshed_headers: Option<Secret<Vec<(String, String)>>>,
    pub(super) did_refresh: bool,
    pub(super) sent_init_map_key: Option<(String, Option<ByteSpan>)>,
    pub(super) advance_segment: bool,
}

pub(super) enum StepTarget {
    InitMap {
        index: usize,
        uri: String,
        range: Option<ByteSpan>,
    },
    Segment {
        index: usize,
        uri: String,
        range: Option<ByteSpan>,
    },
}

pub(super) struct StepContext {
    pub(super) ctx: Ctx,
    pub(super) fetcher: Arc<Fetcher>,
    pub(super) playlist: HlsPlaylist,
    pub(super) effective_container: HlsContainer,
    pub(super) declared_container: Option<HlsContainer>,
    pub(super) headers: Secret<Vec<(String, String)>>,
    pub(super) refresher: HlsRefresher,
    pub(super) allow_refresh: bool,
}

pub(super) async fn fetch_with_optional_refresh(
    step_ctx: StepContext,
    target: StepTarget,
) -> Fallible<FetchedStep> {
    let (index, uri, range, is_init_map) = match target {
        StepTarget::InitMap { index, uri, range } => (index, uri, range, true),
        StepTarget::Segment { index, uri, range } => (index, uri, range, false),
    };

    let first_resp = step_ctx
        .fetcher
        .fetch(
            &step_ctx.ctx,
            FetchRequest {
                url: uri.clone(),
                method: FetchMethod::Get,
                range,
                if_range: None,
                headers: headers_for(&step_ctx.playlist.origin, &uri, &step_ctx.headers),
            },
        )
        .await?;

    if (200..300).contains(&first_resp.status) {
        let body =
            finalize_step_body(first_resp, is_init_map, step_ctx.effective_container).await?;
        let sent_init_map_key = is_init_map.then(|| canonical_init_map_key(&uri, range));
        return Ok(FetchedStep {
            body,
            refreshed_playlist: None,
            refreshed_headers: None,
            did_refresh: false,
            sent_init_map_key,
            advance_segment: !is_init_map,
        });
    }

    let is_expired = matches!(first_resp.status, 401 | 403 | 410);
    if !is_expired || !step_ctx.allow_refresh || matches!(step_ctx.refresher, HlsRefresher::None) {
        return Err(FetchFailure::UpstreamError {
            reason: format!("HLS resource returned HTTP {}", first_resp.status),
        }
        .boxed());
    }
    let trigger_status = first_resp.status;
    drop(first_resp);

    refresh_and_retry(&step_ctx, trigger_status, index, is_init_map).await
}

async fn refresh_and_retry(
    step_ctx: &StepContext,
    trigger_status: u16,
    index: usize,
    is_init_map: bool,
) -> Fallible<FetchedStep> {
    let (manifest_url, next_headers) = match &step_ctx.refresher {
        HlsRefresher::None => {
            return Err(FetchFailure::UpstreamError {
                reason: format!("HLS resource returned HTTP {trigger_status}"),
            }
            .boxed());
        }
        HlsRefresher::StaticUrl(url) => (url.clone(), step_ctx.headers.clone()),
        HlsRefresher::Resolve(resolver) => {
            let target = resolver().await?;
            let _ = validate_plugin_headers(target.headers.expose())?;
            (target.manifest_url, target.headers)
        }
    };

    log!(
        step_ctx.ctx,
        info,
        FETCH_HLS_REFRESH,
        trigger_status = trigger_status,
        segment = u64::try_from(index).unwrap_or(u64::MAX),
    );

    let manifest_resp = step_ctx
        .fetcher
        .fetch_bytes(
            &step_ctx.ctx,
            FetchRequest {
                url: manifest_url.expose().clone(),
                method: FetchMethod::Get,
                range: None,
                if_range: None,
                headers: next_headers.clone(),
            },
        )
        .await?;

    if !(200..300).contains(&manifest_resp.status) {
        return Err(FetchFailure::UpstreamError {
            reason: format!(
                "HLS manifest refresh returned HTTP {}",
                manifest_resp.status
            ),
        }
        .boxed());
    }

    let manifest_text = std::str::from_utf8(&manifest_resp.bytes).map_err(|_| {
        FetchFailure::PlaylistInvalid {
            reason: "refreshed HLS playlist is not valid UTF-8".to_owned(),
        }
        .boxed()
    })?;
    let refreshed = parse_media_playlist_with_options(
        manifest_resp.final_url.expose(),
        manifest_text,
        HlsParseOptions {
            allow_live: !step_ctx.playlist.is_vod,
        },
    )?;
    let refreshed_effective = refreshed.effective_container(step_ctx.declared_container)?;
    verify_playlist_compatible_with_container(
        &step_ctx.playlist,
        &refreshed,
        step_ctx.effective_container,
        refreshed_effective,
    )?;

    let (retry_uri, retry_range) = resolve_retry_target(&refreshed, index, is_init_map)?;
    let retry_resp = step_ctx
        .fetcher
        .fetch(
            &step_ctx.ctx,
            FetchRequest {
                url: retry_uri.clone(),
                method: FetchMethod::Get,
                range: retry_range,
                if_range: None,
                headers: headers_for(&refreshed.origin, &retry_uri, &next_headers),
            },
        )
        .await?;

    if !(200..300).contains(&retry_resp.status) {
        return Err(FetchFailure::UpstreamError {
            reason: format!(
                "HLS resource returned HTTP {} after refresh",
                retry_resp.status
            ),
        }
        .boxed());
    }

    let body = finalize_step_body(retry_resp, is_init_map, step_ctx.effective_container).await?;
    let sent_init_map_key = is_init_map.then(|| canonical_init_map_key(&retry_uri, retry_range));
    Ok(FetchedStep {
        body,
        refreshed_playlist: Some(refreshed),
        refreshed_headers: Some(next_headers),
        did_refresh: true,
        sent_init_map_key,
        advance_segment: !is_init_map,
    })
}

async fn finalize_step_body(
    response: FetchResponse,
    is_init_map: bool,
    effective: HlsContainer,
) -> Fallible<Pin<Box<dyn Chunks + Send + Sync>>> {
    if !is_init_map {
        return Ok(response.body);
    }
    if let Some(declared) = response.content_length
        && declared > MAX_INIT_MAP_BYTES
    {
        return Err(FetchFailure::ResponseTooLarge {
            max_bytes: MAX_INIT_MAP_BYTES,
        }
        .boxed());
    }
    let bytes = collect_chunks_capped(response.body, MAX_INIT_MAP_BYTES).await?;
    if let Some(sniffed) = sniff_container(&bytes) {
        if sniffed == HlsContainer::MpegTs {
            return Err(FetchFailure::UnsupportedContainer {
                container: sniffed.as_str().to_owned(),
            }
            .boxed());
        }
        if sniffed != effective {
            return Err(FetchFailure::FormatChanged {
                reason: format!(
                    "HLS init map bytes sniffed as {} instead of {}",
                    sniffed.as_str(),
                    effective.as_str()
                ),
            }
            .boxed());
        }
    }
    if effective == HlsContainer::Fmp4 && detect_he_aac_fmp4(&bytes) {
        return Err(FetchFailure::UnsupportedCodec {
            codec: "he-aac".to_owned(),
        }
        .boxed());
    }
    Ok(Box::pin(OneChunk(Some(bytes))))
}

/// Plugin headers may carry credentials for the manifest host; a playlist
/// can point segments anywhere, so other origins get none.
fn headers_for(
    manifest: &Origin,
    uri: &str,
    headers: &Secret<Vec<(String, String)>>,
) -> Secret<Vec<(String, String)>> {
    let same_origin = ParsedUrl::parse(uri).is_ok_and(|url| &url.origin() == manifest);
    if same_origin {
        headers.clone()
    } else {
        Secret::new(Vec::new())
    }
}

struct OneChunk(Option<Vec<u8>>);

impl Chunks for OneChunk {
    fn poll_chunk(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Fallible<Vec<u8>>>> {
        Poll::Ready(self.get_mut().0.take().map(Ok))
    }
}

fn resolve_retry_target(
    refreshed: &HlsPlaylist,
    index: usize,
    is_init_map: bool,
) -> Fallible<(String, Option<ByteSpan>)> {
    let Some(seg) = refreshed.segments.get(index) else {
        return Err(FetchFailure::FormatChanged {
            reason: "refreshed HLS playlist no longer contains requested segment".to_owned(),
        }
        .boxed());
    };
    if is_init_map {
        let Some(map_uri) = seg
            .init_map_uri
            .as_deref()
            .or(refreshed.init_map_uri.as_deref())
        else {
            return Err(FetchFailure::FormatChanged {
                reason: "refreshed HLS playlist removed `#EXT-X-MAP`".to_owned(),
            }
            .boxed());
        };
        Ok((
            map_uri.to_owned(),
            seg.init_map_byte_range.or(refreshed.init_map_byte_range),
        ))
    } else {
        Ok((seg.uri.clone(), seg.byte_range))
    }
}
