//! `timbre health [<host:port>]`: a liveness probe for images without a shell
//! or an HTTP client, run as a container `HEALTHCHECK`. It asks the running
//! server for `/rest/ping.view` over plain HTTP and exits 0 on any answer
//! below 500; with TLS on it only checks that the listener accepts, since the
//! probe carries no TLS client.

use crate::failures::TimbreFailure;
use crate::log_events::{HEALTH_FAILED, USAGE};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;
use timbre_kernel::{BoxFuture, Ctx, Failure, Fallible, log};

const TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) fn run(ctx: Ctx, rest: Vec<String>) -> BoxFuture<Fallible> {
    Box::pin(async move { execute(&ctx, &rest) })
}

fn execute(ctx: &Ctx, rest: &[String]) -> Fallible {
    let (target, tls) = match rest {
        [] => {
            let http = ctx
                .resource::<timbre_edge_http::HttpConfig>()
                .ok_or_else(|| Box::new(TimbreFailure::Runtime) as Box<dyn Failure>)?;
            let tls = ctx
                .resource::<timbre_edge_tls::TlsConfig>()
                .is_some_and(|tls| tls.enabled);
            let Some(first) = http.listen.first() else {
                return usage(
                    ctx,
                    "`[http].listen` is empty; pass `timbre health <host:port>`",
                );
            };
            (first.clone(), tls)
        }
        [address] => (address.clone(), false),
        _ => return usage(ctx, "usage: timbre health [<host:port>]"),
    };
    let outcome = resolve(&target).and_then(|address| {
        if tls {
            connect(address).map(drop)
        } else {
            probe(address)
        }
    });
    match outcome {
        Ok(()) => Ok(()),
        Err(reason) => {
            log!(
                ctx,
                error,
                HEALTH_FAILED,
                address = target.as_str(),
                reason = reason.as_str()
            );
            Err(Box::new(TimbreFailure::Reported))
        }
    }
}

fn usage(ctx: &Ctx, reason: &str) -> Fallible {
    log!(ctx, error, USAGE, reason = reason);
    Err(Box::new(TimbreFailure::Usage))
}

/// The listen address as something to connect to: a wildcard bind is reached
/// on the loopback of its own family.
fn resolve(listen: &str) -> Result<SocketAddr, String> {
    let mut address = listen
        .to_socket_addrs()
        .map_err(|error| format!("cannot resolve {listen}: {error}"))?
        .next()
        .ok_or_else(|| format!("{listen} resolves to no address"))?;
    if address.ip().is_unspecified() {
        address.set_ip(match address.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        });
    }
    Ok(address)
}

fn connect(address: SocketAddr) -> Result<TcpStream, String> {
    let stream = TcpStream::connect_timeout(&address, TIMEOUT)
        .map_err(|error| format!("connect: {error}"))?;
    stream
        .set_read_timeout(Some(TIMEOUT))
        .and_then(|()| stream.set_write_timeout(Some(TIMEOUT)))
        .map_err(|error| format!("socket: {error}"))?;
    Ok(stream)
}

fn probe(address: SocketAddr) -> Result<(), String> {
    let mut stream = connect(address)?;
    stream
        .write_all(
            format!("GET /rest/ping.view HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .map_err(|error| format!("send: {error}"))?;
    // The status line fits in the first bytes; the body is not needed.
    let mut head = [0_u8; 64];
    let mut filled = 0;
    while filled < head.len() {
        let read = head
            .get_mut(filled..)
            .map_or(Ok(0), |rest| stream.read(rest))
            .map_err(|error| format!("receive: {error}"))?;
        if read == 0 {
            break;
        }
        filled += read;
        if head.get(..filled).is_some_and(|got| got.contains(&b'\n')) {
            break;
        }
    }
    let line = String::from_utf8_lossy(head.get(..filled).unwrap_or_default());
    let status = line
        .strip_prefix("HTTP/1.1 ")
        .or_else(|| line.strip_prefix("HTTP/1.0 "))
        .and_then(|rest| rest.get(..3))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| {
            format!(
                "not an HTTP answer: {:?}",
                line.lines().next().unwrap_or("")
            )
        })?;
    if status < 500 {
        Ok(())
    } else {
        Err(format!("answered {status}"))
    }
}

#[cfg(test)]
mod tests {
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
    fn a_server_answering_below_500_is_healthy() {
        let address = answering("HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
        assert_eq!(probe(address), Ok(()));
    }

    #[test]
    fn a_server_answering_503_is_unhealthy() {
        let address = answering("HTTP/1.1 503 Service Unavailable\r\n\r\n");
        assert_eq!(probe(address), Err("answered 503".to_owned()));
    }

    #[test]
    fn a_listener_that_is_not_http_is_unhealthy() {
        let address = answering("\x16\x03\x01");
        assert!(probe(address).is_err_and(|reason| reason.starts_with("not an HTTP answer")));
    }

    #[test]
    fn a_wildcard_bind_is_probed_on_loopback() {
        assert_eq!(
            resolve("0.0.0.0:4533"),
            Ok(SocketAddr::from(([127, 0, 0, 1], 4533)))
        );
        assert_eq!(
            resolve("[::]:4533"),
            Ok(SocketAddr::from((Ipv6Addr::LOCALHOST, 4533)))
        );
    }
}
