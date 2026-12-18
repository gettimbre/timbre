//! Direct pinned-IP and admin-proxied TCP + `tokio-rustls` + `hyper` HTTP/1.1
//! transport.
//!
//! Direct mode connects exclusively to pre-validated `SocketAddr` candidates
//! via `tokio::net::TcpStream::connect` so no HTTP client connector can
//! re-resolve DNS and bypass the SSRF guard.

mod attempt;
mod conn;
mod pool;
pub(crate) mod proxy;
pub(crate) mod proxy_parse;

pub(crate) use proxy::connect_via_proxy;
pub(crate) use proxy_parse::ProxyConfig;
pub use proxy_parse::{redact_proxy_url, validate_proxy_url};

use attempt::{HANDSHAKE_ATTEMPT, open_pinned, open_stream};
use conn::SendError;
use pool::PoolKey;

use crate::failures::FetchFailure;
use crate::url::{ParsedHost, ParsedUrl, Scheme};
use http::Method;
use http::header::{HeaderName, HeaderValue};
use hyper::body::Incoming;
use rustls::crypto::aws_lc_rs;
use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::ServerName;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use timbre_kernel::Fallible;
use timbre_kernel::media::ByteSpan;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout_at};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

static TLS_CONNECTOR: OnceLock<TlsConnector> = OnceLock::new();

/// Return the shared `tokio-rustls` client connector using `webpki-roots` and
/// the `aws-lc-rs` crypto provider, built once per process.
pub(crate) fn build_tls_connector() -> Fallible<TlsConnector> {
    if let Some(connector) = TLS_CONNECTOR.get() {
        return Ok(connector.clone());
    }
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = Arc::new(aws_lc_rs::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|err| {
            FetchFailure::TlsFailed {
                host: String::new(),
                reason: format!("TLS protocol setup failed: {err}"),
            }
            .boxed()
        })?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let connector = TlsConnector::from(Arc::new(config));
    Ok(TLS_CONNECTOR.get_or_init(|| connector).clone())
}

enum TransportStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl TransportStream {
    fn negotiated_h2(&self) -> bool {
        match self {
            Self::Plain(_) => false,
            Self::Tls(stream) => stream.get_ref().1.alpn_protocol() == Some(b"h2"),
        }
    }

    fn peer_addr(&self) -> Option<SocketAddr> {
        match self {
            Self::Plain(stream) => stream.peer_addr().ok(),
            Self::Tls(stream) => stream.get_ref().0.peer_addr().ok(),
        }
    }
}

impl AsyncRead for TransportStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_read(cx, buf),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for TransportStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_write(cx, buf),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_flush(cx),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(stream) => Pin::new(stream).poll_shutdown(cx),
            Self::Tls(stream) => Pin::new(stream.as_mut()).poll_shutdown(cx),
        }
    }
}

/// Parameters for one outbound HTTP/1.1 hop.
pub(crate) struct SendParams<'a> {
    pub(crate) tls: &'a TlsConnector,
    pub(crate) url: &'a ParsedUrl,
    pub(crate) method: Method,
    pub(crate) range: Option<ByteSpan>,
    pub(crate) if_range: Option<&'a str>,
    pub(crate) headers: &'a [(HeaderName, HeaderValue)],
    pub(crate) deadline: Instant,
}

/// Send one request to one of the pre-validated `pinned_addrs` (falling back
/// across DNS records such as IPv6 to IPv4) within `deadline`, over a warm
/// pooled connection to one of them when there is one.
pub(crate) async fn send_pinned(
    pinned_addrs: &[SocketAddr],
    params: SendParams<'_>,
) -> Fallible<http::Response<Incoming>> {
    let pool = pool::global();
    if let Some(answered) = send_pooled(pool, pinned_addrs, &params).await {
        return answered;
    }
    let gate = pool.gate(params.url);
    let waited = gate.is_some();
    // A burst waits for the first handshake to share its connection, but
    // no longer than one attempt: on a lossy path that handshake can stall,
    // and then each request is better off on its own socket.
    let held = match gate {
        Some(gate) => {
            let until = attempt::attempt_deadline(params.deadline, HANDSHAKE_ATTEMPT);
            timeout_at(until, gate.lock_owned()).await.ok()
        }
        None => None,
    };
    if waited && let Some(answered) = send_pooled(pool, pinned_addrs, &params).await {
        return answered;
    }
    let stream = open_pinned(pinned_addrs, &params, HANDSHAKE_ATTEMPT).await?;
    let peer = stream.peer_addr();
    let h2 = stream.negotiated_h2();
    let mut sender = conn::handshake(stream, h2, &params.url.host_str(), params.deadline).await?;
    pool.note_protocol(params.url, h2);
    let key = peer.map(|peer| PoolKey::new(params.url, peer));
    if let (Some(key), Some(shared)) = (&key, sender.share()) {
        pool.checkin(key.clone(), shared);
    }
    drop(held);
    let response = conn::send(&mut sender, &params)
        .await
        .map_err(SendError::into_failure)?;
    if let Some(key) = key
        && sender.share().is_none()
    {
        pool.checkin(key, sender);
    }
    Ok(response)
}

/// Send over a warm pooled connection, `None` when there is none or it
/// turned out dead. Every request is a GET or HEAD, so one the server
/// dropped on a stale connection is sent again on a fresh one.
async fn send_pooled(
    pool: &pool::Pool,
    pinned_addrs: &[SocketAddr],
    params: &SendParams<'_>,
) -> Option<Fallible<http::Response<Incoming>>> {
    let (key, mut sender) = pool.checkout(params.url, pinned_addrs)?;
    match conn::send(&mut sender, params).await {
        Ok(response) => {
            if sender.share().is_none() {
                pool.checkin(key, sender);
            }
            Some(Ok(response))
        }
        Err(SendError::Connection(_)) => None,
        Err(SendError::Final(failure)) => Some(Err(failure)),
    }
}

/// Connect through an admin-configured `http://` CONNECT or `socks5h://` proxy
/// tunnel, negotiate TLS if `https://`, and execute one request. Tunnels are
/// never pooled.
pub(crate) async fn send_proxied(
    proxy: &ProxyConfig,
    params: SendParams<'_>,
) -> Fallible<http::Response<Incoming>> {
    let url = params.url;
    let stream = open_stream(&params, HANDSHAKE_ATTEMPT, |_, until| {
        connect_via_proxy(proxy, url, until)
    })
    .await?;
    let h2 = stream.negotiated_h2();
    let mut sender = conn::handshake(stream, h2, &url.host_str(), params.deadline).await?;
    conn::send(&mut sender, &params)
        .await
        .map_err(SendError::into_failure)
}

async fn wrap_tls(
    tcp: TcpStream,
    params: &SendParams<'_>,
    until: Instant,
) -> Fallible<TransportStream> {
    let host_label = params.url.host_str();
    match params.url.scheme {
        Scheme::Http => Ok(TransportStream::Plain(tcp)),
        Scheme::Https => {
            let server_name = build_server_name(&params.url.host, &host_label)?;
            let tls_stream = timeout_at(until, params.tls.connect(server_name, tcp))
                .await
                .map_err(|_| {
                    FetchFailure::Timeout {
                        host: host_label.clone(),
                    }
                    .boxed()
                })?
                .map_err(|err| {
                    FetchFailure::TlsFailed {
                        host: host_label.clone(),
                        reason: err.to_string(),
                    }
                    .boxed()
                })?;
            Ok(TransportStream::Tls(Box::new(tls_stream)))
        }
    }
}

fn build_server_name(host: &ParsedHost, host_label: &str) -> Fallible<ServerName<'static>> {
    match host {
        ParsedHost::Domain(domain) => ServerName::try_from(domain.clone()).map_err(|err| {
            FetchFailure::TlsFailed {
                host: host_label.to_owned(),
                reason: format!("invalid SNI hostname: {err}"),
            }
            .boxed()
        }),
        ParsedHost::Ip(ip) => Ok(ServerName::from(*ip)),
    }
}

async fn connect_any_pinned(
    pinned_addrs: &[SocketAddr],
    host_label: &str,
    deadline: Instant,
) -> Fallible<TcpStream> {
    let mut last_err: Option<io::Error> = None;
    for &addr in pinned_addrs {
        match timeout_at(deadline, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => return Ok(stream),
            Ok(Err(err)) => last_err = Some(err),
            Err(_) => {
                return Err(FetchFailure::Timeout {
                    host: host_label.to_owned(),
                }
                .boxed());
            }
        }
    }
    let reason = last_err.map_or_else(
        || "no verified addresses available".to_owned(),
        |err| err.to_string(),
    );
    Err(FetchFailure::ConnectFailed {
        host: host_label.to_owned(),
        reason,
    }
    .boxed())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn connect_any_pinned_falls_back_from_closed_addr_to_live_addr() {
        let dead_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind dead");
        let dead_addr = dead_listener.local_addr().expect("dead addr");
        drop(dead_listener);

        let live_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind live");
        let live_addr = live_listener.local_addr().expect("live addr");
        let accept = tokio::spawn(async move { live_listener.accept().await.is_ok() });

        // Windows retries a refused connect for about 2 s before giving up,
        // and a loaded host can add seconds more to the live connect.
        let deadline = Instant::now() + Duration::from_secs(30);
        let stream = connect_any_pinned(&[dead_addr, live_addr], "dual.example", deadline)
            .await
            .expect("should fall back to live address");
        assert_eq!(stream.peer_addr().expect("peer"), live_addr);
        drop(stream);
        assert!(accept.await.expect("accept task"));
    }
}
