//! Integration tests for outbound `http://` CONNECT and `socks5h://` proxy
//! tunnels, proxy authentication, `Accept-Encoding: identity`, `If-Range`, and
//! proxy SSRF guards.

mod common;

use std::net::SocketAddr;
use timbre_edge_fetch::failures::{HOST_FORBIDDEN, PROXY_AUTH_FAILED, SCHEME_FORBIDDEN};
use timbre_edge_fetch::{FetchPolicy, FetchRequest, Fetcher};
use timbre_kernel::Secret;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn spawn_echo_target() -> SocketAddr {
    common::spawn_http_server(move |req| async move {
        let ae = req
            .headers()
            .get("accept-encoding")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let ir = req
            .headers()
            .get("if-range")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        common::bytes_response(200, format!("ok:{ae}:{ir}"))
    })
    .await
}

#[tokio::test]
async fn http_connect_proxy_tunnel_auth_and_ssrf_guards() {
    let target_addr = spawn_echo_target().await;
    let connect_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
    let connect_addr = connect_listener.local_addr().expect("addr");
    tokio::spawn(async move {
        while let Ok((mut client, _)) = connect_listener.accept().await {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut b = [0_u8; 1];
                while client.read_exact(&mut b).await.is_ok() {
                    buf.push(b[0]);
                    if buf.ends_with(b"\r\n\r\n") {
                        break;
                    }
                }
                let text = String::from_utf8_lossy(&buf);
                if !text.contains("Proxy-Authorization: Basic dTpw") {
                    let _ = client
                        .write_all(b"HTTP/1.1 407 Proxy Auth Required\r\n\r\n")
                        .await;
                    return;
                }
                let mut upstream = TcpStream::connect(target_addr).await.expect("connect");
                let _ = client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await;
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            });
        }
    });

    let (ctx, logs) = common::test_ctx();
    let mut policy = common::loopback_policy(&[target_addr.port()]);
    policy.proxy_url = Some(Secret::new(format!("http://u:p@{connect_addr}")));
    let fetcher = Fetcher::new(policy).expect("connect fetcher");
    let resp = fetcher
        .fetch_bytes(
            &ctx,
            FetchRequest::get(format!("http://{target_addr}/ping")).with_if_range("\"e1\""),
        )
        .await
        .expect("CONNECT fetch succeeds");
    assert_eq!(resp.bytes, b"ok:identity:\"e1\"");

    let mut bad_auth = common::loopback_policy(&[target_addr.port()]);
    bad_auth.proxy_url = Some(Secret::new(format!("http://u:wrong@{connect_addr}")));
    let bad_fetcher = Fetcher::new(bad_auth).expect("bad auth fetcher");
    let auth_err = bad_fetcher
        .fetch_bytes(
            &ctx,
            FetchRequest::get(format!("http://{target_addr}/ping")),
        )
        .await
        .err()
        .expect("407 must fail");
    assert_eq!(auth_err.code(), PROXY_AUTH_FAILED);

    let prod_proxy = Fetcher::new(FetchPolicy {
        allow_http: true,
        fetch_hosts: vec!["cdn.example.com".to_owned(), "127.0.0.1".to_owned()],
        proxy_url: Some(Secret::new(format!("http://u:p@{connect_addr}"))),
        allowed_ports: vec![connect_addr.port()],
        ..FetchPolicy::default()
    })
    .expect("prod proxy");
    let http_err = prod_proxy
        .fetch_bytes(&ctx, FetchRequest::get("http://cdn.example.com/a"))
        .await
        .err()
        .expect("plain http forbidden via proxy");
    assert_eq!(http_err.code(), SCHEME_FORBIDDEN);

    let self_err = prod_proxy
        .fetch_bytes(&ctx, FetchRequest::get(format!("https://{connect_addr}/a")))
        .await
        .err()
        .expect("targeting proxy host:port forbidden");
    assert_eq!(self_err.code(), HOST_FORBIDDEN);

    let all_logs = logs.text();
    assert!(
        all_logs.contains(&format!("http://{connect_addr}")),
        "expected redacted proxy endpoint in logs: {all_logs}"
    );
    for secret in ["u:p@", "u:wrong@", "dTpw"] {
        assert!(
            !all_logs.contains(secret),
            "proxy secret `{secret}` leaked into logs: {all_logs}"
        );
    }
}

#[tokio::test]
async fn socks5h_proxy_tunnel_auth_and_domain_bind_drain() {
    let target_addr = spawn_echo_target().await;
    let socks_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind socks");
    let socks_addr = socks_listener.local_addr().expect("socks addr");
    tokio::spawn(async move {
        let (mut client, _) = socks_listener.accept().await.expect("accept socks");
        let mut greet = [0_u8; 3];
        client.read_exact(&mut greet).await.expect("greet");
        assert_eq!(greet, [0x05, 0x01, 0x02]);
        client.write_all(&[0x05, 0x02]).await.expect("choice");
        let mut auth = [0_u8; 5];
        client.read_exact(&mut auth).await.expect("auth");
        assert_eq!(auth, [0x01, 0x01, b'u', 0x01, b'p']);
        client.write_all(&[0x01, 0x00]).await.expect("auth ok");
        let mut req_hdr = [0_u8; 4];
        client.read_exact(&mut req_hdr).await.expect("req hdr");
        assert_eq!(&req_hdr[..4], &[0x05, 0x01, 0x00, 0x03]);
        let mut dlen = [0_u8; 1];
        client.read_exact(&mut dlen).await.expect("dlen");
        let mut host_tail = vec![0_u8; usize::from(dlen[0]) + 2];
        client
            .read_exact(&mut host_tail)
            .await
            .expect("domain+port");
        let mut reply = vec![0x05, 0x00, 0x00, 0x03, 10];
        reply.extend_from_slice(b"exit.local");
        reply.extend_from_slice(&0_u16.to_be_bytes());
        client.write_all(&reply).await.expect("reply");
        let mut upstream = TcpStream::connect(target_addr).await.expect("connect");
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    });

    let (ctx, logs) = common::test_ctx();
    let mut socks_policy = common::loopback_policy(&[target_addr.port()]);
    socks_policy.fetch_hosts.push("remote.example".to_owned());
    socks_policy.proxy_url = Some(Secret::new(format!("socks5h://u:p@{socks_addr}")));
    let socks_fetcher = Fetcher::new(socks_policy).expect("socks fetcher");
    let socks_resp = socks_fetcher
        .fetch_bytes(
            &ctx,
            FetchRequest::get(format!("http://remote.example:{}/s", target_addr.port())),
        )
        .await
        .expect("SOCKS5h tunnel succeeds");
    assert_eq!(socks_resp.bytes, b"ok:identity:");

    let all_logs = logs.text();
    assert!(
        all_logs.contains(&format!("socks5h://{socks_addr}")),
        "expected redacted socks5h endpoint in logs: {all_logs}"
    );
    assert!(
        !all_logs.contains("u:p@"),
        "socks5h credentials leaked into logs: {all_logs}"
    );
}
