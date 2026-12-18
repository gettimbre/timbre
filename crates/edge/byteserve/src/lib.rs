//! Std-only HTTP byte serving for [`Asset`] and [`Transcoded`] responses.

#![warn(missing_docs)]

pub mod cond;
pub mod date;
pub mod disposition;
#[cfg(feature = "fuzzing")]
pub mod fuzzing;
pub mod range;

pub use cond::if_none_match_etag;

use cond::{
    format_strong_etag, has_if_none_match, if_modified_since, if_none_match,
    if_range_allows_partial,
};
use date::format_http_date;
use disposition::format_attachment;
use range::{RangeResult, parse_range};
use timbre_kernel::http::{Body, Method, Request, Response};
use timbre_kernel::media::{Asset, Outcome, RangeAsk, Transcoded};
use timbre_kernel::providers::TimedStream;

/// Per-request options for [`serve_asset`].
#[derive(Clone, Debug, Default)]
pub struct ServeOptions {
    /// Optional client label passed through to the audio request log.
    pub client: Option<String>,
    /// When set, attach an RFC 5987 `Content-Disposition: attachment` header.
    pub download_filename: Option<String>,
}

/// Evaluate RFC 9110 conditionals and `Range` against `asset`, consume `asset`
/// via [`Asset::deliver`], and build the HTTP response.
#[must_use]
pub fn serve_asset(request: &Request, asset: Box<dyn Asset>, opts: &ServeOptions) -> Response {
    let meta = asset.meta().clone();
    let etag = format_strong_etag(&meta.validator);
    let last_modified = meta.modified.map(format_http_date);
    let client = opts.client.as_deref();
    let is_head = request.method == Method::Head;
    let is_get_or_head = matches!(request.method, Method::Get | Method::Head);

    // RFC 9110 section 13.2.2: If-None-Match takes precedence over
    // If-Modified-Since; on non-GET/HEAD methods a match answers 412 and
    // If-Modified-Since / Range are ignored. Remote sources with no mtime
    // (`modified == None`) skip If-Modified-Since and omit Last-Modified.
    if has_if_none_match(&request.headers) {
        if if_none_match(&request.headers, &meta.validator) {
            drop(asset.deliver(Outcome::NotModified, RangeAsk::None, client));
            let status = if is_get_or_head { 304 } else { 412 };
            return with_optional_last_modified(
                Response::new(status)
                    .with_header("etag", etag.as_bytes())
                    .with_header("cache-control", b"private, no-cache")
                    .with_header("x-content-type-options", b"nosniff"),
                last_modified.as_deref(),
            );
        }
    } else if is_get_or_head
        && let Some(modified) = meta.modified
        && if_modified_since(&request.headers, modified)
    {
        drop(asset.deliver(Outcome::NotModified, RangeAsk::None, client));
        return with_optional_last_modified(
            Response::new(304)
                .with_header("etag", etag.as_bytes())
                .with_header("cache-control", b"private, no-cache")
                .with_header("x-content-type-options", b"nosniff"),
            last_modified.as_deref(),
        );
    }

    let range_result = if !is_get_or_head {
        RangeResult::Ignored(RangeAsk::None)
    } else if if_range_allows_partial(&request.headers, &meta.validator) {
        parse_range(&request.headers, meta.size)
    } else {
        // Record what was asked while serving full 200.
        match parse_range(&request.headers, meta.size) {
            RangeResult::Ignored(ask) | RangeResult::Unsatisfiable(ask) => {
                RangeResult::Ignored(ask)
            }
            RangeResult::Satisfied(span) => RangeResult::Ignored(RangeAsk::Single(span)),
        }
    };

    match range_result {
        RangeResult::Unsatisfiable(asked) => {
            drop(asset.deliver(Outcome::Unsatisfiable, asked, client));
            let content_range = format!("bytes */{}", meta.size);
            with_optional_last_modified(
                Response::new(416)
                    .with_header("content-range", content_range.as_bytes())
                    .with_header("etag", etag.as_bytes())
                    .with_header("cache-control", b"private, no-cache")
                    .with_header("x-content-type-options", b"nosniff"),
                last_modified.as_deref(),
            )
        }
        RangeResult::Satisfied(span) => {
            let asked = RangeAsk::Single(span);
            let content_range = format!("bytes {}-{}/{}", span.start(), span.end(), meta.size);
            let body = deliver_body(asset, is_head, Outcome::Partial(span), asked, client);
            asset_response(
                206,
                &meta,
                span.len(),
                Some(&content_range),
                &etag,
                last_modified.as_deref(),
                opts,
                body,
            )
        }
        RangeResult::Ignored(asked) => {
            let body = deliver_body(asset, is_head, Outcome::Full, asked, client);
            asset_response(
                200,
                &meta,
                meta.size,
                None,
                &etag,
                last_modified.as_deref(),
                opts,
                body,
            )
        }
    }
}

fn with_optional_last_modified(resp: Response, last_modified: Option<&str>) -> Response {
    match last_modified {
        Some(value) => resp.with_header("last-modified", value.as_bytes()),
        None => resp,
    }
}

fn deliver_body(
    asset: Box<dyn Asset>,
    is_head: bool,
    outcome: Outcome,
    asked: RangeAsk,
    client: Option<&str>,
) -> Body {
    if is_head {
        drop(asset.deliver(Outcome::HeadOnly, asked, client));
        Body::Empty
    } else {
        match asset.deliver(outcome, asked, client) {
            Some(stream) => Body::Stream(stream),
            None => Body::Empty,
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared 200/206 response builder avoids duplicating header wiring"
)]
fn asset_response(
    status: u16,
    meta: &timbre_kernel::media::AssetMeta,
    length: u64,
    content_range: Option<&str>,
    etag: &str,
    last_modified: Option<&str>,
    opts: &ServeOptions,
    body: Body,
) -> Response {
    let len = length.to_string();
    let mut resp = with_optional_last_modified(
        Response::new(status)
            .with_header("content-type", meta.mime.as_bytes())
            .with_header("content-length", len.as_bytes())
            .with_header("accept-ranges", b"bytes")
            .with_header("etag", etag.as_bytes())
            .with_header("cache-control", b"private, no-cache")
            .with_header("x-content-type-options", b"nosniff")
            .with_body(body),
        last_modified,
    );
    if let Some(range) = content_range {
        resp = resp.with_header("content-range", range.as_bytes());
    }
    if let Some(name) = opts.download_filename.as_deref() {
        let disp = format_attachment(name);
        resp = resp.with_header("content-disposition", disp.as_bytes());
    }
    resp
}

/// Turn a [`Transcoded`] stream (or `head_only` probe) into an HTTP `200 OK`
/// response with `Accept-Ranges: none`, `Cache-Control: no-store`, no `ETag`,
/// `X-Content-Type-Options: nosniff`, and `X-Timbre-Start-Ms`.
#[must_use]
pub fn serve_transcoded(transcoded: Transcoded, head_only: bool) -> Response {
    let start_ms = u64::try_from(transcoded.actual_start.as_millis())
        .unwrap_or(u64::MAX)
        .to_string();
    let mut resp = Response::new(200)
        .with_header("content-type", transcoded.mime.as_bytes())
        .with_header("accept-ranges", b"none")
        .with_header("cache-control", b"no-store")
        .with_header("x-content-type-options", b"nosniff")
        .with_header("x-timbre-start-ms", start_ms.as_bytes());
    if let Some(len) = transcoded.content_length {
        let len_text = len.to_string();
        resp = resp.with_header("content-length", len_text.as_bytes());
    }
    if head_only {
        resp
    } else {
        match transcoded.body {
            Some(stream) => resp.with_body(Body::Stream(stream)),
            None => resp,
        }
    }
}

/// Turn a [`TimedStream`] into an HTTP `200 OK` chunked response carrying
/// `Accept-Ranges: none`, `Cache-Control: no-store`, `X-Timbre-Start-Ms`,
/// `X-Timbre-Container` and, when the source states it, the whole track's
/// `X-Timbre-Duration-Ms`.
#[must_use]
pub fn serve_timed(stream: TimedStream) -> Response {
    let start_ms = u64::try_from(stream.actual_start.as_millis())
        .unwrap_or(u64::MAX)
        .to_string();
    let mut resp = Response::new(200)
        .with_header("content-type", stream.mime.as_bytes())
        .with_header("accept-ranges", b"none")
        .with_header("cache-control", b"no-store")
        .with_header("x-content-type-options", b"nosniff")
        .with_header("x-timbre-start-ms", start_ms.as_bytes())
        .with_header("x-timbre-container", stream.container.as_bytes());
    if let Some(duration) = stream.duration.filter(|total| !total.is_zero()) {
        let total_ms = u64::try_from(duration.as_millis())
            .unwrap_or(u64::MAX)
            .to_string();
        resp = resp.with_header("x-timbre-duration-ms", total_ms.as_bytes());
    }
    resp.with_body(Body::Stream(stream.body))
}

/// Answer a `HEAD` probe for a remote `Timed` track without opening an
/// upstream audio transfer (`Accept-Ranges: none`, `Cache-Control: no-store`,
/// no `Content-Length`, no `X-Timbre-Start-Ms`).
#[must_use]
pub fn serve_timed_head(mime: &str) -> Response {
    Response::new(200)
        .with_header("content-type", mime.as_bytes())
        .with_header("accept-ranges", b"none")
        .with_header("cache-control", b"no-store")
        .with_header("x-content-type-options", b"nosniff")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::borrow::Cow;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use timbre_kernel::Fallible;
    use timbre_kernel::http::Chunks;
    use timbre_kernel::media::{AssetMeta, AssetValidator};

    struct OneChunk(Option<Vec<u8>>);

    impl Chunks for OneChunk {
        fn poll_chunk(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
        ) -> Poll<Option<Fallible<Vec<u8>>>> {
            Poll::Ready(self.get_mut().0.take().map(Ok))
        }
    }

    struct RemoteNoMtimeAsset(AssetMeta);

    impl Asset for RemoteNoMtimeAsset {
        fn meta(&self) -> &AssetMeta {
            &self.0
        }

        fn deliver(
            self: Box<Self>,
            outcome: Outcome,
            _: RangeAsk,
            _: Option<&str>,
        ) -> Option<Pin<Box<dyn Chunks + Send + Sync>>> {
            match outcome {
                Outcome::Full | Outcome::Partial(_) => {
                    Some(Box::pin(OneChunk(Some(b"0123456789".to_vec()))))
                }
                _ => None,
            }
        }
    }

    fn test_req(headers: &[(&str, &str)]) -> Request {
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        Request {
            method: Method::Get,
            path: "/stream".to_owned(),
            param: None,
            params: Vec::new(),
            query: Vec::new(),
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.as_bytes().to_vec()))
                .collect(),
            peer: SocketAddr::new(ip, 1234),
            client: ip,
            from_trusted_proxy: false,
            body: Body::Empty,
        }
    }

    #[test]
    fn remote_asset_without_mtime_skips_if_modified_since_and_omits_last_modified() {
        let meta = AssetMeta {
            size: 10,
            modified: None,
            validator: AssetValidator::from_bytes(&[0xde, 0xad]),
            mime: Cow::Owned("audio/ogg".to_owned()),
            container: "ogg".to_owned(),
            codec: "vorbis".to_owned(),
        };

        // Any If-Modified-Since header must still serve 200 (never spurious 304).
        let resp = serve_asset(
            &test_req(&[("if-modified-since", "Sun, 06 Nov 2099 08:49:37 GMT")]),
            Box::new(RemoteNoMtimeAsset(meta.clone())),
            &ServeOptions::default(),
        );
        assert_eq!(resp.status, 200);
        assert!(resp.header("last-modified").is_none());
        assert_eq!(resp.header("etag"), Some(b"\"dead\"".as_slice()));

        // Matching If-None-Match still returns 304 without Last-Modified.
        let not_mod = serve_asset(
            &test_req(&[("if-none-match", "\"dead\"")]),
            Box::new(RemoteNoMtimeAsset(meta)),
            &ServeOptions::default(),
        );
        assert_eq!(not_mod.status, 304);
        assert!(not_mod.header("last-modified").is_none());
        assert_eq!(not_mod.header("etag"), Some(b"\"dead\"".as_slice()));

        // Timed HEAD omits Content-Length and X-Timbre-Start-Ms.
        let head = serve_timed_head("audio/mpeg");
        assert_eq!(head.status, 200);
        assert_eq!(head.header("accept-ranges"), Some(b"none".as_slice()));
        assert_eq!(head.header("cache-control"), Some(b"no-store".as_slice()));
        assert!(head.header("content-length").is_none());
        assert!(head.header("x-timbre-start-ms").is_none());
    }

    #[test]
    fn timed_stream_states_the_whole_track_duration_only_when_known() {
        let serve = |duration| {
            serve_timed(TimedStream {
                mime: "audio/mp4".to_owned(),
                container: "fmp4".to_owned(),
                codec: "aac".to_owned(),
                actual_start: std::time::Duration::from_millis(20_015),
                duration,
                seekable: true,
                body: Box::pin(OneChunk(None)),
            })
        };
        let known = serve(Some(std::time::Duration::from_millis(183_456)));
        assert_eq!(
            known.header("x-timbre-duration-ms"),
            Some(b"183456".as_slice())
        );
        assert_eq!(known.header("x-timbre-start-ms"), Some(b"20015".as_slice()));
        assert!(serve(None).header("x-timbre-duration-ms").is_none());
    }
}
