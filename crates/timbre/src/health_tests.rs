use super::*;
use std::net::TcpListener;

fn answering(response: &'static str) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    let address = listener.local_addr().expect("bound");
    std::thread::spawn(move || {
        if let Ok((mut socket, _)) = listener.accept() {
            let mut request = [0_u8; 256];
            let _ = socket.read(&mut request);
            let _ = socket.write_all(response.as_bytes());
        }
    });
    address
}

#[test]
fn http_probe_parses_ok_and_error_statuses() {
    let ok_addr = answering("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok");
    let resp = probe_http(ok_addr, "127.0.0.1", "/rest/ping.view").expect("200 ok");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, "ok");

    let bad_addr = answering("HTTP/1.1 503 Service Unavailable\r\n\r\n");
    let resp = probe_http(bad_addr, "127.0.0.1", "/rest/ping.view").expect("503 parsed");
    assert_eq!(resp.status, 503);

    let non_http = answering("\x16\x03\x01");
    assert!(
        probe_http(non_http, "127.0.0.1", "/rest/ping.view")
            .is_err_and(|reason| reason.starts_with("not an HTTP answer"))
    );
}

#[test]
fn target_parsing_handles_urls_and_wildcards() {
    let https = parse_target("https://timbre.example", false).expect("https url");
    assert_eq!(https.scheme, "https");
    assert_eq!(https.host, "timbre.example");
    assert_eq!(https.port, 443);

    let wild = parse_target("0.0.0.0:4533", true).expect("wildcard");
    assert_eq!(wild.scheme, "https");
    assert_eq!(wild.host, "127.0.0.1");
    assert_eq!(wild.port, 4533);

    let v6 = parse_target("[::]:4533", false).expect("ipv6 wildcard");
    assert_eq!(v6.host, "::1");
    assert_eq!(v6.port, 4533);
}
