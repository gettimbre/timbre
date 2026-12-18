//! Bounded, rate-limited `stderr` drainer for out-of-process plugins.
//!
//! Plugin `stderr` output is untrusted text: lines are capped at
//! [`MAX_STDERR_LINE_BYTES`] (8 KiB) without buffering unbounded bytes before
//! a newline, sanitized against control characters, and token-bucket limited
//! to [`STDERR_RATE_LIMIT_PER_SEC`] (50 lines/sec) with a dropped counter.

use crate::log_events::{STDERR, STDERR_DROPPED};
use std::time::{Duration, Instant};
use timbre_kernel::{Ctx, log};
use tokio::io::{AsyncBufReadExt as _, AsyncRead, BufReader};

/// Maximum bytes retained per `stderr` line before truncating until `\n`.
pub const MAX_STDERR_LINE_BYTES: usize = 8_192;
/// Maximum `stderr` lines logged per second per plugin process.
pub const STDERR_RATE_LIMIT_PER_SEC: u32 = 50;

/// Token-bucket decision for one incoming `stderr` line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StderrDecision {
    /// Emit the line, reporting how many lines were dropped since the previous emit.
    Allow {
        /// Lines dropped since the last emitted line.
        dropped_before: u64,
    },
    /// Drop the line due to rate-limit exhaustion.
    Drop,
}

/// Pure integer token-bucket rate limiter for plugin `stderr` lines.
#[derive(Debug)]
pub struct StderrRateLimiter {
    capacity: u32,
    tokens: u32,
    nanos_per_token: u128,
    last_refill: Instant,
    dropped_since_emit: u64,
    total_dropped: u64,
}

impl StderrRateLimiter {
    /// Construct a limiter allowing `rate_per_sec` lines per second (burst = rate).
    pub fn new(rate_per_sec: u32, now: Instant) -> Self {
        let rate = rate_per_sec.max(1);
        let nanos_per_token = 1_000_000_000u128 / u128::from(rate);
        Self {
            capacity: rate,
            tokens: rate,
            nanos_per_token: nanos_per_token.max(1),
            last_refill: now,
            dropped_since_emit: 0,
            total_dropped: 0,
        }
    }

    /// Evaluate whether a line arriving at `now` may be logged.
    pub fn check(&mut self, now: Instant) -> StderrDecision {
        self.refill(now);
        if self.tokens > 0 {
            self.tokens -= 1;
            let dropped_before = self.dropped_since_emit;
            self.dropped_since_emit = 0;
            StderrDecision::Allow { dropped_before }
        } else {
            self.dropped_since_emit = self.dropped_since_emit.saturating_add(1);
            self.total_dropped = self.total_dropped.saturating_add(1);
            StderrDecision::Drop
        }
    }

    /// Total lines dropped across the lifetime of this limiter.
    pub fn total_dropped(&self) -> u64 {
        self.total_dropped
    }

    /// Lines dropped since the most recent emitted line.
    pub fn pending_dropped(&self) -> u64 {
        self.dropped_since_emit
    }

    fn refill(&mut self, now: Instant) {
        let elapsed_ns = now.saturating_duration_since(self.last_refill).as_nanos();
        let added = elapsed_ns / self.nanos_per_token;
        if added == 0 {
            return;
        }
        let added_u32 = u32::try_from(added).unwrap_or(self.capacity);
        self.tokens = self.tokens.saturating_add(added_u32).min(self.capacity);
        let consumed_ns = added.saturating_mul(self.nanos_per_token);
        let secs = u64::try_from(consumed_ns / 1_000_000_000).unwrap_or(u64::MAX);
        let sub_ns = u32::try_from(consumed_ns % 1_000_000_000).unwrap_or(0);
        self.last_refill += Duration::new(secs, sub_ns);
    }
}

/// Sanitize raw untrusted `stderr` bytes into safe single-line text, scrubbing
/// embedded credentials (proxy URL userinfo, auth headers, tokens, and cookies).
pub fn sanitize_stderr_line(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    timbre_kernel::sanitize_single_line(&text)
}

/// Drain a plugin's `stderr` stream until EOF, enforcing the 8 KiB line cap
/// and 50 lines/sec rate limit and logging sanitized lines as `plugin.stderr`.
///
/// Returns the total number of dropped lines.
pub async fn drain_stderr<R: AsyncRead + Unpin>(ctx: Ctx, provider: String, reader: R) -> u64 {
    let mut buf_reader = BufReader::new(reader);
    let mut limiter = StderrRateLimiter::new(STDERR_RATE_LIMIT_PER_SEC, Instant::now());
    let mut line = Vec::with_capacity(256);

    loop {
        line.clear();
        let Some(truncated) =
            read_bounded_line(&mut buf_reader, &mut line, MAX_STDERR_LINE_BYTES).await
        else {
            break;
        };
        if line.ends_with(b"\r") {
            line.pop();
        }
        match limiter.check(Instant::now()) {
            StderrDecision::Allow { dropped_before } => {
                if dropped_before > 0 {
                    log!(
                        ctx,
                        warn,
                        STDERR_DROPPED,
                        provider = provider,
                        dropped = dropped_before,
                        total_dropped = limiter.total_dropped()
                    );
                }
                let sanitized = sanitize_stderr_line(&line);
                log!(
                    ctx,
                    warn,
                    STDERR,
                    provider = provider,
                    line = sanitized,
                    truncated = truncated
                );
            }
            StderrDecision::Drop => {}
        }
    }

    if limiter.pending_dropped() > 0 {
        log!(
            ctx,
            warn,
            STDERR_DROPPED,
            provider = provider,
            dropped = limiter.pending_dropped(),
            total_dropped = limiter.total_dropped()
        );
    }
    limiter.total_dropped()
}

/// Read one line into `out` capped at `cap` bytes without ever buffering beyond `cap`.
///
/// Returns `None` on EOF with no bytes read, or `Some(truncated)` for each line.
pub async fn read_bounded_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    out: &mut Vec<u8>,
    cap: usize,
) -> Option<bool> {
    let mut truncated = false;
    let mut saw_any = false;
    loop {
        let Ok(chunk) = reader.fill_buf().await else {
            return saw_any.then_some(truncated);
        };
        if chunk.is_empty() {
            return saw_any.then_some(truncated);
        }
        saw_any = true;
        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            if let Some(before_nl) = chunk.get(..pos) {
                append_capped(out, before_nl, cap, &mut truncated);
            }
            reader.consume(pos + 1);
            return Some(truncated);
        }
        append_capped(out, chunk, cap, &mut truncated);
        let len = chunk.len();
        reader.consume(len);
    }
}

fn append_capped(out: &mut Vec<u8>, slice: &[u8], cap: usize, truncated: &mut bool) {
    let remaining = cap.saturating_sub(out.len());
    if remaining == 0 {
        if !slice.is_empty() {
            *truncated = true;
        }
        return;
    }
    if slice.len() > remaining {
        if let Some(head) = slice.get(..remaining) {
            out.extend_from_slice(head);
        }
        *truncated = true;
    } else {
        out.extend_from_slice(slice);
    }
}

#[cfg(test)]
mod tests {
    use super::sanitize_stderr_line;

    #[test]
    fn sanitize_stderr_line_redacts_proxy_credentials_and_auth_headers() {
        let raw = b"dialing socks5h://alice:MyS3cret@proxy.lan:1080 failed (Proxy-Authorization: Basic YWxpY2U6TXlTM2NyZXQ=)\x07";
        let clean = sanitize_stderr_line(raw);
        assert!(
            !clean.contains("MyS3cret"),
            "leaked socks5 password: {clean}"
        );
        assert!(!clean.contains("alice:"), "leaked socks5 user: {clean}");
        assert!(
            !clean.contains("YWxpY2U6TXlTM2NyZXQ="),
            "leaked basic auth: {clean}"
        );
        assert!(
            !clean.contains('\x07'),
            "control char not stripped: {clean}"
        );
        assert!(clean.contains("@proxy.lan:1080"), "endpoint lost: {clean}");
    }
}
