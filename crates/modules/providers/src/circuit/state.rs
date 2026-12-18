//! Pure state machine types and transition logic for the per-provider
//! circuit breaker.

use super::classify::ProviderErrorClass;
use crate::failures::ProvidersFailure;
use std::time::{Duration, Instant};
use timbre_kernel::Failure;
use timbre_kernel::entity::ProviderId;
use timbre_kernel::providers::ProviderHealthState;

/// Consecutive `AuthExpired` failures required to open the circuit.
pub(crate) const AUTH_EXPIRED_THRESHOLD: u32 = 3;
/// Consecutive `IpBlocked` failures required to open the circuit.
pub(crate) const IP_BLOCKED_THRESHOLD: u32 = 3;
/// Consecutive `Transient` (or mixed) failures required to open the circuit.
pub(crate) const TRANSIENT_THRESHOLD: u32 = 5;
/// Initial open-circuit cooldown before allowing a single half-open probe.
pub(crate) const INITIAL_OPEN_DURATION: Duration = Duration::from_secs(300);
/// Extended open-circuit cooldown when a half-open probe fails again.
pub(crate) const EXTENDED_OPEN_DURATION: Duration = Duration::from_mins(15);

/// Publicly inspectable snapshot of one provider's circuit breaker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CircuitSnapshot {
    pub(crate) health_state: ProviderHealthState,
    pub(crate) degraded_reason: Option<String>,
    pub(crate) retry_after_secs: Option<u64>,
    pub(crate) is_open: bool,
}

impl Default for CircuitSnapshot {
    fn default() -> Self {
        Self {
            health_state: ProviderHealthState::Healthy,
            degraded_reason: None,
            retry_after_secs: None,
            is_open: false,
        }
    }
}

/// Fast-fail rejection metadata when a call is blocked by an open circuit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CircuitOpenInfo {
    pub(crate) health_state: ProviderHealthState,
    pub(crate) retry_after_secs: u64,
}

impl CircuitOpenInfo {
    /// Convert into the standard fast-fail [`ProvidersFailure`].
    pub(crate) fn into_failure(self, provider: &ProviderId) -> Box<dyn Failure> {
        ProvidersFailure::CircuitOpen {
            provider: provider.as_str().to_owned(),
            state: self.health_state,
            retry_after_secs: self.retry_after_secs,
        }
        .boxed()
    }
}

#[derive(Clone, Debug)]
pub(super) enum State {
    Closed {
        auth_streak: u32,
        ip_streak: u32,
        transient_streak: u32,
        total_streak: u32,
    },
    Open {
        kind: ProviderErrorClass,
        reason: String,
        opened_at: Instant,
        open_duration: Duration,
        backoff_step: u8,
    },
    HalfOpen {
        kind: ProviderErrorClass,
        reason: String,
        backoff_step: u8,
        probe_in_flight: bool,
    },
}

impl Default for State {
    fn default() -> Self {
        Self::Closed {
            auth_streak: 0,
            ip_streak: 0,
            transient_streak: 0,
            total_streak: 0,
        }
    }
}

pub(super) enum BeginOutcome {
    Allowed { is_probe: bool },
    Rejected(CircuitOpenInfo),
}

pub(super) enum FailureTransition {
    None,
    ClosedOnNotFound,
    Opened {
        state: ProviderHealthState,
        reason: String,
        retry_after_secs: u64,
        failures: u64,
    },
}

pub(super) fn snapshot_state(state: &State, now: Instant) -> CircuitSnapshot {
    match state {
        State::Closed { .. } => CircuitSnapshot::default(),
        State::Open {
            kind,
            reason,
            opened_at,
            open_duration,
            ..
        } => {
            let until = *opened_at + *open_duration;
            if now < until {
                let rem = until.saturating_duration_since(now).as_secs().max(1);
                CircuitSnapshot {
                    health_state: kind.health_state(),
                    degraded_reason: Some(reason.clone()),
                    retry_after_secs: Some(rem),
                    is_open: true,
                }
            } else {
                CircuitSnapshot {
                    health_state: kind.health_state(),
                    degraded_reason: Some(reason.clone()),
                    retry_after_secs: Some(0),
                    is_open: false,
                }
            }
        }
        State::HalfOpen {
            kind,
            reason,
            probe_in_flight,
            ..
        } => CircuitSnapshot {
            health_state: kind.health_state(),
            degraded_reason: Some(reason.clone()),
            retry_after_secs: probe_in_flight.then_some(1),
            is_open: *probe_in_flight,
        },
    }
}

pub(super) fn begin_on_state(state: &mut State, now: Instant) -> BeginOutcome {
    match state {
        State::Closed { .. } => BeginOutcome::Allowed { is_probe: false },
        State::Open {
            kind,
            reason,
            opened_at,
            open_duration,
            backoff_step,
        } => {
            let until = *opened_at + *open_duration;
            if now < until {
                let rem = until.saturating_duration_since(now).as_secs().max(1);
                return BeginOutcome::Rejected(CircuitOpenInfo {
                    health_state: kind.health_state(),
                    retry_after_secs: rem,
                });
            }
            *state = State::HalfOpen {
                kind: *kind,
                reason: reason.clone(),
                backoff_step: *backoff_step,
                probe_in_flight: true,
            };
            BeginOutcome::Allowed { is_probe: true }
        }
        State::HalfOpen {
            kind,
            probe_in_flight,
            ..
        } => {
            if *probe_in_flight {
                BeginOutcome::Rejected(CircuitOpenInfo {
                    health_state: kind.health_state(),
                    retry_after_secs: 1,
                })
            } else {
                *probe_in_flight = true;
                BeginOutcome::Allowed { is_probe: true }
            }
        }
    }
}

pub(super) fn apply_failure(
    entry: &mut State,
    class: ProviderErrorClass,
    reason: String,
    is_probe: bool,
    now: Instant,
) -> FailureTransition {
    match entry {
        State::HalfOpen { backoff_step, .. } if is_probe => {
            let next_step = backoff_step.saturating_add(1).min(1);
            let open_duration = open_duration_for_step(next_step);
            let health_state = class.health_state();
            *entry = State::Open {
                kind: class,
                reason: reason.clone(),
                opened_at: now,
                open_duration,
                backoff_step: next_step,
            };
            FailureTransition::Opened {
                state: health_state,
                reason,
                retry_after_secs: open_duration.as_secs(),
                failures: 1,
            }
        }
        State::Closed {
            auth_streak,
            ip_streak,
            transient_streak,
            total_streak,
        } => {
            *total_streak = total_streak.saturating_add(1);
            let (tripped, count) = match class {
                ProviderErrorClass::AuthExpired => {
                    *auth_streak = auth_streak.saturating_add(1);
                    *ip_streak = 0;
                    *transient_streak = 0;
                    (*auth_streak >= AUTH_EXPIRED_THRESHOLD, *auth_streak)
                }
                ProviderErrorClass::IpBlocked => {
                    *ip_streak = ip_streak.saturating_add(1);
                    *auth_streak = 0;
                    *transient_streak = 0;
                    (*ip_streak >= IP_BLOCKED_THRESHOLD, *ip_streak)
                }
                ProviderErrorClass::Transient => {
                    *transient_streak = transient_streak.saturating_add(1);
                    *auth_streak = 0;
                    *ip_streak = 0;
                    (*transient_streak >= TRANSIENT_THRESHOLD, *transient_streak)
                }
                ProviderErrorClass::NotFound => (false, 0),
            };
            if tripped || *total_streak >= TRANSIENT_THRESHOLD {
                let open_duration = open_duration_for_step(0);
                let health_state = class.health_state();
                let failures = u64::from(count.max(*total_streak));
                *entry = State::Open {
                    kind: class,
                    reason: reason.clone(),
                    opened_at: now,
                    open_duration,
                    backoff_step: 0,
                };
                FailureTransition::Opened {
                    state: health_state,
                    reason,
                    retry_after_secs: open_duration.as_secs(),
                    failures,
                }
            } else {
                FailureTransition::None
            }
        }
        State::Open { .. } | State::HalfOpen { .. } => FailureTransition::None,
    }
}

const fn open_duration_for_step(step: u8) -> Duration {
    if step == 0 {
        INITIAL_OPEN_DURATION
    } else {
        EXTENDED_OPEN_DURATION
    }
}
