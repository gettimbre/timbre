//! Proxy URL validation, credential percent-decoding, and RFC 4648 base64
//! encoding for `http://` CONNECT and `socks5h://` outbound proxies.

use crate::failures::FetchFailure;
use crate::url::{ParsedHost, ParsedUrl};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use timbre_kernel::{Fallible, Secret};

const MAX_SOCKS5_FIELD_LEN: usize = 255;

/// Supported outbound proxy transport protocols.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProxyScheme {
    /// HTTP `CONNECT` tunnel (`http://[user:pass@]host[:port]`).
    HttpConnect,
    /// SOCKS5 with remote DNS resolution (`socks5h://[user:pass@]host[:port]`).
    Socks5h,
}

impl ProxyScheme {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::HttpConnect => "http",
            Self::Socks5h => "socks5h",
        }
    }

    const fn default_port(self) -> u16 {
        match self {
            Self::HttpConnect => 3128,
            Self::Socks5h => 1080,
        }
    }
}

/// Validated outbound proxy endpoint and optional credentials.
#[derive(Clone)]
pub(crate) struct ProxyConfig {
    pub(crate) scheme: ProxyScheme,
    pub(crate) host: ParsedHost,
    pub(crate) port: u16,
    pub(crate) auth: Option<Secret<(String, String)>>,
}

impl fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyConfig")
            .field("endpoint", &self.redacted_label())
            .field("has_auth", &self.auth.is_some())
            .finish_non_exhaustive()
    }
}

impl ProxyConfig {
    /// Parse and validate an admin-configured proxy URL (`http://` or `socks5h://`).
    pub(crate) fn parse(raw: &str) -> Fallible<Self> {
        if raw.is_empty()
            || raw
                .bytes()
                .any(|b| b <= 0x20 || b >= 0x7F || b == b'\\' || b == b'#' || b == b'?')
        {
            return Err(proxy_err(
                "proxy URL contains invalid characters, query, or fragment",
            ));
        }
        let Some((scheme_raw, after_scheme)) = raw.split_once("://") else {
            return Err(proxy_err(
                "proxy URL must specify `http://` or `socks5h://`",
            ));
        };
        let scheme = if scheme_raw.eq_ignore_ascii_case("http") {
            ProxyScheme::HttpConnect
        } else if scheme_raw.eq_ignore_ascii_case("socks5h") {
            ProxyScheme::Socks5h
        } else {
            return Err(proxy_err(
                "proxy URL scheme must be `http://` or `socks5h://`",
            ));
        };

        let authority = match after_scheme.split_once('/') {
            Some((auth, "")) => auth,
            Some(_) => return Err(proxy_err("proxy URL must not contain a path")),
            None => after_scheme,
        };
        if authority.is_empty() {
            return Err(proxy_err("proxy URL host is empty"));
        }

        let (auth, host_port) = match authority.rsplit_once('@') {
            Some((userinfo, hp)) => (Some(parse_userinfo(userinfo, scheme)?), hp),
            None => (None, authority),
        };
        if host_port.is_empty() {
            return Err(proxy_err("proxy URL host is empty"));
        }
        let (host, explicit_port) = parse_proxy_host_port(host_port)?;
        let port = explicit_port.unwrap_or_else(|| scheme.default_port());

        Ok(Self {
            scheme,
            host,
            port,
            auth,
        })
    }

    /// Log-safe proxy label (`scheme://host:port`, never credentials).
    pub(crate) fn redacted_label(&self) -> String {
        format!(
            "{}://{}:{}",
            self.scheme.as_str(),
            self.host.authority_host(),
            self.port
        )
    }

    /// Returns `true` when `target` points at the proxy's own host and port.
    pub(crate) fn matches_destination(&self, target: &ParsedUrl) -> bool {
        self.port == target.port && self.host == target.host
    }
}

/// Validate a proxy URL without opening any sockets (used by config loading).
///
/// Accepts `http://` (HTTP CONNECT) and `socks5h://` (SOCKS5 remote DNS) only,
/// rejecting `https://`, `socks5://` (local DNS), paths, queries, and invalid
/// credentials.
///
/// # Errors
/// Returns `fetch.proxy_failed` when `raw` is malformed or uses an unsupported
/// proxy scheme.
pub fn validate_proxy_url(raw: &str) -> Fallible {
    let _ = ProxyConfig::parse(raw)?;
    Ok(())
}

/// Produce a log-safe representation of a proxy URL that never contains
/// embedded username/password credentials.
#[must_use]
pub fn redact_proxy_url(raw: &str) -> String {
    ProxyConfig::parse(raw).map_or_else(
        |_| timbre_kernel::sanitize_single_line(raw),
        |cfg| cfg.redacted_label(),
    )
}

pub(crate) fn proxy_err(reason: impl Into<String>) -> Box<dyn timbre_kernel::Failure> {
    FetchFailure::ProxyFailed {
        reason: reason.into(),
    }
    .boxed()
}

pub(crate) fn is_safe_connect_host(host: &str) -> bool {
    !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
}

pub(crate) fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk.first().copied().unwrap_or(0));
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        let idx = |shift: u32| -> char {
            let i = usize::try_from((n >> shift) & 0x3F).unwrap_or(0);
            char::from(TABLE.get(i).copied().unwrap_or(b'A'))
        };
        out.push(idx(18));
        out.push(idx(12));
        out.push(if chunk.len() > 1 { idx(6) } else { '=' });
        out.push(if chunk.len() > 2 { idx(0) } else { '=' });
    }
    out
}

fn parse_userinfo(userinfo: &str, scheme: ProxyScheme) -> Fallible<Secret<(String, String)>> {
    if userinfo.contains('@') {
        return Err(proxy_err("proxy userinfo must percent-encode `@`"));
    }
    let (raw_user, raw_pass) = match userinfo.split_once(':') {
        Some((u, p)) => (u, p),
        None => (userinfo, ""),
    };
    let user = percent_decode(raw_user)?;
    let pass = percent_decode(raw_pass)?;
    if scheme == ProxyScheme::Socks5h
        && (user.len() > MAX_SOCKS5_FIELD_LEN || pass.len() > MAX_SOCKS5_FIELD_LEN)
    {
        return Err(proxy_err(
            "SOCKS5 username and password must each be at most 255 bytes",
        ));
    }
    Ok(Secret::new((user, pass)))
}

fn parse_proxy_host_port(authority: &str) -> Fallible<(ParsedHost, Option<u16>)> {
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some((ipv6_str, tail)) = after_open.split_once(']') else {
            return Err(proxy_err("unclosed IPv6 literal in proxy URL"));
        };
        let ipv6: Ipv6Addr = ipv6_str
            .parse()
            .map_err(|_| proxy_err("invalid IPv6 literal in proxy URL"))?;
        let port = if tail.is_empty() {
            None
        } else if let Some(digits) = tail.strip_prefix(':') {
            Some(parse_port(digits)?)
        } else {
            return Err(proxy_err("unexpected characters after proxy IPv6 literal"));
        };
        return Ok((ParsedHost::Ip(IpAddr::V6(ipv6)), port));
    }
    let (host_raw, port_raw) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    let port = match port_raw {
        Some(p) => Some(parse_port(p)?),
        None => None,
    };
    if let Ok(v4) = host_raw.parse::<Ipv4Addr>() {
        return Ok((ParsedHost::Ip(IpAddr::V4(v4)), port));
    }
    let lower = host_raw.trim_end_matches('.').to_ascii_lowercase();
    if lower.is_empty()
        || lower.len() > 253
        || !lower.split('.').all(|l| {
            !l.is_empty()
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
    {
        return Err(proxy_err("invalid proxy hostname"));
    }
    Ok((ParsedHost::Domain(lower), port))
}

fn parse_port(digits: &str) -> Fallible<u16> {
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(proxy_err("invalid proxy port"));
    }
    let port: u16 = digits
        .parse()
        .map_err(|_| proxy_err("proxy port overflow"))?;
    if port == 0 {
        return Err(proxy_err("proxy port must be positive"));
    }
    Ok(port)
}

fn percent_decode(input: &str) -> Fallible<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        if b == b'%' {
            let hi = bytes
                .get(i + 1)
                .and_then(|&c| hex_val(c))
                .ok_or_else(|| proxy_err("invalid percent-encoding in proxy credentials"))?;
            let lo = bytes
                .get(i + 2)
                .and_then(|&c| hex_val(c))
                .ok_or_else(|| proxy_err("invalid percent-encoding in proxy credentials"))?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| proxy_err("proxy credentials are not valid UTF-8"))
}

const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc_4648_vectors() {
        let sample = b"foobar";
        for (len, expected) in [
            (0, ""),
            (1, "Zg=="),
            (2, "Zm8="),
            (3, "Zm9v"),
            (4, "Zm9vYg=="),
            (5, "Zm9vYmE="),
            (6, "Zm9vYmFy"),
        ] {
            assert_eq!(encode_base64(&sample[..len]), expected);
        }
    }

    #[test]
    fn proxy_url_parsing_enforces_schemes_and_percent_decodes_credentials() {
        let ok =
            ProxyConfig::parse("socks5h://user%40ex:p%3Ass@127.0.0.1:1080").expect("valid socks5h");
        assert_eq!(ok.redacted_label(), "socks5h://127.0.0.1:1080");
        let (u, p) = ok.auth.as_ref().expect("auth").expose();
        assert_eq!(u, "user@ex");
        assert_eq!(p, "p:ss");

        for bad in [
            "https://proxy.example:443",
            "socks5://127.0.0.1:1080",
            "http://127.0.0.1:3128/path",
            "http://127.0.0.1:3128?q=1",
            "http://user%ZZ:pass@127.0.0.1:3128",
        ] {
            assert!(ProxyConfig::parse(bad).is_err(), "must reject {bad}");
        }
    }

    #[test]
    fn redact_proxy_url_and_debug_never_expose_credentials() {
        assert_eq!(
            redact_proxy_url("http://alice:TopSecret123@proxy.example:3128"),
            "http://proxy.example:3128"
        );
        assert_eq!(
            redact_proxy_url("socks5h://bob:Hunter2@127.0.0.1:1080"),
            "socks5h://127.0.0.1:1080"
        );
        let fallback = redact_proxy_url("socks5://carol:HiddenPass@10.0.0.5:1080/bad");
        assert!(
            !fallback.contains("HiddenPass"),
            "leaked password: {fallback}"
        );
        assert!(!fallback.contains("carol"), "leaked username: {fallback}");

        let parsed = ProxyConfig::parse("http://alice:TopSecret123@proxy.example:3128")
            .expect("valid http proxy");
        let dbg = format!("{parsed:?}");
        assert!(!dbg.contains("TopSecret123"), "Debug leaked secret: {dbg}");
        assert!(!dbg.contains("alice"), "Debug leaked username: {dbg}");
        assert!(dbg.contains("http://proxy.example:3128"), "{dbg}");
    }
}
