//! Synchronous HTTPS probe helper for `timbre health`, `timbre status`, and
//! `timbre doctor`.

use crate::config::TlsProviderChoice;
use crate::provider::build_acme_provider;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore, StreamOwned};
use rustls_pki_types::pem::PemObject as _;
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// Response returned by [`probe_https`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeResponse {
    /// HTTP status code (for example `200`).
    pub status: u16,
    /// Decoded UTF-8 response body (bounded to 64 KiB).
    pub body: String,
}

#[derive(Debug)]
struct InsecureProbeVerifier(Arc<CryptoProvider>);

impl ServerCertVerifier for InsecureProbeVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Perform an HTTPS `GET` to `addr` using SNI `server_name` and return the
/// HTTP status code and response body.
///
/// Trust anchors include Mozilla's root set (when built with `acme`) plus any
/// PEM certificate chain at `extra_cert_pem` (such as a server's local
/// self-signed certificate). Set `insecure = true` to bypass certificate
/// verification for ad-hoc self-signed probes.
///
/// # Errors
/// Returns a human-readable diagnostic string on connect, TLS handshake, I/O,
/// or malformed HTTP response errors.
pub fn probe_https(
    addr: SocketAddr,
    server_name: &str,
    host_header: &str,
    path: &str,
    extra_cert_pem: Option<&Path>,
    insecure: bool,
    timeout: Duration,
) -> Result<ProbeResponse, String> {
    let provider = build_acme_provider(TlsProviderChoice::Auto)
        .map_err(|err| format!("tls provider: {}", err.public_message()))?;
    let client_config = build_client_config(provider, extra_cert_pem, insecure)?;

    let sni = ServerName::try_from(server_name.to_owned())
        .map_err(|_| format!("invalid TLS server name `{server_name}`"))?;
    let tcp =
        TcpStream::connect_timeout(&addr, timeout).map_err(|err| format!("connect: {err}"))?;
    tcp.set_read_timeout(Some(timeout))
        .and_then(|()| tcp.set_write_timeout(Some(timeout)))
        .map_err(|err| format!("socket: {err}"))?;

    let conn = ClientConnection::new(Arc::new(client_config), sni)
        .map_err(|err| format!("tls init: {err}"))?;
    let mut tls = StreamOwned::new(conn, tcp);
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\nAccept: application/json\r\n\r\n"
    );
    tls.write_all(request.as_bytes())
        .map_err(|err| format!("tls send: {err}"))?;
    tls.flush().map_err(|err| format!("tls flush: {err}"))?;

    let raw = read_bounded(&mut tls)?;
    parse_http_response(&raw)
}

fn build_client_config(
    provider: Arc<CryptoProvider>,
    extra_cert_pem: Option<&Path>,
    insecure: bool,
) -> Result<ClientConfig, String> {
    let builder = ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .map_err(|err| format!("tls protocol config: {err}"))?;

    if insecure {
        return Ok(builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(InsecureProbeVerifier(provider)))
            .with_no_client_auth());
    }

    let mut roots = RootCertStore::empty();
    #[cfg(feature = "acme")]
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    if let Some(cert_path) = extra_cert_pem
        && let Ok(pem_bytes) = std::fs::read(cert_path)
    {
        for cert in CertificateDer::pem_slice_iter(&pem_bytes).flatten() {
            let _ = roots.add(cert);
        }
    }

    Ok(builder.with_root_certificates(roots).with_no_client_auth())
}

fn read_bounded(reader: &mut impl Read) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut chunk = [0_u8; 4096];
    while out.len() < MAX_RESPONSE_BYTES {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let remaining = MAX_RESPONSE_BYTES - out.len();
                let take = n.min(remaining);
                if let Some(slice) = chunk.get(..take) {
                    out.extend_from_slice(slice);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(err)
                if !out.is_empty()
                    && matches!(
                        err.kind(),
                        std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::WouldBlock
                    ) =>
            {
                break;
            }
            Err(err) => return Err(format!("receive: {err}")),
        }
    }
    Ok(out)
}

/// Parse an HTTP/1.x status line and response body from raw wire bytes.
///
/// # Errors
/// Returns a diagnostic string if `raw` does not begin with a valid HTTP status
/// line.
pub fn parse_http_response(raw: &[u8]) -> Result<ProbeResponse, String> {
    let text = String::from_utf8_lossy(raw);
    let first_line = text.lines().next().unwrap_or("");
    let status = first_line
        .strip_prefix("HTTP/1.1 ")
        .or_else(|| first_line.strip_prefix("HTTP/1.0 "))
        .and_then(|rest| rest.get(..3))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| format!("not an HTTP answer: {first_line:?}"))?;
    let (headers, body_raw) = text
        .split_once("\r\n\r\n")
        .or_else(|| text.split_once("\n\n"))
        .unwrap_or((text.as_ref(), ""));
    let chunked = headers.lines().any(|line| {
        line.to_ascii_lowercase().contains("transfer-encoding:")
            && line.to_ascii_lowercase().contains("chunked")
    });
    let body = if chunked {
        decode_chunked(body_raw)
    } else {
        body_raw.to_owned()
    };
    Ok(ProbeResponse { status, body })
}

fn decode_chunked(raw: &str) -> String {
    let mut out = String::new();
    let mut rest = raw;
    while let Some((size_line, tail)) = rest.split_once("\r\n") {
        let hex = size_line.split(';').next().unwrap_or("").trim();
        let Ok(len) = usize::from_str_radix(hex, 16) else {
            break;
        };
        if len == 0 {
            break;
        }
        let Some(chunk) = tail.get(..len) else {
            out.push_str(tail);
            break;
        };
        out.push_str(chunk);
        rest = tail.get(len..).unwrap_or("");
        rest = rest.strip_prefix("\r\n").unwrap_or(rest);
    }
    out
}
