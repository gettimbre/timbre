//! HLS limits that a hostile playlist or CDN must not get around: the size
//! of an `#EXT-X-MAP` body without `Content-Length`, and plugin headers
//! following segments to other origins.

mod common;

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use timbre_edge_fetch::failures::RESPONSE_TOO_LARGE;
use timbre_edge_fetch::{
    Fetcher, HlsContainer, HlsRefresher, HlsStreamRequest, collect_chunks, parse_media_playlist,
    stream_hls_segments,
};
use timbre_kernel::Secret;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// `(port, path, x-plugin-token)` of every request a test server saw.
type Seen = Arc<Mutex<Vec<(u16, String, Option<String>)>>>;

const MP3_SYNC: &[u8] = &[0xFF, 0xFB, 0x90, 0x64, 0x00, 0x00, 0xAA, 0xBB];

#[expect(clippy::expect_used, reason = "test server fixture")]
/// Serves every request with a chunked body that never ends and reports how
/// many body bytes it managed to write before the client went away.
async fn spawn_endless_chunked_server() -> (std::net::SocketAddr, Arc<Mutex<u64>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let sent = Arc::new(Mutex::new(0_u64));
    let counter = Arc::clone(&sent);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let counter = Arc::clone(&counter);
            tokio::spawn(async move {
                let mut head = [0_u8; 4096];
                let _ = stream.read(&mut head).await;
                let preamble = "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\n\
                                Transfer-Encoding: chunked\r\n\r\n";
                if stream.write_all(preamble.as_bytes()).await.is_err() {
                    return;
                }
                let chunk = vec![0_u8; 64 * 1024];
                let frame = [b"10000\r\n".as_slice(), &chunk, b"\r\n"].concat();
                while stream.write_all(&frame).await.is_ok() {
                    *counter.lock().unwrap_or_else(PoisonError::into_inner) += 64 * 1024;
                }
            });
        }
    });
    (addr, sent)
}

#[tokio::test]
async fn init_map_without_length_stops_at_the_cap() {
    let (addr, sent) = spawn_endless_chunked_server().await;
    let (ctx, _logs) = common::test_ctx();
    let mut policy = common::loopback_policy(&[addr.port()]);
    policy.max_bytes = 1 << 30;
    policy.max_stream_bytes = None;
    policy.timeout = Duration::from_secs(30);
    policy.idle_timeout = Duration::from_secs(30);
    let fetcher = Arc::new(Fetcher::new(policy).expect("fetcher"));

    let playlist = parse_media_playlist(
        &format!("http://{addr}/p.m3u8"),
        "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4.0,\ns0.m4s\n#EXT-X-ENDLIST\n",
    )
    .expect("parse");
    let stream = stream_hls_segments(
        ctx,
        fetcher,
        HlsStreamRequest {
            playlist,
            declared_container: Some(HlsContainer::Fmp4),
            offset: Duration::ZERO,
            headers: Secret::new(Vec::new()),
            refresher: HlsRefresher::None,
        },
    )
    .expect("open");
    let err = tokio::time::timeout(Duration::from_secs(20), collect_chunks(stream.body))
        .await
        .expect("the read ends at the cap, not at a timeout")
        .expect_err("oversized init map rejected");
    assert_eq!(err.code(), RESPONSE_TOO_LARGE);
    let written = *sent.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(written < 8 * 1024 * 1024, "server wrote {written} bytes");
}

#[tokio::test]
async fn plugin_headers_reach_only_the_manifest_origin() {
    let seen: Seen = Arc::default();
    let spawn = |port_seen: Seen| async move {
        let seen_c = Arc::clone(&port_seen);
        common::spawn_http_server(move |req| {
            let seen = Arc::clone(&seen_c);
            async move {
                let port = req
                    .headers()
                    .get("host")
                    .and_then(|h| h.to_str().ok())
                    .and_then(|h| h.rsplit(':').next())
                    .and_then(|p| p.parse().ok())
                    .unwrap_or(0);
                let token = req
                    .headers()
                    .get("x-plugin-token")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                seen.lock().unwrap_or_else(PoisonError::into_inner).push((
                    port,
                    req.uri().path().to_owned(),
                    token,
                ));
                common::bytes_response(200, MP3_SYNC.to_vec())
            }
        })
        .await
    };
    let manifest_host = spawn(Arc::clone(&seen)).await;
    let other_host = spawn(Arc::clone(&seen)).await;

    let (ctx, _logs) = common::test_ctx();
    let fetcher = Arc::new(
        Fetcher::new(common::loopback_policy(&[
            manifest_host.port(),
            other_host.port(),
        ]))
        .expect("fetcher"),
    );
    let playlist = parse_media_playlist(
        &format!("http://{manifest_host}/p.m3u8"),
        &format!(
            "#EXTM3U\n#EXTINF:4.0,\n/s0.mp3\n#EXTINF:4.0,\nhttp://{other_host}/s1.mp3\n\
             #EXT-X-ENDLIST\n"
        ),
    )
    .expect("parse");
    let stream = stream_hls_segments(
        ctx,
        fetcher,
        HlsStreamRequest {
            playlist,
            declared_container: Some(HlsContainer::Mp3),
            offset: Duration::ZERO,
            headers: Secret::new(vec![("x-plugin-token".to_owned(), "t0ken".to_owned())]),
            refresher: HlsRefresher::None,
        },
    )
    .expect("open");
    assert_eq!(
        collect_chunks(stream.body).await.expect("collect"),
        [MP3_SYNC, MP3_SYNC].concat()
    );
    assert_eq!(
        *seen.lock().unwrap_or_else(PoisonError::into_inner),
        [
            (
                manifest_host.port(),
                "/s0.mp3".to_owned(),
                Some("t0ken".to_owned())
            ),
            (other_host.port(), "/s1.mp3".to_owned(), None),
        ]
    );
}
