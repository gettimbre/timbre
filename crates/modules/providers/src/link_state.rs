//! Per-user ownership binding for interactive provider link flows (`OAuthUrl`
//! `state` and `DeviceCode` `poll_token`).
//!
//! Prevents cross-user link-CSRF / flow hijacking and post-completion replay
//! on multi-user servers while still allowing device-code polling retries until
//! linking succeeds.

use crate::failures::ProvidersFailure;
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};
use timbre_kernel::Fallible;
use timbre_kernel::entity::ProviderId;
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::{LinkCompletion, LinkStart};

const MAX_PENDING_LINKS: usize = 4_096;
const OAUTH_LINK_TTL: Duration = Duration::from_mins(15);
const MIN_DEVICE_TTL_SECS: u64 = 60;
const MAX_DEVICE_TTL_SECS: u64 = 30 * 60;

struct PendingEntry {
    user: UserName,
    expires_at: Instant,
}

/// Process-local table binding active provider link tokens to their initiating user.
#[derive(Default)]
pub(crate) struct PendingLinks {
    entries: Mutex<HashMap<(ProviderId, String), PendingEntry>>,
}

impl PendingLinks {
    /// Record ownership of an interactive link token returned by `begin_link`.
    pub(crate) fn record_start(&self, provider: &ProviderId, user: &UserName, start: &LinkStart) {
        let (token, ttl) = match start {
            LinkStart::OAuthUrl { state, .. } if !state.is_empty() => {
                (state.clone(), OAUTH_LINK_TTL)
            }
            LinkStart::DeviceCode {
                poll_token,
                expires_in_secs,
                ..
            } if !poll_token.is_empty() => (
                poll_token.clone(),
                Duration::from_secs(
                    (*expires_in_secs).clamp(MIN_DEVICE_TTL_SECS, MAX_DEVICE_TTL_SECS),
                ),
            ),
            LinkStart::OAuthUrl { .. }
            | LinkStart::DeviceCode { .. }
            | LinkStart::TokenPrompt { .. } => return,
        };
        let now = Instant::now();
        let mut guard = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        guard.retain(|_, entry| entry.expires_at > now);
        if guard.len() >= MAX_PENDING_LINKS
            && let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, entry)| entry.expires_at)
                .map(|(key, _)| key.clone())
        {
            guard.remove(&oldest_key);
        }
        guard.insert(
            (provider.clone(), token),
            PendingEntry {
                user: user.clone(),
                expires_at: now + ttl,
            },
        );
    }

    /// Verify that any `state` or active `device_code` poll token presented to
    /// `complete_link` belongs to `user` and has not expired.
    ///
    /// Returns the verified token key to pass to [`Self::consume`] once the
    /// plugin finishes linking.
    pub(crate) fn verify_completion(
        &self,
        provider: &ProviderId,
        user: &UserName,
        completion: &LinkCompletion,
    ) -> Fallible<Option<String>> {
        let now = Instant::now();
        let mut guard = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        guard.retain(|_, entry| entry.expires_at > now);

        if let Some(state) = completion.state.as_deref().filter(|s| !s.is_empty()) {
            let key = (provider.clone(), state.to_owned());
            match guard.get(&key) {
                Some(entry) if entry.user == *user => return Ok(Some(state.to_owned())),
                _ => {
                    return Err(ProvidersFailure::BadRequest(
                        "The provider link session is invalid, expired, or belongs to another user.",
                    )
                    .boxed());
                }
            }
        }

        if completion.method == "device_code" {
            let poll_token = completion.secret.expose();
            let key = (provider.clone(), poll_token.clone());
            if let Some(entry) = guard.get(&key) {
                if entry.user != *user {
                    return Err(ProvidersFailure::BadRequest(
                        "The provider link session is invalid, expired, or belongs to another user.",
                    )
                    .boxed());
                }
                return Ok(Some(poll_token.clone()));
            }
        }

        Ok(None)
    }

    /// Consume a verified link token after successful completion so it cannot be replayed.
    pub(crate) fn consume(&self, provider: &ProviderId, token: &str) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&(provider.clone(), token.to_owned()));
    }

    /// Drop every pending link owned by `user` (`UserRemoved`).
    pub(crate) fn remove_user(&self, user: &UserName) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|_, entry| entry.user != *user);
    }
}
