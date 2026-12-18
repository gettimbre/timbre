//! Thread-safe per-provider circuit breaker with exponential open backoff
//! (`300s -> 900s`), single-request half-open probing, and instant reset on
//! re-authentication or credential rotation.

pub(crate) mod classify;
mod state;

pub(crate) use state::CircuitSnapshot;

use classify::{ProviderErrorClass, classify_provider_failure, degraded_reason_for};
use state::{
    BeginOutcome, FailureTransition, State, apply_failure, begin_on_state, snapshot_state,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;
use timbre_kernel::entity::ProviderId;
use timbre_kernel::{Ctx, Failure, log};

use crate::log_events;

/// Thread-safe in-memory circuit breaker table keyed by [`ProviderId`].
#[derive(Default)]
pub(crate) struct CircuitBreaker {
    states: Mutex<HashMap<ProviderId, State>>,
}

/// RAII call guard tracking an admitted request (normal or single half-open
/// probe). If dropped unfinished (e.g. cancelled future), releases any held
/// half-open probe slot so the circuit never wedges.
pub(crate) struct CallGuard {
    breaker: Arc<CircuitBreaker>,
    provider: ProviderId,
    is_probe: bool,
    finished: bool,
}

impl CallGuard {
    /// Record a successful provider response (closes a half-open circuit).
    pub(crate) fn record_ok(mut self, ctx: &Ctx) {
        self.finished = true;
        self.breaker.record_success(ctx, &self.provider);
    }

    /// Classify and record a provider failure (may open or extend the circuit).
    pub(crate) fn record_err(mut self, ctx: &Ctx, failure: &dyn Failure) {
        self.finished = true;
        self.breaker
            .record_failure(ctx, &self.provider, failure, self.is_probe);
    }
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        if !self.finished && self.is_probe {
            self.breaker.abandon_probe(&self.provider);
        }
    }
}

impl CircuitBreaker {
    /// Inspect the current status of `provider` at `Instant::now()`.
    pub(crate) fn snapshot(&self, provider: &ProviderId) -> CircuitSnapshot {
        self.snapshot_at(provider, Instant::now())
    }

    /// Inspect the current status of `provider` at `now`.
    pub(crate) fn snapshot_at(&self, provider: &ProviderId, now: Instant) -> CircuitSnapshot {
        let guard = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        guard
            .get(provider)
            .map_or_else(CircuitSnapshot::default, |state| snapshot_state(state, now))
    }

    /// Returns `true` when `provider` is currently tripped and not ready for a
    /// half-open probe (0ms lock-only check for fallback/AutoRadio/search).
    pub(crate) fn is_open(&self, provider: &ProviderId) -> bool {
        self.snapshot(provider).is_open
    }

    /// Whether speculative fan-out (Smart Source Fallback, Unified Search,
    /// `AutoRadio`) should include `provider`.
    pub(crate) fn allows_speculative(&self, provider: &ProviderId) -> bool {
        !self.is_open(provider)
    }

    /// Admit one call or fail immediately in 0ms when the circuit is open.
    pub(crate) fn begin_call(
        self: &Arc<Self>,
        ctx: &Ctx,
        provider: &ProviderId,
        op: &'static str,
    ) -> Result<CallGuard, Box<dyn Failure>> {
        match self.begin_call_at(provider, Instant::now()) {
            BeginOutcome::Allowed { is_probe } => {
                if is_probe {
                    log!(
                        ctx,
                        info,
                        log_events::CIRCUIT_HALF_OPEN,
                        provider = provider.as_str(),
                        op = op
                    );
                }
                Ok(CallGuard {
                    breaker: Arc::clone(self),
                    provider: provider.clone(),
                    is_probe,
                    finished: false,
                })
            }
            BeginOutcome::Rejected(info) => {
                log!(
                    ctx,
                    debug,
                    log_events::CIRCUIT_SKIPPED,
                    provider = provider.as_str(),
                    state = info.health_state.as_str(),
                    retry_after_secs = info.retry_after_secs,
                    op = op
                );
                Err(info.into_failure(provider))
            }
        }
    }

    fn begin_call_at(&self, provider: &ProviderId, now: Instant) -> BeginOutcome {
        let mut guard = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        match guard.get_mut(provider) {
            Some(state) => begin_on_state(state, now),
            None => BeginOutcome::Allowed { is_probe: false },
        }
    }

    /// Record a successful call, closing a half-open circuit and resetting streaks.
    pub(crate) fn record_success(&self, ctx: &Ctx, provider: &ProviderId) {
        if self.record_success_inner(provider) {
            log!(
                ctx,
                info,
                log_events::CIRCUIT_CLOSED,
                provider = provider.as_str(),
                trigger = "probe_succeeded"
            );
        }
    }

    fn record_success_inner(&self, provider: &ProviderId) -> bool {
        let mut guard = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        let was_non_closed = matches!(
            guard.get(provider),
            Some(State::Open { .. } | State::HalfOpen { .. })
        );
        guard.remove(provider);
        was_non_closed
    }

    /// Record a classified failure from `provider`.
    pub(crate) fn record_failure(
        &self,
        ctx: &Ctx,
        provider: &ProviderId,
        failure: &dyn Failure,
        is_probe: bool,
    ) {
        let Some(class) = classify_provider_failure(failure) else {
            if is_probe {
                self.abandon_probe(provider);
            }
            return;
        };
        let reason = degraded_reason_for(class, failure);
        match self.record_class_at(provider, class, reason, is_probe, Instant::now()) {
            FailureTransition::None => {}
            FailureTransition::ClosedOnNotFound => {
                log!(
                    ctx,
                    info,
                    log_events::CIRCUIT_CLOSED,
                    provider = provider.as_str(),
                    trigger = "probe_responded"
                );
            }
            FailureTransition::Opened {
                state,
                reason,
                retry_after_secs,
                failures,
            } => {
                log!(
                    ctx,
                    warn,
                    log_events::CIRCUIT_OPENED,
                    provider = provider.as_str(),
                    state = state.as_str(),
                    reason = reason.as_str(),
                    retry_after_secs = retry_after_secs,
                    failures = failures
                );
            }
        }
    }

    fn record_class_at(
        &self,
        provider: &ProviderId,
        class: ProviderErrorClass,
        reason: String,
        is_probe: bool,
        now: Instant,
    ) -> FailureTransition {
        let mut guard = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        if class == ProviderErrorClass::NotFound {
            // An answer to a call admitted before the circuit opened is older
            // than the failures that opened it.
            if is_probe && matches!(guard.get(provider), Some(State::HalfOpen { .. })) {
                guard.remove(provider);
                return FailureTransition::ClosedOnNotFound;
            }
            return FailureTransition::None;
        }
        let entry = guard.entry(provider.clone()).or_default();
        apply_failure(entry, class, reason, is_probe, now)
    }

    fn abandon_probe(&self, provider: &ProviderId) {
        let mut guard = self.states.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(State::HalfOpen {
            probe_in_flight, ..
        }) = guard.get_mut(provider)
        {
            *probe_in_flight = false;
        }
    }

    /// Immediately reset `provider` to `Closed` (called on successful login,
    /// cookie/credential refresh, or plugin reload).
    pub(crate) fn reset(&self, ctx: Option<&Ctx>, provider: &ProviderId, trigger: &'static str) {
        let was_non_closed = self.record_success_inner(provider);
        if was_non_closed && let Some(ctx) = ctx {
            log!(
                ctx,
                info,
                log_events::CIRCUIT_CLOSED,
                provider = provider.as_str(),
                trigger = trigger
            );
        }
    }
}

#[cfg(test)]
mod tests;
