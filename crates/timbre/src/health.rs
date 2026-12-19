//! `timbre health [--json] [--tls] [--insecure] [<url|host:port>]`: liveness
//! probe for HTTP and HTTPS/TLS servers (including self-signed loopback certs).

use crate::failures::TimbreFailure;
use crate::log_events::{HEALTH_FAILED, USAGE};
use crate::status::json_str;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use timbre_edge_config::{Config, ServerSection};
use timbre_edge_tls::{ProbeResponse, parse_http_response, probe_https};
use timbre_kernel::{BoxFuture, Ctx, Fallible, log};

const TIMEOUT: Duration = Duration::from_secs(3);
const MAX_HTTP_BYTES: usize = 64 * 1024;

/// Parsed health probe target.
#[derive(Clone, Debug)]
pub(crate) struct ProbeTarget {
    pub(crate) scheme: &'static str,
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) display_addr: String,
    pub(crate) explicit_scheme: bool,
}

impl ProbeTarget {
    pub(crate) fn host_header(&self) -> String {
        if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

/// Successful health probe result.
#[derive(Clone, Debug)]
pub(crate) struct HealthResult {
    pub(crate) url: String,
    pub(crate) latency_ms: u64,
}

pub(crate) fn run(ctx: Ctx, rest: Vec<String>) -> BoxFuture<Fallible> {
    Box::pin(async move { execute(&ctx, &rest) })
}

fn execute(ctx: &Ctx, rest: &[String]) -> Fallible {
    let mut json = false;
    let mut force_tls = false;
    let mut insecure = false;
    let mut raw_target: Option<String> = None;

    for arg in rest {
        match arg.as_str() {
            "-h" | "--help" => {
                ctx.say(format_args!(
                    "usage: timbre health [--json] [--tls] [--insecure] [<url|host:port>]"
                ))?;
                ctx.say(format_args!(
                    "  Probes /rest/ping.view over HTTP or HTTPS (auto-detects TLS from config)."
                ))?;
                return Ok(());
            }
            "--json" => json = true,
            "--tls" => force_tls = true,
            "--insecure" => insecure = true,
            flag if flag.starts_with('-') => {
                return usage(
                    ctx,
                    &format!(
                        "unknown flag `{flag}`; usage: timbre health [--json] [--tls] [--insecure] [<url|host:port>]"
                    ),
                );
            }
            value => {
                if raw_target.is_some() {
                    return usage(
                        ctx,
                        "usage: timbre health [--json] [--tls] [--insecure] [<url|host:port>]",
                    );
                }
                raw_target = Some(value.to_owned());
            }
        }
    }

    let target = match resolve_target(ctx, raw_target.as_deref(), force_tls) {
        Ok(target) => target,
        Err(reason) => return usage(ctx, &reason),
    };
    let cert_path = local_cert_path(ctx);
    let started = Instant::now();
    let outcome = probe_endpoint(&target, "/rest/ping.view", cert_path.as_deref(), insecure);
    let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    match outcome {
        Ok((used_scheme, reply)) if reply.status < 500 => {
            let url = format!(
                "{used_scheme}://{}:{}/rest/ping.view",
                target.host, target.port
            );
            if json {
                ctx.say(format_args!(
                    "{{\"ok\":true,\"url\":{},\"status\":{},\"latency_ms\":{latency_ms}}}",
                    json_str(&url),
                    reply.status
                ))?;
            } else {
                ctx.say(format_args!(
                    "ok {used_scheme}://{}:{} ({latency_ms}ms)",
                    target.host, target.port
                ))?;
            }
            Ok(())
        }
        Ok((used_scheme, reply)) => {
            let reason = format!("answered {}", reply.status);
            report_failure(ctx, &target, used_scheme, &reason, json)
        }
        Err(reason) => report_failure(ctx, &target, target.scheme, &reason, json),
    }
}

fn report_failure(
    ctx: &Ctx,
    target: &ProbeTarget,
    scheme: &str,
    reason: &str,
    json: bool,
) -> Fallible {
    if json {
        let url = format!("{scheme}://{}:{}/rest/ping.view", target.host, target.port);
        ctx.say(format_args!(
            "{{\"ok\":false,\"url\":{},\"error\":{}}}",
            json_str(&url),
            json_str(reason)
        ))?;
    } else {
        log!(
            ctx,
            error,
            HEALTH_FAILED,
            address = target.display_addr.as_str(),
            reason = reason
        );
    }
    Err(Box::new(TimbreFailure::Reported))
}

/// Probe the configured server's `/rest/ping.view` for `doctor` and `status`.
pub(crate) fn probe_configured(ctx: &Ctx) -> Result<HealthResult, String> {
    let target = resolve_target(ctx, None, false)?;
    let cert_path = local_cert_path(ctx);
    let started = Instant::now();
    let (used_scheme, resp) =
        probe_endpoint(&target, "/rest/ping.view", cert_path.as_deref(), false)?;
    let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if resp.status >= 500 {
        return Err(format!("answered {}", resp.status));
    }
    Ok(HealthResult {
        url: format!("{used_scheme}://{}:{}", target.host, target.port),
        latency_ms,
    })
}

/// Perform a GET request to `path` on the configured server, auto-handling TLS.
pub(crate) fn fetch_configured(ctx: &Ctx, path: &str) -> Result<ProbeResponse, String> {
    let target = resolve_target(ctx, None, false)?;
    let cert_path = local_cert_path(ctx);
    let (_, resp) = probe_endpoint(&target, path, cert_path.as_deref(), false)?;
    Ok(resp)
}

pub(crate) fn resolve_target(
    ctx: &Ctx,
    raw: Option<&str>,
    force_tls: bool,
) -> Result<ProbeTarget, String> {
    let cfg_tls = ctx
        .resource::<timbre_edge_tls::TlsConfig>()
        .is_some_and(|tls| tls.enabled);
    if let Some(input) = raw {
        parse_target(input, force_tls || cfg_tls)
    } else {
        let http = ctx
            .resource::<timbre_edge_http::HttpConfig>()
            .ok_or_else(|| "runtime HTTP config unavailable".to_owned())?;
        let Some(first) = http.listen.first() else {
            return Err(
                "`[http].listen` is empty; pass `timbre health <url|host:port>`".to_owned(),
            );
        };
        parse_target(first, force_tls || cfg_tls)
    }
}

fn parse_target(input: &str, default_tls: bool) -> Result<ProbeTarget, String> {
    let trimmed = input.trim();
    let (scheme, explicit_scheme, rest) = if let Some(after) = trimmed.strip_prefix("https://") {
        ("https", true, after)
    } else if let Some(after) = trimmed.strip_prefix("http://") {
        ("http", true, after)
    } else {
        (if default_tls { "https" } else { "http" }, false, trimmed)
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    let default_port: u16 = if scheme == "https" { 443 } else { 80 };
    let (host_raw, port) = split_host_port(authority, default_port)?;
    let host = match host_raw {
        "0.0.0.0" => "127.0.0.1".to_owned(),
        "::" => "::1".to_owned(),
        other => other.to_owned(),
    };
    Ok(ProbeTarget {
        scheme,
        host,
        port,
        display_addr: trimmed.to_owned(),
        explicit_scheme,
    })
}

fn split_host_port(authority: &str, default_port: u16) -> Result<(&str, u16), String> {
    if authority.is_empty() {
        return Err("empty target address".to_owned());
    }
    if let Some(after_open) = authority.strip_prefix('[') {
        let (host, tail) = after_open
            .split_once(']')
            .ok_or_else(|| format!("malformed IPv6 address `{authority}`"))?;
        if tail.is_empty() {
            return Ok((host, default_port));
        }
        let port_str = tail
            .strip_prefix(':')
            .ok_or_else(|| format!("malformed port in `{authority}`"))?;
        let port = port_str
            .parse::<u16>()
            .map_err(|_| format!("invalid port `{port_str}`"))?;
        return Ok((host, port));
    }
    if let Some((host, port_str)) = authority.rsplit_once(':')
        && !host.contains(':')
    {
        let port = port_str
            .parse::<u16>()
            .map_err(|_| format!("invalid port `{port_str}`"))?;
        return Ok((host, port));
    }
    Ok((authority, default_port))
}

fn local_cert_path(ctx: &Ctx) -> Option<PathBuf> {
    let tls = ctx.resource::<timbre_edge_tls::TlsConfig>()?;
    if let Some(cert) = &tls.cert_file {
        let p = PathBuf::from(cert);
        if p.is_file() {
            return Some(p);
        }
    }
    let data_dir = ctx
        .resource::<Config>()
        .and_then(|cfg| cfg.section::<ServerSection>("server").ok())
        .map_or_else(|| "data".to_owned(), |s| s.data_dir);
    let self_signed = PathBuf::from(data_dir)
        .join("tls")
        .join("self-signed-cert.pem");
    self_signed.is_file().then_some(self_signed)
}

fn probe_endpoint(
    target: &ProbeTarget,
    path: &str,
    extra_cert: Option<&std::path::Path>,
    insecure: bool,
) -> Result<(&'static str, ProbeResponse), String> {
    let addr = resolve(&target.host, target.port)?;
    let host_header = target.host_header();
    let sni = if target.host == "127.0.0.1" || target.host == "::1" {
        "localhost"
    } else {
        target.host.as_str()
    };
    if target.scheme == "https" {
        let allow_self_signed = insecure || (addr.ip().is_loopback() && extra_cert.is_none());
        match probe_https(
            addr,
            sni,
            &host_header,
            path,
            extra_cert,
            allow_self_signed,
            TIMEOUT,
        ) {
            Ok(resp) => return Ok(("https", resp)),
            Err(err) if !target.explicit_scheme && err.contains("tls") => {
                // Bare host:port when config has TLS enabled but target is plain HTTP.
                if let Ok(resp) = probe_http(addr, &host_header, path) {
                    return Ok(("http", resp));
                }
                return Err(err);
            }
            Err(err) => return Err(err),
        }
    }
    match probe_http(addr, &host_header, path) {
        Ok(resp) => Ok(("http", resp)),
        Err(err) if !target.explicit_scheme && err.contains("not an HTTP answer") => {
            let allow_self_signed = insecure || (addr.ip().is_loopback() && extra_cert.is_none());
            probe_https(
                addr,
                sni,
                &host_header,
                path,
                extra_cert,
                allow_self_signed,
                TIMEOUT,
            )
            .map(|resp| ("https", resp))
        }
        Err(err) => Err(err),
    }
}

fn usage(ctx: &Ctx, reason: &str) -> Fallible {
    log!(ctx, error, USAGE, reason = reason);
    Err(Box::new(TimbreFailure::Usage))
}

fn resolve(host: &str, port: u16) -> Result<SocketAddr, String> {
    let mut address = (host, port)
        .to_socket_addrs()
        .map_err(|error| format!("cannot resolve {host}:{port}: {error}"))?
        .next()
        .ok_or_else(|| format!("{host}:{port} resolves to no address"))?;
    if address.ip().is_unspecified() {
        address.set_ip(match address.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        });
    }
    Ok(address)
}

fn probe_http(address: SocketAddr, host_header: &str, path: &str) -> Result<ProbeResponse, String> {
    let mut stream = TcpStream::connect_timeout(&address, TIMEOUT)
        .map_err(|error| format!("connect: {error}"))?;
    stream
        .set_read_timeout(Some(TIMEOUT))
        .and_then(|()| stream.set_write_timeout(Some(TIMEOUT)))
        .map_err(|error| format!("socket: {error}"))?;
    stream
        .write_all(
            format!(
                "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\nAccept: application/json\r\n\r\n"
            )
            .as_bytes(),
        )
        .map_err(|error| format!("send: {error}"))?;
    let mut raw = Vec::new();
    let mut buf = [0_u8; 4096];
    while raw.len() < MAX_HTTP_BYTES {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let take = n.min(MAX_HTTP_BYTES - raw.len());
                if let Some(slice) = buf.get(..take) {
                    raw.extend_from_slice(slice);
                }
            }
            Err(err) if !raw.is_empty() && err.kind() == std::io::ErrorKind::ConnectionReset => {
                break;
            }
            Err(error) => return Err(format!("receive: {error}")),
        }
    }
    parse_http_response(&raw)
}

#[cfg(test)]
#[path = "health_tests.rs"]
mod tests;
