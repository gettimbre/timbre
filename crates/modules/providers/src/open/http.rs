//! SSRF-guarded direct progressive HTTP/HTTPS [`ByteSource`] with
//! `Range: bytes=0-0` probing (never `HEAD`), `If-Range` pinning, and single
//! mid-stream signed-URL re-locate.

use super::cache::ResolvedHttpMeta;
use super::range_util::{
    CappedChunks, parse_content_range, parse_probe_total_size, parse_unsatisfiable_total,
};
use super::retry::{TRANSIENT_RETRY_DELAY, is_transient_failure, is_transient_http_status};
use super::{build_source_meta_parts, locate_fresh};
use crate::config::StreamFetchPolicyOverride;
use crate::failures::ProvidersFailure;
use crate::log_events;
use crate::permits::PermitChunks;
use crate::service::ProvidersCore;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use timbre_edge_fetch::{FetchPolicy, FetchRequest, FetchResponse, Fetcher};
use timbre_edge_plugin::{LocateHttp, LocateOutcome};
use timbre_kernel::entity::{EntityRef, ProviderId};
use timbre_kernel::http::Chunks;
use timbre_kernel::identity::UserName;
use timbre_kernel::media::ByteSpan;
use timbre_kernel::providers::{ByteSource, FormatPref, SourceMeta};
use timbre_kernel::{BoxFuture, Ctx, Fallible, log};

/// Per-hop connect/header timeout for direct remote audio streams.
pub(super) const STREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Per-chunk idle timeout for active direct remote audio streams.
pub(super) const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Build the SSRF-guarded [`FetchPolicy`] for direct HTTP/HLS audio streams.
pub(super) fn build_stream_fetch_policy(
    core: &ProvidersCore,
    ctx: &Ctx,
    provider: &ProviderId,
) -> FetchPolicy {
    if let Some(override_policy) = ctx.resource::<StreamFetchPolicyOverride>() {
        return override_policy.0.clone();
    }
    FetchPolicy {
        allow_http: false,
        fetch_hosts: core.supervisor.allowed_hosts(provider),
        proxy_url: core.supervisor.proxy_url(provider),
        max_redirects: 5,
        timeout: STREAM_CONNECT_TIMEOUT,
        idle_timeout: STREAM_IDLE_TIMEOUT,
        ..FetchPolicy::default()
    }
}

/// Resolve exact byte length (and optional `ETag`) for `LocateHttp`.
///
/// Uses `GET Range: bytes=0-0` instead of `HEAD` because signed CDN URLs are
/// frequently signed strictly for `GET`.
pub(super) async fn resolve_http_meta(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    user: &UserName,
    track: &EntityRef,
    accept: &[FormatPref],
    cached_meta: Option<ResolvedHttpMeta>,
    http: &LocateHttp,
) -> Fallible<(LocateHttp, ResolvedHttpMeta)> {
    if let Some(meta) = cached_meta {
        return Ok((http.clone(), meta));
    }
    if let Some(size) = http.size {
        let meta = ResolvedHttpMeta { size, etag: None };
        core.locators.set_http_meta(user, track, meta.clone());
        return Ok((http.clone(), meta));
    }
    let Some(provider) = track.source.provider() else {
        return Err(
            ProvidersFailure::BadRequest("Expected a remote track entity reference.").boxed(),
        );
    };
    let fetcher = Fetcher::new(build_stream_fetch_policy(core, ctx, provider))?;
    let Some(probe_span) = ByteSpan::new(0, 0) else {
        return Err(ProvidersFailure::Internal("invalid zero probe span".to_owned()).boxed());
    };

    let mut active = http.clone();
    let mut retried_transient = false;
    let mut relocated = false;
    for _ in 0_u8..3 {
        let req = FetchRequest::get(active.url.expose().clone())
            .with_range(probe_span)
            .with_headers(active.headers.clone());
        let resp = match fetcher.fetch(ctx, req).await {
            Ok(resp) => resp,
            Err(err) if !retried_transient && is_transient_failure(&*err) => {
                retried_transient = true;
                ctx.sleep(TRANSIENT_RETRY_DELAY).await;
                continue;
            }
            Err(err) => return Err(err),
        };
        if matches!(resp.status, 401 | 403 | 410) && !relocated {
            drop(resp);
            relocated = true;
            active = relocate_http(core, ctx, user, track, accept, &active, None).await?;
            continue;
        }
        if is_transient_http_status(resp.status) && !retried_transient {
            drop(resp);
            retried_transient = true;
            ctx.sleep(TRANSIENT_RETRY_DELAY).await;
            continue;
        }
        let etag = resp.header("etag").map(str::to_owned);
        let size = parse_probe_total_size(&resp).inspect_err(|err| {
            core.breaker.record_failure(ctx, provider, &**err, false);
        })?;
        drop(resp);
        core.breaker.record_success(ctx, provider);
        let resolved = ResolvedHttpMeta { size, etag };
        core.locators.set_http_meta(user, track, resolved.clone());
        return Ok((active, resolved));
    }
    let err = ProvidersFailure::UpstreamError("exhausted HTTP probe retries".to_owned()).boxed();
    core.breaker.record_failure(ctx, provider, &*err, false);
    Err(err)
}

pub(super) fn build_http_source_meta(track: &EntityRef, h: &LocateHttp, size: u64) -> SourceMeta {
    build_source_meta_parts(
        track,
        size,
        &h.format,
        &h.mime,
        &h.container,
        &h.codec,
        h.bitrate_kbps,
        h.sample_rate,
        h.channels,
        h.bit_depth,
        h.duration_ms,
    )
}

/// Random-access [`ByteSource`] fetching byte ranges directly from an upstream
/// HTTP/HTTPS origin through the SSRF-guarded [`Fetcher`].
pub(super) struct HttpByteSource {
    core: Arc<ProvidersCore>,
    user: UserName,
    track: EntityRef,
    accept: Vec<FormatPref>,
    meta: SourceMeta,
    state: Arc<Mutex<HttpSourceState>>,
}

struct HttpSourceState {
    located: LocateHttp,
    etag: Option<String>,
}

impl HttpByteSource {
    pub(super) fn new(
        core: Arc<ProvidersCore>,
        user: UserName,
        track: EntityRef,
        accept: Vec<FormatPref>,
        located: LocateHttp,
        resolved: ResolvedHttpMeta,
    ) -> Self {
        let meta = build_http_source_meta(&track, &located, resolved.size);
        Self {
            core,
            user,
            track,
            accept,
            meta,
            state: Arc::new(Mutex::new(HttpSourceState {
                located,
                etag: resolved.etag,
            })),
        }
    }
}

impl ByteSource for HttpByteSource {
    fn meta(&self) -> &SourceMeta {
        &self.meta
    }

    fn read(
        &self,
        ctx: &Ctx,
        span: ByteSpan,
    ) -> BoxFuture<Fallible<Pin<Box<dyn Chunks + Send + Sync>>>> {
        let core = Arc::clone(&self.core);
        let user = self.user.clone();
        let track = self.track.clone();
        let accept = self.accept.clone();
        let expected_size = self.meta.size;
        let state = Arc::clone(&self.state);
        let ctx = ctx.clone();

        Box::pin(async move {
            let Some(provider) = track.source.provider() else {
                return Err(ProvidersFailure::BadRequest(
                    "Expected a remote track entity reference.",
                )
                .boxed());
            };
            let permit = core.permits()?.try_acquire(&user, provider)?;
            let fetcher = Fetcher::new(build_stream_fetch_policy(&core, &ctx, provider))?;

            let mut retried_transient = false;
            let mut relocated = false;
            for _ in 0_u8..3 {
                let (located, pinned_etag) = {
                    let guard = state.lock().unwrap_or_else(PoisonError::into_inner);
                    (guard.located.clone(), guard.etag.clone())
                };
                let mut req = FetchRequest::get(located.url.expose().clone())
                    .with_range(span)
                    .with_headers(located.headers.clone());
                if let Some(etag) = pinned_etag.as_deref() {
                    req = req.with_if_range(etag);
                }
                let resp = match fetcher.fetch(&ctx, req).await {
                    Ok(resp) => resp,
                    Err(err) if !retried_transient && is_transient_failure(&*err) => {
                        retried_transient = true;
                        ctx.sleep(TRANSIENT_RETRY_DELAY).await;
                        continue;
                    }
                    Err(err) => {
                        core.breaker.record_failure(&ctx, provider, &*err, false);
                        return Err(err);
                    }
                };

                if matches!(resp.status, 401 | 403 | 410) && !relocated {
                    drop(resp);
                    relocated = true;
                    let fresh = relocate_http(
                        &core,
                        &ctx,
                        &user,
                        &track,
                        &accept,
                        &located,
                        Some(expected_size),
                    )
                    .await?;
                    let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
                    guard.located = fresh;
                    continue;
                }
                if is_transient_http_status(resp.status) && !retried_transient {
                    drop(resp);
                    retried_transient = true;
                    ctx.sleep(TRANSIENT_RETRY_DELAY).await;
                    continue;
                }

                let body = validate_range_response(
                    resp,
                    span,
                    expected_size,
                    pinned_etag.as_deref(),
                    &state,
                )?;
                let capped = CappedChunks::new(body, span.len());
                let chunks: Pin<Box<dyn Chunks + Send + Sync>> =
                    Box::pin(PermitChunks::new(capped, permit));
                return Ok(chunks);
            }

            Err(ProvidersFailure::UpstreamError("exhausted HTTP range retries".to_owned()).boxed())
        })
    }
}

async fn relocate_http(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    user: &UserName,
    track: &EntityRef,
    accept: &[FormatPref],
    previous: &LocateHttp,
    expected_size: Option<u64>,
) -> Fallible<LocateHttp> {
    core.locators.invalidate_track(user, track);
    let pin = previous.variant.as_deref();
    let outcome = locate_fresh(core, ctx, user, track, accept, pin).await?;
    let LocateOutcome::Http(fresh) = outcome else {
        return Err(ProvidersFailure::FormatChanged(
            "re-located stream changed delivery class away from HTTP".to_owned(),
        )
        .boxed());
    };
    if fresh.format != previous.format {
        return Err(ProvidersFailure::FormatChanged(format!(
            "re-located HTTP format changed from `{}` to `{}`",
            previous.format, fresh.format
        ))
        .boxed());
    }
    if let (Some(expected), Some(actual)) = (expected_size, fresh.size)
        && expected != actual
    {
        return Err(ProvidersFailure::FormatChanged(format!(
            "re-located HTTP byte size changed from {expected} to {actual}"
        ))
        .boxed());
    }
    log!(
        ctx,
        info,
        log_events::LOCATOR_REFRESHED,
        track = track.encode_wire().as_str(),
        kind = "http"
    );
    Ok(fresh)
}

fn validate_range_response(
    resp: FetchResponse,
    span: ByteSpan,
    expected_size: u64,
    sent_if_range: Option<&str>,
    state: &Mutex<HttpSourceState>,
) -> Fallible<Pin<Box<dyn Chunks + Send + Sync>>> {
    match resp.status {
        206 => {
            let range_hdr = resp.header("content-range").ok_or_else(|| {
                ProvidersFailure::UpstreamError("HTTP 206 missing `Content-Range`".to_owned())
                    .boxed()
            })?;
            let (start, _end, total) = parse_content_range(range_hdr)?;
            if start != span.start() {
                return Err(ProvidersFailure::UpstreamError(format!(
                    "HTTP 206 start {start} did not match requested {}",
                    span.start()
                ))
                .boxed());
            }
            if total != expected_size {
                return Err(ProvidersFailure::FormatChanged(format!(
                    "HTTP 206 total size {total} changed from pinned {expected_size}"
                ))
                .boxed());
            }
            if let Some(etag) = resp.header("etag") {
                let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(prev) = guard.etag.as_deref() {
                    if prev != etag {
                        return Err(ProvidersFailure::FormatChanged(
                            "upstream HTTP `ETag` changed mid-stream".to_owned(),
                        )
                        .boxed());
                    }
                } else {
                    guard.etag = Some(etag.to_owned());
                }
            }
            Ok(resp.body)
        }
        200 => {
            if sent_if_range.is_some() {
                return Err(ProvidersFailure::FormatChanged(
                    "upstream returned HTTP 200 for `If-Range` request".to_owned(),
                )
                .boxed());
            }
            let full_match = span.start() == 0
                && (resp.content_length == Some(expected_size) || span.len() == expected_size);
            if !full_match {
                return Err(ProvidersFailure::UpstreamError(
                    "upstream ignored `Range` header on non-full read".to_owned(),
                )
                .boxed());
            }
            Ok(resp.body)
        }
        416 => {
            if let Some(hdr) = resp.header("content-range")
                && let Some(total) = parse_unsatisfiable_total(hdr)
                && total != expected_size
            {
                return Err(ProvidersFailure::FormatChanged(format!(
                    "HTTP 416 total size {total} changed from pinned {expected_size}"
                ))
                .boxed());
            }
            Err(ProvidersFailure::UpstreamError("upstream returned HTTP 416".to_owned()).boxed())
        }
        other => Err(ProvidersFailure::UpstreamError(format!(
            "upstream HTTP range request returned status {other}"
        ))
        .boxed()),
    }
}
