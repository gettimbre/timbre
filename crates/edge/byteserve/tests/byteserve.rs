//! RFC 9110 Range, conditional, HTTP-date, Content-Disposition and serving tests.

use std::borrow::Cow;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, UNIX_EPOCH};
use timbre_edge_byteserve::date::{format_http_date, format_unix_secs, parse_http_date};
use timbre_edge_byteserve::disposition::format_attachment;
use timbre_edge_byteserve::range::{RangeResult, parse_range, parse_range_header};
use timbre_edge_byteserve::{ServeOptions, serve_asset, serve_transcoded};
use timbre_kernel::Fallible;
use timbre_kernel::http::{Body, Chunks, Method, Request};
use timbre_kernel::media::{
    Asset, AssetMeta, AssetValidator, ByteSpan, Outcome, RangeAsk, Transcoded,
};

struct FixedChunks(Option<Vec<u8>>);

impl Chunks for FixedChunks {
    fn poll_chunk(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Fallible<Vec<u8>>>> {
        match self.get_mut().0.take() {
            Some(bytes) => Poll::Ready(Some(Ok(bytes))),
            None => Poll::Ready(None),
        }
    }
}

type DeliveryRecord = Arc<Mutex<Option<(Outcome, RangeAsk, Option<String>)>>>;

struct StubAsset {
    meta: AssetMeta,
    data: Vec<u8>,
    delivered: DeliveryRecord,
}

impl StubAsset {
    fn new(data: Vec<u8>, secs: u64, token: &[u8]) -> (Self, DeliveryRecord) {
        let delivered = Arc::new(Mutex::new(None));
        let size = u64::try_from(data.len()).unwrap_or(0);
        let meta = AssetMeta {
            size,
            modified: Some(UNIX_EPOCH + Duration::from_secs(secs)),
            validator: AssetValidator::from_bytes(token),
            mime: Cow::Borrowed("audio/flac"),
            container: "flac".to_owned(),
            codec: "flac".to_owned(),
        };
        (
            Self {
                meta,
                data,
                delivered: Arc::clone(&delivered),
            },
            delivered,
        )
    }
}

impl Asset for StubAsset {
    fn meta(&self) -> &AssetMeta {
        &self.meta
    }

    fn deliver(
        self: Box<Self>,
        outcome: Outcome,
        asked: RangeAsk,
        client: Option<&str>,
    ) -> Option<Pin<Box<dyn Chunks + Send + Sync>>> {
        if let Ok(mut guard) = self.delivered.lock() {
            *guard = Some((outcome, asked, client.map(str::to_owned)));
        }
        match outcome {
            Outcome::Full => Some(Box::pin(FixedChunks(Some(self.data)))),
            Outcome::Partial(span) => {
                let s = usize::try_from(span.start()).ok()?;
                let e = usize::try_from(span.end()).ok()?;
                let slice = self.data.get(s..=e)?.to_vec();
                Some(Box::pin(FixedChunks(Some(slice))))
            }
            Outcome::NotModified | Outcome::Unsatisfiable | Outcome::HeadOnly => None,
        }
    }
}

fn req(method: Method, headers: &[(&str, &str)]) -> Request {
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    Request {
        method,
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
fn range_parser_handles_single_suffix_open_overflow_and_ignores_multi() {
    assert_eq!(
        parse_range_header(b"BYTES= 0-9 ", 100),
        RangeResult::Satisfied(ByteSpan::new(0, 9).unwrap())
    );
    assert_eq!(
        parse_range_header(b"bytes=90-", 100),
        RangeResult::Satisfied(ByteSpan::new(90, 99).unwrap())
    );
    assert_eq!(
        parse_range_header(b"bytes=-15", 100),
        RangeResult::Satisfied(ByteSpan::new(85, 99).unwrap())
    );
    assert_eq!(
        parse_range_header(b"bytes=-500", 100),
        RangeResult::Satisfied(ByteSpan::new(0, 99).unwrap())
    );
    // Overflow end clamps; overflow start is unsatisfiable; inverted is ignored.
    assert_eq!(
        parse_range_header(b"bytes=5-999999999999999999999999999999", 100),
        RangeResult::Satisfied(ByteSpan::new(5, 99).unwrap())
    );
    assert_eq!(
        parse_range_header(
            b"bytes=999999999999999999999999999999-9999999999999999999999999999999",
            100
        ),
        RangeResult::Unsatisfiable(RangeAsk::Invalid)
    );
    assert_eq!(
        parse_range_header(b"bytes=20-10", 100),
        RangeResult::Ignored(RangeAsk::Invalid)
    );
    // Empty file: any valid range is unsatisfiable (416 bytes */0).
    assert_eq!(
        parse_range_header(b"bytes=0-0", 0),
        RangeResult::Unsatisfiable(RangeAsk::Single(ByteSpan::new(0, 0).unwrap()))
    );
    assert_eq!(
        parse_range_header(b"bytes=-5", 0),
        RangeResult::Unsatisfiable(RangeAsk::Invalid)
    );
    assert_eq!(
        parse_range_header(b"bytes=-0", 100),
        RangeResult::Unsatisfiable(RangeAsk::Invalid)
    );
    // Multi-range, unknown unit, overlong header, duplicate headers -> ignore.
    assert_eq!(
        parse_range_header(b"bytes=0-1, 2-3, 4-5", 100),
        RangeResult::Ignored(RangeAsk::Multi(3))
    );
    assert_eq!(
        parse_range_header(b"items=0-5", 100),
        RangeResult::Ignored(RangeAsk::Invalid)
    );
    let overlong = format!("bytes=0-{}", "9".repeat(300));
    assert_eq!(
        parse_range_header(overlong.as_bytes(), 100),
        RangeResult::Ignored(RangeAsk::Invalid)
    );
    let dup = vec![
        ("range".to_owned(), b"bytes=0-5".to_vec()),
        ("range".to_owned(), b"bytes=6-9".to_vec()),
    ];
    assert_eq!(
        parse_range(&dup, 100),
        RangeResult::Ignored(RangeAsk::Invalid)
    );
}

#[test]
fn http_dates_roundtrip_and_parse_all_three_rfc9110_formats() {
    // Sun, 06 Nov 1994 08:49:37 GMT == 784_111_777
    assert_eq!(
        format_unix_secs(784_111_777),
        "Sun, 06 Nov 1994 08:49:37 GMT"
    );
    assert_eq!(
        parse_http_date(b"Sun, 06 Nov 1994 08:49:37 GMT"),
        Some(784_111_777)
    );
    assert_eq!(
        parse_http_date(b"Sunday, 06-Nov-94 08:49:37 GMT"),
        Some(784_111_777)
    );
    assert_eq!(
        parse_http_date(b"Sun Nov  6 08:49:37 1994"),
        Some(784_111_777)
    );
    // Leap day valid in 2024, rejected in 2023.
    let leap = parse_http_date(b"Thu, 29 Feb 2024 00:00:00 GMT").unwrap();
    assert_eq!(format_unix_secs(leap), "Thu, 29 Feb 2024 00:00:00 GMT");
    assert!(parse_http_date(b"Wed, 29 Feb 2023 00:00:00 GMT").is_none());
    assert!(parse_http_date(b"not a date").is_none());
    // Timestamps past year 9999 clamp cleanly to 4-digit IMF-fixdate max.
    let clamped = format_unix_secs(u64::MAX);
    assert_eq!(clamped, "Fri, 31 Dec 9999 23:59:59 GMT");
    assert_eq!(
        parse_http_date(clamped.as_bytes()),
        Some(timbre_edge_byteserve::date::MAX_IMF_SECS)
    );
}

#[test]
fn serve_asset_evaluates_conditionals_if_range_head_and_headers() {
    let ts = 1_700_000_000u64;
    let imf = format_http_date(UNIX_EPOCH + Duration::from_secs(ts));

    // If-None-Match weak match -> 304 carrying ETag and Last-Modified.
    let (asset, log) = StubAsset::new(b"0123456789".to_vec(), ts, &[0xde, 0xad]);
    let resp = serve_asset(
        &req(Method::Get, &[("if-none-match", r#""0000", W/"dead""#)]),
        Box::new(asset),
        &ServeOptions {
            client: Some("lantern".to_owned()),
            download_filename: None,
        },
    );
    assert_eq!(resp.status, 304);
    assert_eq!(resp.header("etag"), Some(b"\"dead\"".as_slice()));
    assert_eq!(resp.header("last-modified"), Some(imf.as_bytes()));
    assert_eq!(
        resp.header("cache-control"),
        Some(b"private, no-cache".as_slice())
    );
    assert_eq!(
        log.lock().unwrap().as_ref().unwrap().0,
        Outcome::NotModified
    );

    // If-None-Match `*` -> 304; trailing junk after quote does not match.
    let call = |method, headers: &[(&str, &str)]| {
        let (asset, log) = StubAsset::new(b"0123456789".to_vec(), ts, &[0xde, 0xad]);
        let resp = serve_asset(
            &req(method, headers),
            Box::new(asset),
            &ServeOptions::default(),
        );
        (resp, log)
    };
    assert_eq!(call(Method::Get, &[("if-none-match", "*")]).0.status, 304);
    assert_eq!(
        call(Method::Get, &[("if-none-match", r#""dead"junk"#)])
            .0
            .status,
        200
    );

    // Standalone If-Modified-Since (when If-None-Match is absent): 304 / 200 / invalid date.
    assert_eq!(
        call(Method::Get, &[("if-modified-since", &imf)]).0.status,
        304
    );
    let older = format_unix_secs(ts - 10);
    assert_eq!(
        call(Method::Get, &[("if-modified-since", &older)]).0.status,
        200
    );
    assert_eq!(
        call(Method::Get, &[("if-modified-since", "bogus-date")])
            .0
            .status,
        200
    );

    // Non-GET/HEAD method: matching If-None-Match answers 412; Range is ignored.
    assert_eq!(
        call(Method::Post, &[("if-none-match", r#""dead""#)])
            .0
            .status,
        412
    );
    assert_eq!(call(Method::Post, &[("range", "bytes=0-3")]).0.status, 200);

    // If-None-Match mismatch overrides a matching If-Modified-Since (RFC 9110).
    assert_eq!(
        call(
            Method::Get,
            &[("if-none-match", r#""beef""#), ("if-modified-since", &imf)]
        )
        .0
        .status,
        200
    );
}

#[test]
fn serve_asset_handles_if_range_416_and_head() {
    let ts = 1_700_000_000u64;
    let imf = format_http_date(UNIX_EPOCH + Duration::from_secs(ts));
    let call = |method, headers: &[(&str, &str)]| {
        let (asset, log) = StubAsset::new(b"0123456789".to_vec(), ts, &[0xde, 0xad]);
        let resp = serve_asset(
            &req(method, headers),
            Box::new(asset),
            &ServeOptions::default(),
        );
        (resp, log)
    };

    // Matching strong If-Range + valid Range -> 206.
    let (resp, log) = call(
        Method::Get,
        &[("if-range", r#""dead""#), ("range", "bytes=2-5")],
    );
    assert_eq!(resp.status, 206);
    assert_eq!(
        resp.header("content-range"),
        Some(b"bytes 2-5/10".as_slice())
    );
    assert_eq!(resp.header("content-length"), Some(b"4".as_slice()));
    assert_eq!(
        log.lock().unwrap().as_ref().unwrap().0,
        Outcome::Partial(ByteSpan::new(2, 5).unwrap())
    );

    // Strong If-Range ETag mismatch and date-form If-Range serve full 200.
    let (resp, log) = call(
        Method::Get,
        &[("if-range", r#""beef""#), ("range", "bytes=2-5")],
    );
    assert_eq!(resp.status, 200);
    assert_eq!(log.lock().unwrap().as_ref().unwrap().0, Outcome::Full);
    let (resp, log) = call(Method::Get, &[("if-range", &imf), ("range", "bytes=2-5")]);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.header("content-length"), Some(b"10".as_slice()));
    assert_eq!(log.lock().unwrap().as_ref().unwrap().0, Outcome::Full);

    // Unsatisfiable range -> 416 with bytes */size.
    let (resp, log) = call(Method::Get, &[("range", "bytes=50-60")]);
    assert_eq!(resp.status, 416);
    assert_eq!(resp.header("content-range"), Some(b"bytes */10".as_slice()));
    assert_eq!(
        log.lock().unwrap().as_ref().unwrap().0,
        Outcome::Unsatisfiable
    );

    // HEAD returns empty body with Content-Length and Outcome::HeadOnly.
    let (asset, log) = StubAsset::new(b"0123456789".to_vec(), ts, &[0xde, 0xad]);
    let resp = serve_asset(
        &req(Method::Head, &[]),
        Box::new(asset),
        &ServeOptions {
            client: None,
            download_filename: Some("01 - Track \"A\"\r\n.flac".to_owned()),
        },
    );
    assert_eq!(resp.status, 200);
    assert_eq!(resp.header("content-length"), Some(b"10".as_slice()));
    assert!(matches!(resp.body, Body::Empty));
    assert_eq!(log.lock().unwrap().as_ref().unwrap().0, Outcome::HeadOnly);
    let disp = std::str::from_utf8(resp.header("content-disposition").unwrap()).unwrap();
    assert!(!disp.contains('\r') && !disp.contains('\n'));
    assert!(disp.starts_with("attachment; filename=\"01 - Track A.flac\"; filename*=UTF-8''"));
}

#[test]
fn disposition_and_transcoded_headers_protect_wire() {
    let disp = format_attachment("01 Песня/bad\"name\r\n.mp3");
    assert!(!disp.contains('\r') && !disp.contains('\n') && !disp.contains('/'));
    assert!(disp.contains("filename*=UTF-8''01%20%D0%9F%D0%B5%D1%81%D0%BD%D1%8Fbadname.mp3"));
    // Bidi RLO controls and dot-only paths are stripped/replaced.
    let bidi = format_attachment("track\u{202E}calf.exe");
    assert!(!bidi.contains("%E2%80%AE"), "RLO must be stripped: {bidi}");
    assert_eq!(
        format_attachment("/../"),
        "attachment; filename=\"audio\"; filename*=UTF-8''audio"
    );
    assert_eq!(
        format_attachment(".."),
        "attachment; filename=\"audio\"; filename*=UTF-8''audio"
    );

    let resp = serve_transcoded(
        Transcoded {
            mime: "audio/ogg",
            content_length: Some(1234),
            actual_start: Duration::from_millis(12_345),
            body: None,
        },
        true,
    );
    assert_eq!(resp.status, 200);
    assert_eq!(resp.header("accept-ranges"), Some(b"none".as_slice()));
    assert_eq!(resp.header("cache-control"), Some(b"no-store".as_slice()));
    assert_eq!(
        resp.header("x-content-type-options"),
        Some(b"nosniff".as_slice())
    );
    assert_eq!(resp.header("content-length"), Some(b"1234".as_slice()));
    assert_eq!(resp.header("x-timbre-start-ms"), Some(b"12345".as_slice()));
    assert!(resp.header("etag").is_none());
}
