//! Loopback integration tests for `timbre-edge-lyrics` covering LRCLIB
//! `/api/get` + `/api/search`, synced-over-plain priority, strict +/-2.5s
//! duration matching, `NetEase` Cloud Music fallback with Chinese metadata
//! cleaning, LRC validation, and 429/5xx transient classification.

#![expect(
    clippy::unwrap_used,
    reason = "loopback mock server setup failures must abort the test"
)]

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use timbre_edge_lyrics::{
    LyricsQuery, LyricsResolver, LyricsSource, RateLimitConfig, ResolveOutcome, ResolverConfig,
};
use timbre_kernel::{Ctx, LogFilter, Logger, Registry, ThreadRuntime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Clone)]
struct MockResp {
    status: u16,
    body: String,
    retry_after: Option<u64>,
}

impl MockResp {
    fn json(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            body: body.into(),
            retry_after: None,
        }
    }

    fn rate_limited(retry_after: u64) -> Self {
        Self {
            status: 429,
            body: "{}".to_owned(),
            retry_after: Some(retry_after),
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
                        404 => "Not Found",
                        429 => "Too Many Requests",
                        503 => "Service Unavailable",
                        _ => "Error",
                    };
                    let mut head = format!(
                        "HTTP/1.1 {} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                        resp.status,
                        resp.body.len()
                    );
                    if let Some(secs) = resp.retry_after {
                        let _ = write!(head, "Retry-After: {secs}\r\n");
                    }
                    head.push_str("\r\n");
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(resp.body.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });

        Self {
            port,
            hits,
            total_hits,
        }
    }

    fn hits_for(&self, path: &str) -> usize {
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

#[tokio::test]
async fn lrclib_prefers_synced_from_search_over_plain_from_get_and_enforces_duration() {
    let server = MockServer::start(|target| {
        if target.starts_with("/lrclib/api/get") {
            return MockResp::json(
                200,
                r#"{"trackName":"Instant Crush","artistName":"Daft Punk","albumName":"Random Access Memories","duration":338.0,"plainLyrics":"Line one\nLine two\nLine three\n","syncedLyrics":null}"#,
            );
        }
        if target.starts_with("/lrclib/api/search") {
            return MockResp::json(
                200,
                r#"[
                  {"trackName":"Instant Crush","artistName":"Daft Punk","albumName":"Extended","duration":410.0,"syncedLyrics":"[00:10.00]Wrong extended\n[00:20.00]Still wrong\n[00:30.00]Too long\n"},
                  {"trackName":"Instant Crush","artistName":"Daft Punk","albumName":"Random Access Memories","duration":337.0,"plainLyrics":"Plain only\nLine two\nLine three\n","syncedLyrics":null},
                  {"trackName":"Instant Crush","artistName":"Daft Punk","albumName":"Random Access Memories","duration":339.0,"syncedLyrics":"[00:26.31]First synced\n[00:30.70][01:30.70]Repeated chorus\n[00:35.00]Third synced\n"}
                ]"#,
            );
        }
        MockResp::json(404, "{}")
    })
    .await;

    let resolver = LyricsResolver::new(ResolverConfig::loopback(server.port)).unwrap();
    let outcome = resolver
        .resolve(
            &test_ctx(),
            &LyricsQuery {
                artist: "Daft Punk".to_owned(),
                title: "Instant Crush".to_owned(),
                album: Some("Random Access Memories".to_owned()),
                duration_ms: Some(338_000),
            },
        )
        .await;

    let ResolveOutcome::Found { resolved, .. } = outcome else {
        panic!("expected synced lrclib match, got {outcome:?}");
    };
    assert_eq!(resolved.source, LyricsSource::Lrclib);
    assert!(resolved.lyrics.synced);
    assert_eq!(resolved.lyrics.lines.len(), 4);
    assert_eq!(
        resolved.lyrics.lines[0].start,
        Some(Duration::from_millis(26_310))
    );
    assert_eq!(&*resolved.lyrics.lines[1].text, "Repeated chorus");
    assert_eq!(
        resolved.lyrics.lines[3].start,
        Some(Duration::from_millis(90_700))
    );
    assert_eq!(
        server.hits_for("/netease/api/search/get/web"),
        0,
        "NetEase must not be queried once LRCLIB returns synced lyrics"
    );
}

#[tokio::test]
async fn netease_upgrades_plain_lrclib_to_synced_and_strips_chinese_credits() {
    let server = MockServer::start(|target| {
        if target.starts_with("/lrclib/api/get") {
            return MockResp::json(404, "{}");
        }
        if target.starts_with("/lrclib/api/search") {
            return MockResp::json(
                200,
                r#"[{"trackName":"Plastic Love","artistName":"Mariya Takeuchi","albumName":"Variety","duration":291.0,"plainLyrics":"Line one\nLine two\nLine three\n","syncedLyrics":null}]"#,
            );
        }
        if target.starts_with("/netease/api/search/get/web") {
            return MockResp::json(
                200,
                r#"{"code":200,"result":{"songs":[
                  {"id":101,"name":"Plastic Love","artists":[{"name":"竹内まりや"}],"album":{"name":"VARIETY"},"duration":477000},
                  {"id":202,"name":"Plastic Love","artists":[{"name":"竹内まりや","alias":["Mariya Takeuchi"]}],"album":{"name":"VARIETY"},"duration":291500}
                ]}}"#,
            );
        }
        if target.starts_with("/netease/api/song/lyric?id=202") {
            return MockResp::json(
                200,
                r#"{"code":200,"lrc":{"lyric":"{\"t\":0,\"c\":[{\"tx\":\"作词: 竹内まりや\"}]}\n[00:00.00] 作词 : 竹内まりや\n[00:01.00] 作曲 : 竹内まりや\n[00:15.20] 突然のキスや 熱いまなざしで\n[00:21.40] 恋のプログラムを 狂わせないでね\n[00:27.80] 出逢いと別れ 上手に打ち込んで\n"}}"#,
            );
        }
        MockResp::json(404, "{}")
    })
    .await;

    let resolver = LyricsResolver::new(ResolverConfig::loopback(server.port)).unwrap();
    let outcome = resolver
        .resolve(
            &test_ctx(),
            &LyricsQuery {
                artist: "Mariya Takeuchi".to_owned(),
                title: "Plastic Love".to_owned(),
                album: Some("Variety".to_owned()),
                duration_ms: Some(291_000),
            },
        )
        .await;

    let ResolveOutcome::Found { resolved, .. } = outcome else {
        panic!("expected netease synced upgrade, got {outcome:?}");
    };
    assert_eq!(resolved.source, LyricsSource::Netease);
    assert!(resolved.lyrics.synced);
    assert_eq!(resolved.lyrics.lines.len(), 3);
    assert_eq!(
        &*resolved.lyrics.lines[0].text,
        "突然のキスや 熱いまなざしで"
    );
    assert_eq!(
        resolved.lyrics.lines[0].start,
        Some(Duration::from_millis(15_200))
    );
}

#[tokio::test]
async fn rejects_garbage_lrc_and_reports_transient_on_5xx_or_429() {
    let server = MockServer::start(|target| {
        if target.contains("Ghost") {
            return MockResp::json(503, "{}");
        }
        if target.contains("Throttle") {
            return MockResp::rate_limited(2);
        }
        if target.starts_with("/lrclib/api/get") {
            return MockResp::json(
                200,
                r#"{"trackName":"Short Song","artistName":"Artist","duration":120.0,"syncedLyrics":"[00:10.00]One\n[00:20.00]Two\n[03:10.00]Way past end\n"}"#,
            );
        }
        if target.starts_with("/lrclib/api/search") {
            return MockResp::json(200, "[]");
        }
        if target.starts_with("/netease/api/search/get/web") {
            return MockResp::json(200, r#"{"code":200,"result":{"songs":[]}}"#);
        }
        MockResp::json(404, "{}")
    })
    .await;

    let mut cfg = ResolverConfig::loopback(server.port);
    cfg.lrclib_rate = RateLimitConfig {
        burst: 10,
        interval: Duration::ZERO,
        cooldown: Duration::from_secs(30),
    };
    let resolver = LyricsResolver::new(cfg).unwrap();
    let ctx = test_ctx();

    // Invalid/out-of-duration LRC is rejected -> clean NotFound.
    let invalid = resolver
        .resolve(
            &ctx,
            &LyricsQuery {
                artist: "Artist".to_owned(),
                title: "Short Song".to_owned(),
                album: None,
                duration_ms: Some(120_000),
            },
        )
        .await;
    assert_eq!(invalid, ResolveOutcome::NotFound);

    // 503 yields TransientFailure (never negative-cacheable).
    let transient = resolver
        .resolve(
            &ctx,
            &LyricsQuery {
                artist: "Ghost".to_owned(),
                title: "Song".to_owned(),
                album: None,
                duration_ms: Some(180_000),
            },
        )
        .await;
    assert_eq!(transient, ResolveOutcome::TransientFailure);

    // 429 arms cooldown and fails fast on subsequent request without extra hits.
    let before = server.total_hits.load(Ordering::SeqCst);
    let throttled = resolver
        .resolve(
            &ctx,
            &LyricsQuery {
                artist: "Throttle".to_owned(),
                title: "Song".to_owned(),
                album: None,
                duration_ms: Some(180_000),
            },
        )
        .await;
    assert_eq!(throttled, ResolveOutcome::TransientFailure);
    let after_first = server.total_hits.load(Ordering::SeqCst);
    assert!(after_first > before);

    let lrclib_hits_after_429 = server.hits_for("/lrclib/api/get");
    let second = resolver
        .resolve(
            &ctx,
            &LyricsQuery {
                artist: "Throttle".to_owned(),
                title: "Song".to_owned(),
                album: None,
                duration_ms: Some(180_000),
            },
        )
        .await;
    assert_eq!(second, ResolveOutcome::TransientFailure);
    // LRCLIB was cooling down so it made zero additional hits.
    assert_eq!(server.hits_for("/lrclib/api/get"), lrclib_hits_after_429);
}
