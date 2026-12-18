//! Per-upstream async token-bucket rate limiter with adaptive cooldown after
//! HTTP 429/503 or upstream throttling errors.

use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// Configuration for one upstream lyrics rate limiter.
#[derive(Clone, Copy, Debug)]
pub struct RateLimitConfig {
    /// Maximum burst tokens available immediately.
    pub burst: u32,
    /// Minimum interval between steady-state token refills.
    pub interval: Duration,
    /// Cooldown duration applied when the upstream signals throttling.
    pub cooldown: Duration,
}

impl RateLimitConfig {
    /// Disabled rate limiting for local loopback mock tests.
    #[must_use]
    pub const fn unlimited() -> Self {
        Self {
            burst: 100,
            interval: Duration::ZERO,
            cooldown: Duration::ZERO,
        }
    }
}

struct State {
    tokens: u32,
    last_refill: Instant,
    cooldown_until: Option<Instant>,
}

/// Async token-bucket rate limiter safe to share across tasks.
pub(crate) struct RateLimiter {
    cfg: RateLimitConfig,
    state: Mutex<State>,
}

impl RateLimiter {
    /// Create a rate limiter starting with a full burst bucket.
    #[must_use]
    pub(crate) fn new(cfg: RateLimitConfig) -> Self {
        Self {
            cfg,
            state: Mutex::new(State {
                tokens: cfg.burst.max(1),
                last_refill: Instant::now(),
                cooldown_until: None,
            }),
        }
    }

    /// Return `true` when this upstream is currently inside a throttling
    /// cooldown window, allowing callers to fail fast onto the next fallback.
    pub(crate) async fn is_cooling_down(&self) -> bool {
        let now = Instant::now();
        let state = self.state.lock().await;
        state.cooldown_until.is_some_and(|until| until > now)
    }

    /// Record a throttling signal from the upstream, arming the cooldown
    /// window and draining remaining burst tokens.
    pub(crate) async fn note_rate_limited(&self, retry_after: Option<Duration>) {
        let delay = retry_after.unwrap_or(self.cfg.cooldown);
        if delay.is_zero() {
            return;
        }
        let mut state = self.state.lock().await;
        let now = Instant::now();
        let target = now + delay;
        state.tokens = 0;
        state.last_refill = now;
        state.cooldown_until = Some(match state.cooldown_until {
            Some(prev) if prev > target => prev,
            _ => target,
        });
    }

    /// Acquire one request slot, sleeping until a token is available.
    ///
    /// Returns `false` immediately without sleeping if the upstream is in an
    /// active throttling cooldown window so the resolver falls through to the
    /// next provider instead of stalling requests.
    pub(crate) async fn acquire(&self) -> bool {
        if self.cfg.interval.is_zero() {
            return !self.is_cooling_down().await;
        }
        loop {
            let wait = {
                let mut state = self.state.lock().await;
                let now = Instant::now();
                if state.cooldown_until.is_some_and(|until| until > now) {
                    return false;
                }
                state.cooldown_until = None;
                refill(&mut state, self.cfg, now);
                if state.tokens > 0 {
                    state.tokens -= 1;
                    return true;
                }
                let elapsed = now.saturating_duration_since(state.last_refill);
                self.cfg.interval.saturating_sub(elapsed)
            };
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
        }
    }
}

fn refill(state: &mut State, cfg: RateLimitConfig, now: Instant) {
    if cfg.interval.is_zero() {
        state.tokens = cfg.burst.max(1);
        state.last_refill = now;
        return;
    }
    let elapsed = now.saturating_duration_since(state.last_refill);
    let interval_ns = cfg.interval.as_nanos();
    if interval_ns == 0 {
        return;
    }
    let added = u32::try_from(elapsed.as_nanos() / interval_ns).unwrap_or(u32::MAX);
    if added > 0 {
        let cap = cfg.burst.max(1);
        state.tokens = state.tokens.saturating_add(added).min(cap);
        let advanced = cfg.interval.saturating_mul(added);
        state.last_refill += advanced;
        if state.tokens == cap {
            state.last_refill = now;
        }
    }
}

pub(crate) fn parse_retry_after(headers: &[(String, String)]) -> Option<Duration> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
        .and_then(|(_, v)| v.trim().parse::<u64>().ok())
        .map(|secs| Duration::from_secs(secs.clamp(1, 300)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn burst_drains_then_spaces_and_cooldown_fails_fast() {
        let limiter = RateLimiter::new(RateLimitConfig {
            burst: 2,
            interval: Duration::from_millis(40),
            cooldown: Duration::from_millis(120),
        });
        assert!(limiter.acquire().await);
        assert!(limiter.acquire().await);
        let started = Instant::now();
        assert!(limiter.acquire().await);
        assert!(started.elapsed() >= Duration::from_millis(25));

        limiter.note_rate_limited(None).await;
        assert!(limiter.is_cooling_down().await);
        assert!(!limiter.acquire().await);
    }
}
