#![expect(
    clippy::unwrap_used,
    reason = "test harness failures must fail the test"
)]

use super::Fixture;
use super::lyrics_providers::FakeLyricsProviders;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use timbre_edge_config::Config;
use timbre_edge_lyrics::ResolverConfig;
use timbre_edge_sqlite::SharedDatabase;
use timbre_kernel::providers::{ProviderDiscovery, Providers};
use timbre_kernel::{Ctx, LogFilter, Logger, Registry, Resources, ThreadRuntime};
use timbre_library::LyricsResolverOverride;

/// Synchronous loopback HTTP stub driving LRCLIB and `NetEase` endpoints.
pub(crate) struct StubLyricsHttp {
    pub(crate) port: u16,
    pub(crate) hits: Arc<AtomicUsize>,
    pub(crate) transient_503: Arc<AtomicBool>,
    pub(crate) delay_ms: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}

impl StubLyricsHttp {
    pub(crate) fn start(track_dur_secs: f64) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let transient_503 = Arc::new(AtomicBool::new(false));
        let delay_ms = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let hits_bg = Arc::clone(&hits);
        let transient_bg = Arc::clone(&transient_503);
        let delay_bg = Arc::clone(&delay_ms);
        let stop_bg = Arc::clone(&stop);

        std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0_u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        if n == 0 {
                            continue;
                        }
                        let req = String::from_utf8_lossy(buf.get(..n).unwrap_or_default());
                        let target = req
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/");
                        hits_bg.fetch_add(1, Ordering::SeqCst);
                        let delay = delay_bg.load(Ordering::SeqCst);
                        if delay > 0 {
                            std::thread::sleep(Duration::from_millis(
                                u64::try_from(delay).unwrap_or(0),
                            ));
                        }
                        let (status, body) =
                            route_stub(target, track_dur_secs, transient_bg.load(Ordering::SeqCst));
                        let head = format!(
                            "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(body.as_bytes());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            port,
            hits,
            transient_503,
            delay_ms,
            stop,
        }
    }
}

impl Drop for StubLyricsHttp {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn route_stub(target: &str, dur_secs: f64, transient_503: bool) -> (u16, String) {
    if target.contains("Flaky") {
        if transient_503 {
            return (503, "{}".to_owned());
        }
        if target.starts_with("/lrclib/api/get") {
            return (
                200,
                format!(
                    r#"{{"trackName":"Flaky Song","artistName":"Retry Band","duration":{dur_secs},"syncedLyrics":"[00:00.10]Recovered line 1\n[00:00.40]Recovered line 2\n[00:00.70]Recovered line 3\n"}}"#
                ),
            );
        }
    }
    if target.contains("Upgrade") && target.starts_with("/lrclib/api/get") {
        return (
            200,
            format!(
                r#"{{"trackName":"Upgrade Me","artistName":"Sync Artist","duration":{dur_secs},"plainLyrics":"Plain 1\nPlain 2\nPlain 3\n","syncedLyrics":"[00:00.10]Synced line 1\n[00:00.40]Synced line 2\n[00:00.70]Synced line 3\n"}}"#
            ),
        );
    }
    if target.contains("Flight") && target.starts_with("/lrclib/api/get") {
        return (
            200,
            format!(
                r#"{{"trackName":"Flight Song","artistName":"Parallel Band","duration":{dur_secs},"syncedLyrics":"[00:00.10]Flight 1\n[00:00.40]Flight 2\n[00:00.70]Flight 3\n"}}"#
            ),
        );
    }
    if target.starts_with("/lrclib/api/search") {
        return (200, "[]".to_owned());
    }
    if target.starts_with("/netease/api/search/get/web") {
        return (200, r#"{"code":200,"result":{"songs":[]}}"#.to_owned());
    }
    (404, "{}".to_owned())
}

pub(crate) fn build_ctx(
    fixture: &Fixture,
    http_port: u16,
    providers: Option<Arc<FakeLyricsProviders>>,
) -> Ctx {
    let cfg_path = fixture.data("lyrics-enrich.toml");
    std::fs::write(
        &cfg_path,
        format!(
            "[library]\nroots = ['{}']\nscan_workers = 2\nwatch = false\nscan_on_start = false\nenrich_lyrics = true\nenrich_lyrics_netease = true\nenrich_lyrics_negative_ttl_secs = 3600\n",
            fixture.path("").display()
        ),
    )
    .unwrap();
    let cfg = Config::load(Some(&cfg_path)).unwrap();
    let resources = Resources::new()
        .with(Arc::new(cfg))
        .unwrap()
        .with(Arc::new(SharedDatabase::new(
            fixture.data("timbre.db"),
            |_, path| {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                Ok(())
            },
        )))
        .unwrap()
        .with(Arc::new(LyricsResolverOverride(ResolverConfig::loopback(
            http_port,
        ))))
        .unwrap();

    let mut reg = Registry::new()
        .module("library", timbre_library::register)
        .unwrap();
    if let Some(p) = providers {
        reg.provide::<dyn Providers>(p.clone()).unwrap();
        reg.provide::<dyn ProviderDiscovery>(p).unwrap();
    }
    let kernel = reg.finish_with_resources(
        Logger::stdout(LogFilter::default()),
        Arc::new(ThreadRuntime::new()),
        resources,
    );
    kernel.check_config().unwrap();
    Ctx::root(&kernel).for_cli()
}
