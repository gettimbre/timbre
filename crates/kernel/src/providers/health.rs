//! Runtime supervisor health and circuit-breaker health state for external
//! music provider plugins.

/// Runtime supervisor health of one provider plugin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProviderHealth {
    /// Handshake succeeded and health checks pass.
    Ready,
    /// Plugin process is spawning or warming up.
    Starting,
    /// Recent crashes/timeouts tripped backoff; serving degraded status.
    Degraded,
    /// Crash loop exceeded threshold; operator intervention required.
    Failed,
    /// Turned off by the operator; no process runs.
    Disabled,
}

impl ProviderHealth {
    /// Lowercase wire label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Starting => "starting",
            Self::Degraded => "degraded",
            Self::Failed => "failed",
            Self::Disabled => "disabled",
        }
    }
}

/// High-level runtime health classification combining supervisor state and the
/// per-provider circuit breaker.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ProviderHealthState {
    /// Provider is healthy and accepting traffic.
    #[default]
    Healthy,
    /// Provider is cooling down after repeated transient failures or supervisor
    /// degradation.
    Degraded,
    /// Provider rejected credentials (`401`/`403`, expired cookies, or login
    /// required) until the user signs in again or credentials refresh.
    AuthExpired,
    /// Provider rate-limited or blocked this server's IP (`429`, bot check,
    /// challenge, or datacenter block).
    IpBlocked,
}

impl ProviderHealthState {
    /// Lowercase wire label (`"healthy"`, `"degraded"`, `"auth_expired"`, `"ip_blocked"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Degraded => "degraded",
            Self::AuthExpired => "auth_expired",
            Self::IpBlocked => "ip_blocked",
        }
    }
}
