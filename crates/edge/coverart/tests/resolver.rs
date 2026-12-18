//! Loopback integration tests for `timbre-edge-coverart` covering the full
//! iTunes -> Deezer -> MusicBrainz/CAA fallback chain, URL/MIME/dimension
//! validation, Deezer placeholder filtering, 429 cooldown, and MBID fast-path.

#![expect(
    clippy::unwrap_used,
    reason = "loopback mock server setup failures must abort the test"
)]

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::{ColorType, ExtendedColorType, ImageEncoder, Rgb, RgbImage};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use timbre_edge_coverart::{
    CoverArtResolver, CoverQuery, CoverSource, RateLimitConfig, ResolveOutcome, ResolverConfig,
};
use timbre_kernel::{Ctx, LogFilter, Logger, Registry, ThreadRuntime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Clone)]
struct MockResp {
    status: u16,
    content_type: &'static str,
    location: Option<String>,
    body: Vec<u8>,
}

impl MockResp {
    fn json(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            content_type: "application/json",
            location: None,
            body: body.into().into_bytes(),
        }
    }
    fn bytes(status: u16, content_type: &'static str, body: Vec<u8>) -> Self {
        Self {
            status,
            content_type,
            location: None,
            body,
        }
    }
    fn redirect(status: u16, location: String) -> Self {
        Self {
            status,
            content_type: "text/plain",
            location: Some(location),
            body: Vec::new(),
        }
    }
}

struct MockServer {
    port: u16,
    hits: Arc<Mutex<HashMap<String, usize>>>,
    total_hits: Arc<AtomicUsize>,
}

impl MockServer {
    async fn start<F>(handler: F) -> Self
    where
        F: Fn(&str) -> MockResp + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(Mutex::new(HashMap::new()));
        let total_hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        let total_bg = Arc::clone(&total_hits);
        let handler = Arc::new(handler);

        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let hits_c = Arc::clone(&hits_bg);
                let total_c = Arc::clone(&total_bg);
                let handler_c = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 8192];
                    let Ok(n) = socket.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let text = String::from_utf8_lossy(buf.get(..n).unwrap_or_default());
                    let target = text
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_owned();
                    let path_only = target.split('?').next().unwrap_or(&target).to_owned();
                    total_c.fetch_add(1, Ordering::SeqCst);
                    *hits_c.lock().unwrap().entry(path_only).or_insert(0) += 1;

                    let resp = handler_c(&target);
                    let reason = match resp.status {
                        200 => "OK",
                        307 => "Temporary Redirect",
                        404 => "Not Found",
                        429 => "Too Many Requests",
                        _ => "Error",
                    };
                    let mut head = format!(
                        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        resp.status,
                        resp.content_type,
                        resp.body.len()
                    );
                    if let Some(loc) = resp.location {
                        let _ = write!(head, "Location: {loc}\r\n");
                    }
                    head.push_str("\r\n");
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&resp.body).await;
                });
            }
        });

        Self {
            port,
            hits,
            total_hits,
        }
    }

    fn path_hits(&self, path: &str) -> usize {
        self.hits.lock().unwrap().get(path).copied().unwrap_or(0)
    }
}

fn test_ctx() -> Ctx {
    let kernel = Registry::new().finish(
        Logger::stdout(LogFilter::default()),
        Arc::new(ThreadRuntime::new()),
    );
    Ctx::root(&kernel)
}

fn make_jpeg(width: u32, height: u32, seed: u8) -> Vec<u8> {
    let img = RgbImage::from_fn(width, height, |px, py| {
        let red = u8::try_from((px.wrapping_mul(3) + u32::from(seed)) % 256).unwrap_or(0);
        let green = u8::try_from((py.wrapping_mul(5) + u32::from(seed)) % 256).unwrap_or(0);
        let blue = u8::try_from((px ^ py) % 256).unwrap_or(0);
        Rgb([red, green, blue])
    });
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, 85)
        .encode(img.as_raw(), width, height, ExtendedColorType::Rgb8)
        .unwrap();
    out
}

fn make_png(w: u32, h: u32) -> Vec<u8> {
    let img = RgbImage::from_fn(w, h, |x, y| {
        Rgb([
            u8::try_from(x % 256).unwrap_or(0),
            u8::try_from(y % 256).unwrap_or(0),
            128,
        ])
    });
    let mut out = Vec::new();
    PngEncoder::new(&mut out)
        .write_image(img.as_raw(), w, h, ColorType::Rgb8.into())
        .unwrap();
    out
}

fn make_query(artist: &str, album: Option<&str>, title: Option<&str>) -> CoverQuery {
    CoverQuery {
        artist: artist.to_owned(),
        album: album.map(str::to_owned),
        title: title.map(str::to_owned),
        mb_release_id: None,
        mb_release_group_id: None,
    }
}

#[tokio::test]
async fn itunes_upgrades_to_600x600_and_validates_jpeg() {
    // Bind first so response JSON embeds the real loopback port.
    let port_slot = Arc::new(AtomicUsize::new(0));
    let port_for_handler = Arc::clone(&port_slot);
    let jpg = make_jpeg(600, 600, 11);
    let server = MockServer::start(move |target| {
        let port = port_for_handler.load(Ordering::SeqCst);
        if target.starts_with("/itunes/search") {
            let body = format!(
                r#"{{"results":[{{"artistName":"Angus & Julia Stone","collectionName":"A Book Like This","artworkUrl100":"http://127.0.0.1:{port}/art/100x100bb.jpg"}}]}}"#
            );
            return MockResp::json(200, body);
        }
        if target == "/art/600x600bb.jpg" {
            return MockResp::bytes(200, "image/jpeg", jpg.clone());
        }
        MockResp::json(404, "{}")
    })
    .await;
    port_slot.store(usize::from(server.port), Ordering::SeqCst);

    let resolver = CoverArtResolver::new(ResolverConfig::loopback(server.port)).unwrap();
    let ctx = test_ctx();
    let query = make_query(
        "Angus & Julia Stone",
        Some("A Book Like This"),
        Some("Mango Tree"),
    );

    let ResolveOutcome::Found(cover) = resolver.resolve(&ctx, &query).await else {
        panic!("expected iTunes match");
    };
    assert_eq!(cover.source, CoverSource::Itunes);
    assert_eq!((cover.image.width, cover.image.height), (600, 600));
    assert_eq!(server.path_hits("/art/600x600bb.jpg"), 1);
    assert_eq!(server.path_hits("/art/100x100bb.jpg"), 0);
}

#[tokio::test]
async fn falls_back_from_itunes_to_deezer_and_skips_empty_placeholder() {
    let port_slot = Arc::new(AtomicUsize::new(0));
    let port_for_handler = Arc::clone(&port_slot);
    let jpg = make_jpeg(800, 800, 33);
    let server = MockServer::start(move |target| {
        let port = port_for_handler.load(Ordering::SeqCst);
        if target.starts_with("/itunes/search") {
            return MockResp::json(200, r#"{"results":[]}"#);
        }
        if target.starts_with("/deezer/search/album") {
            let body = format!(
                r#"{{"data":[
                    {{"title":"Honeymoon","artist":{{"name":"Beach Bunny"}},"cover_xl":"http://127.0.0.1:{port}/images/cover/d41d8cd98f00b204e9800998ecf8427e/1000x1000.jpg"}},
                    {{"title":"Honeymoon","artist":{{"name":"Beach Bunny"}},"cover_xl":"http://127.0.0.1:{port}/dz/real-1000.jpg"}}
                ]}}"#
            );
            return MockResp::json(200, body);
        }
        if target == "/dz/real-1000.jpg" {
            return MockResp::bytes(200, "image/jpeg", jpg.clone());
        }
        MockResp::json(404, "{}")
    })
    .await;
    port_slot.store(usize::from(server.port), Ordering::SeqCst);

    let resolver = CoverArtResolver::new(ResolverConfig::loopback(server.port)).unwrap();
    let ctx = test_ctx();
    let query = make_query("Beach Bunny", Some("Honeymoon"), Some("Promises"));

    let ResolveOutcome::Found(cover) = resolver.resolve(&ctx, &query).await else {
        panic!("expected Deezer match");
    };
    assert_eq!(cover.source, CoverSource::Deezer);
    assert_eq!((cover.image.width, cover.image.height), (800, 800));
    assert_eq!(server.path_hits("/dz/real-1000.jpg"), 1);
}

#[tokio::test]
async fn itunes_429_falls_back_to_musicbrainz_and_cover_art_archive_redirect() {
    let port_slot = Arc::new(AtomicUsize::new(0));
    let port_for_handler = Arc::clone(&port_slot);
    let png = make_png(700, 700);
    let rgid = "11111111-2222-3333-4444-555555555555";
    let server = MockServer::start(move |target| {
        let port = port_for_handler.load(Ordering::SeqCst);
        if target.starts_with("/itunes/search") {
            return MockResp::json(429, "{}");
        }
        if target.starts_with("/deezer/search/") {
            return MockResp::json(200, r#"{"data":[]}"#);
        }
        if target.starts_with("/mb/ws/2/release-group/") {
            let body = format!(
                r#"{{"release-groups":[{{"id":"{rgid}","title":"Amber","artist-credit":[{{"name":"Autechre"}}]}}]}}"#
            );
            return MockResp::json(200, body);
        }
        if target == format!("/caa/release-group/{rgid}/front-1200") {
            return MockResp::redirect(307, format!("http://127.0.0.1:{port}/archive/amber.png"));
        }
        if target == "/archive/amber.png" {
            return MockResp::bytes(200, "image/png", png.clone());
        }
        MockResp::json(404, "{}")
    })
    .await;
    port_slot.store(usize::from(server.port), Ordering::SeqCst);

    let mut cfg = ResolverConfig::loopback(server.port);
    cfg.itunes_rate = RateLimitConfig {
        burst: 2,
        interval: Duration::from_millis(1),
        cooldown: Duration::from_secs(60),
    };
    let resolver = CoverArtResolver::new(cfg).unwrap();
    let ctx = test_ctx();
    let query = make_query("Autechre", Some("Amber"), Some("Foil"));

    let ResolveOutcome::Found(cover) = resolver.resolve(&ctx, &query).await else {
        panic!("expected MusicBrainz/CAA match");
    };
    assert_eq!(cover.source, CoverSource::MusicBrainz);
    assert_eq!((cover.image.width, cover.image.height), (700, 700));
    // Second call skips iTunes immediately due to active 429 cooldown.
    let before_itunes = server.path_hits("/itunes/search");
    let _ = resolver.resolve(&ctx, &query).await;
    assert_eq!(server.path_hits("/itunes/search"), before_itunes);
}

#[tokio::test]
async fn direct_mbid_hits_cover_art_archive_without_musicbrainz_search() {
    let mbid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let jpg = make_jpeg(640, 640, 99);
    let server = MockServer::start(move |target| {
        if target.starts_with("/itunes/") || target.starts_with("/deezer/") {
            return MockResp::json(200, r#"{"results":[],"data":[]}"#);
        }
        if target == format!("/caa/release/{mbid}/front-1200") {
            return MockResp::bytes(200, "image/jpeg", jpg.clone());
        }
        MockResp::json(404, "{}")
    })
    .await;

    let resolver = CoverArtResolver::new(ResolverConfig::loopback(server.port)).unwrap();
    let ctx = test_ctx();
    let mut query = make_query("Unknown Indie", Some("Rare Tape"), None);
    query.mb_release_id = Some(mbid.to_owned());

    let ResolveOutcome::Found(cover) = resolver.resolve(&ctx, &query).await else {
        panic!("expected direct CAA hit");
    };
    assert_eq!(cover.source, CoverSource::MusicBrainz);
    assert_eq!(server.path_hits("/mb/ws/2/release-group/"), 0);
}

#[tokio::test]
async fn rejects_html_undersized_and_extreme_banner_images() {
    let port_slot = Arc::new(AtomicUsize::new(0));
    let port_for_handler = Arc::clone(&port_slot);
    let tiny = make_png(64, 64);
    let banner = make_jpeg(1200, 200, 5);
    let server = MockServer::start(move |target| {
        let port = port_for_handler.load(Ordering::SeqCst);
        if target.starts_with("/itunes/search") {
            return MockResp::json(
                200,
                format!(
                    r#"{{"results":[{{"artistName":"Test Artist","collectionName":"Bad Media","artworkUrl100":"http://127.0.0.1:{port}/bad/html.jpg"}}]}}"#
                ),
            );
        }
        if target.starts_with("/deezer/search/album") {
            return MockResp::json(
                200,
                format!(
                    r#"{{"data":[{{"title":"Bad Media","artist":{{"name":"Test Artist"}},"cover_xl":"http://127.0.0.1:{port}/bad/tiny.png"}}]}}"#
                ),
            );
        }
        if target.starts_with("/deezer/search/track") {
            return MockResp::json(
                200,
                format!(
                    r#"{{"data":[{{"title":"Song","artist":{{"name":"Test Artist"}},"album":{{"title":"Bad Media","cover_xl":"http://127.0.0.1:{port}/bad/banner.jpg"}}}}]}}"#
                ),
            );
        }
        match target {
            "/bad/html.jpg" => MockResp::bytes(200, "text/html", b"<html>not an image</html>".to_vec()),
            "/bad/tiny.png" => MockResp::bytes(200, "image/png", tiny.clone()),
            "/bad/banner.jpg" => MockResp::bytes(200, "image/jpeg", banner.clone()),
            _ => MockResp::json(200, r#"{"release-groups":[],"recordings":[]}"#),
        }
    })
    .await;
    port_slot.store(usize::from(server.port), Ordering::SeqCst);

    let resolver = CoverArtResolver::new(ResolverConfig::loopback(server.port)).unwrap();
    let ctx = test_ctx();
    let query = make_query("Test Artist", Some("Bad Media"), Some("Song"));

    assert!(matches!(
        resolver.resolve(&ctx, &query).await,
        ResolveOutcome::NotFound
    ));
    assert!(server.total_hits.load(Ordering::SeqCst) >= 3);
}
