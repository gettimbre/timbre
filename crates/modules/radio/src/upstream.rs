//! The shared upstream task of one live station: resolve playlists, connect
//! through `edge/fetch`, strip ICY metadata, broadcast audio, reconnect with
//! backoff after a break, and stop once the last listener has left.

use crate::failures::RadioFailure;
use crate::hub::Hub;
use crate::icy::{IcyDemux, parse_metaint, stream_title};
use crate::live::Live;
use crate::log_events;
use crate::playlist::{self, MAX_PLAYLIST_BYTES, Parsed};
use std::future::{Future, poll_fn};
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;
use timbre_edge_fetch::{FetchRequest, Fetcher};
use timbre_kernel::http::Chunks;
use timbre_kernel::{BoxFuture, Ctx, Failure as _, log};

/// Playlists may point at playlists; this many hops are followed.
const MAX_PLAYLIST_DEPTH: usize = 3;
/// Consecutive failed attempts after which a station that was live gives up.
const MAX_RECONNECTS: u32 = 5;
const BACKOFF_BASE: Duration = Duration::from_millis(500);
const BACKOFF_MAX: Duration = Duration::from_secs(30);

type Body = Pin<Box<dyn Chunks + Send + Sync>>;

struct Upstream {
    content_type: String,
    metaint: usize,
    body: Body,
}

enum Race<T> {
    Done(T),
    Stopped,
}

/// Run `work` until it finishes, the station is asked to stop, or the server
/// shuts down (which also asks the station to stop).
async fn race<T>(
    live: &Live,
    shutdown: &mut BoxFuture<()>,
    work: impl Future<Output = T>,
) -> Race<T> {
    let mut work = pin!(work);
    poll_fn(|cx| {
        if live.poll_stop(cx.waker()) {
            return Poll::Ready(Race::Stopped);
        }
        if shutdown.as_mut().poll(cx).is_ready() {
            live.request_stop();
            return Poll::Ready(Race::Stopped);
        }
        work.as_mut().poll(cx).map(Race::Done)
    })
    .await
}

/// Sleep asynchronously until `delay` elapses or the station is stopped;
/// `true` when the full delay elapsed.
async fn pause(ctx: &Ctx, live: &Arc<Live>, delay: Duration) -> bool {
    let waiter = live.register_stop();
    let mut sleep = pin!(ctx.sleep(delay));
    poll_fn(|cx| {
        if waiter.poll_stop(cx.waker()) {
            return Poll::Ready(false);
        }
        sleep.as_mut().poll(cx).map(|()| true)
    })
    .await
}

/// Wait before the next attempt; `false` when the station or the server stops
/// first.
async fn wait_to_reconnect(
    ctx: &Ctx,
    live: &Live,
    shutdown: &mut BoxFuture<()>,
    delay: Duration,
) -> bool {
    matches!(race(live, shutdown, ctx.sleep(delay)).await, Race::Done(()))
}

/// Stop `live` after the configured linger unless a listener came back.
pub(crate) fn schedule_linger(ctx: &Ctx, hub: &Arc<Hub>, live: &Arc<Live>, leaves: u64) {
    let hub = Arc::clone(hub);
    let live = Arc::clone(live);
    let task_ctx = ctx.clone();
    ctx.spawn(Box::pin(async move {
        let linger = hub.linger();
        if !linger.is_zero() && !pause(&task_ctx, &live, linger).await {
            return;
        }
        hub.retire_if_idle(&live, leaves);
    }));
}

fn backoff(attempt: u32) -> Duration {
    let factor = 1_u32 << attempt.min(8);
    BACKOFF_BASE.saturating_mul(factor).min(BACKOFF_MAX)
}

/// Counters one upstream task keeps across reconnects.
struct Session {
    shutdown: BoxFuture<()>,
    failures: u32,
    bytes: u64,
    buffer: usize,
}

enum Relayed {
    /// The upstream ended or broke; reconnect.
    Broken,
    /// The station was asked to stop.
    Stopped,
}

/// Relay one connected upstream to the listeners until it ends or the
/// station stops.
async fn relay(ctx: &Ctx, live: &Live, session: &mut Session, mut upstream: Upstream) -> Relayed {
    let station = live.station.as_str();
    let mut demux = IcyDemux::new(upstream.metaint);
    let mut audio = Vec::new();
    let mut blocks = Vec::new();
    loop {
        let body = &mut upstream.body;
        let next = poll_fn(|cx| body.as_mut().poll_chunk(cx));
        let chunk = match race(live, &mut session.shutdown, next).await {
            Race::Stopped => return Relayed::Stopped,
            Race::Done(Some(Ok(chunk))) => chunk,
            Race::Done(Some(Err(err))) => {
                log!(
                    ctx,
                    warn,
                    log_events::UPSTREAM_FAILED,
                    station = station,
                    code = err.code().as_str(),
                    cause = err.code().as_str(),
                    attempt = session.failures + 1
                );
                return Relayed::Broken;
            }
            Race::Done(None) => return Relayed::Broken,
        };
        session.failures = 0;
        audio.clear();
        blocks.clear();
        demux.feed(&chunk, &mut audio, &mut blocks);
        let sent = u64::try_from(audio.len()).unwrap_or(u64::MAX);
        session.bytes = session.bytes.saturating_add(sent);
        for block in &blocks {
            if let Some(title) = stream_title(block)
                && live.set_title(title.clone())
            {
                log!(
                    ctx,
                    debug,
                    log_events::TITLE_CHANGED,
                    station = station,
                    title = title.as_str()
                );
            }
        }
        live.broadcast(&audio, session.buffer);
    }
}

/// The station's upstream task; runs until the station stops or fails.
pub(crate) async fn run(ctx: Ctx, hub: Arc<Hub>, live: Arc<Live>, fetcher: Fetcher) {
    let station = live.station.clone();
    log!(
        ctx,
        info,
        log_events::UPSTREAM_STARTED,
        station = station.as_str()
    );
    let mut session = Session {
        shutdown: ctx.shutdown(),
        failures: 0,
        bytes: 0,
        buffer: hub.buffer_bytes(),
    };
    let mut was_live = false;
    let mut failure = None;
    let reason = loop {
        let opening = open(&ctx, &fetcher, &live.url);
        let opened = match race(&live, &mut session.shutdown, opening).await {
            Race::Stopped => break "stopped",
            Race::Done(opened) => opened,
        };
        match opened {
            Err(err) => {
                log!(
                    ctx,
                    warn,
                    log_events::UPSTREAM_FAILED,
                    station = station.as_str(),
                    code = err.code().as_str(),
                    cause = cause(&err),
                    attempt = session.failures + 1
                );
                if !was_live {
                    failure = Some(err);
                    break "failed";
                }
            }
            Ok(upstream) => {
                if !was_live {
                    live.set_live(&upstream.content_type);
                    was_live = true;
                }
                log!(
                    ctx,
                    info,
                    log_events::UPSTREAM_CONNECTED,
                    station = station.as_str(),
                    content_type = upstream.content_type.as_str(),
                    metaint = upstream.metaint
                );
                if let Relayed::Stopped = relay(&ctx, &live, &mut session, upstream).await {
                    break "stopped";
                }
            }
        }
        session.failures += 1;
        if session.failures > MAX_RECONNECTS {
            break "failed";
        }
        if live.listener_count() == 0 {
            break "idle";
        }
        let delay = backoff(session.failures - 1);
        log!(
            ctx,
            warn,
            log_events::UPSTREAM_RECONNECTING,
            station = station.as_str(),
            attempt = session.failures,
            delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX)
        );
        if !wait_to_reconnect(&ctx, &live, &mut session.shutdown, delay).await {
            break "stopped";
        }
    };
    hub.retire(&live);
    live.request_stop();
    live.finish(failure);
    log!(
        ctx,
        info,
        log_events::UPSTREAM_STOPPED,
        station = station.as_str(),
        reason = reason,
        bytes = session.bytes
    );
}

fn fetch_failure(err: &dyn timbre_kernel::Failure) -> RadioFailure {
    RadioFailure::UpstreamFailed(err.code().as_str().to_owned())
}

/// What the log says caused a failed attempt.
fn cause(failure: &RadioFailure) -> &str {
    match failure {
        RadioFailure::UpstreamFailed(detail) => detail,
        other => other.code().as_str(),
    }
}

/// Connect to `url`, following station playlists, and return the audio body.
async fn open(ctx: &Ctx, fetcher: &Fetcher, url: &str) -> Result<Upstream, RadioFailure> {
    let mut target = url.to_owned();
    for _ in 0..=MAX_PLAYLIST_DEPTH {
        let request = FetchRequest::get(target.clone()).with_header("Icy-MetaData", "1");
        let response = fetcher
            .fetch(ctx, request)
            .await
            .map_err(|err| fetch_failure(&*err))?;
        if response.status != 200 {
            return Err(RadioFailure::UpstreamFailed(format!(
                "status {}",
                response.status
            )));
        }
        let path = url_path(response.final_url.expose());
        if playlist::is_playlist(response.content_type.as_deref(), path) {
            let body = read_bounded(response.body, MAX_PLAYLIST_BYTES).await?;
            target = match playlist::parse(&body) {
                Parsed::Hls => return Err(RadioFailure::UnsupportedStream),
                Parsed::Streams(streams) => {
                    streams
                        .into_iter()
                        .next()
                        .ok_or(RadioFailure::PlaylistInvalid(
                            "The station playlist has no playable stream.",
                        ))?
                }
            };
            continue;
        }
        let metaint = parse_metaint(response.header("icy-metaint"));
        let content_type = response
            .content_type
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "audio/mpeg".to_owned());
        return Ok(Upstream {
            content_type,
            metaint,
            body: response.body,
        });
    }
    Err(RadioFailure::PlaylistInvalid(
        "The station playlists nest too deeply.",
    ))
}

async fn read_bounded(mut body: Body, max: usize) -> Result<Vec<u8>, RadioFailure> {
    let mut out = Vec::new();
    while let Some(chunk) = poll_fn(|cx| body.as_mut().poll_chunk(cx)).await {
        out.extend_from_slice(&chunk.map_err(|err| fetch_failure(&*err))?);
        if out.len() > max {
            return Err(RadioFailure::PlaylistInvalid(
                "The station playlist is too large.",
            ));
        }
    }
    Ok(out)
}

/// The path of an absolute URL, without query or fragment.
fn url_path(url: &str) -> &str {
    let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    let path = after_scheme
        .find('/')
        .map_or("", |at| after_scheme.get(at..).unwrap_or(""));
    path.split(['?', '#']).next().unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::{Context, Waker};
    use timbre_kernel::{Format, LogFilter, Logger, Registry, ThreadRuntime};

    #[test]
    fn url_path_strips_host_query_and_fragment() {
        assert_eq!(
            url_path("http://a.example:8000/live.pls?x=1#y"),
            "/live.pls"
        );
        assert_eq!(url_path("https://a.example"), "");
    }

    #[test]
    fn server_shutdown_ends_the_wait_before_a_reconnect() {
        let logger = Logger::new(
            LogFilter::default(),
            Format::Json,
            Box::new(timbre_kernel::testing::Shared::default()),
            timbre_kernel::testing::fixed,
        );
        let kernel = Registry::new().finish(logger, Arc::new(ThreadRuntime::new()));
        let ctx = Ctx::root(&kernel);
        let live = Live::new("s", "http://a.example/");
        let mut shutdown: BoxFuture<()> = Box::pin(std::future::ready(()));
        let mut wait = pin!(wait_to_reconnect(&ctx, &live, &mut shutdown, BACKOFF_MAX));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(wait.as_mut().poll(&mut cx), Poll::Ready(false)));
        assert!(live.poll_stop(Waker::noop()), "listeners are released");
    }
}
