//! Per-`(user, provider)` soft refusal tracking.
//!
//! One refused track can be a per-track restriction; a second distinct track
//! within [`REFUSED_TTL`] marks the whole account for that provider:
//! - `preview_only` sets both `skips_own` (playback tries fallback first) and
//!   Auto-Radio avoidance.
//! - `drm` / `key_unavailable` sets a soft playback refusal for Auto-Radio so
//!   discovery switches to a live provider without opening the circuit breaker
//!   for search, catalog, or library browsing.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};
use timbre_kernel::entity::{EntityRef, ProviderId};
use timbre_kernel::identity::UserName;

/// How long account-wide refusals are remembered.
const REFUSED_TTL: Duration = Duration::from_mins(10);

struct Refusal {
    first: EntityRef,
    account_wide: bool,
    until: Instant,
}

#[derive(Default)]
pub(crate) struct Refusals {
    preview: Mutex<HashMap<(UserName, ProviderId), Refusal>>,
    playback: Mutex<HashMap<(UserName, ProviderId), Refusal>>,
}

impl Refusals {
    /// Record a `preview_only` refusal for `(user, track)`.
    pub(crate) fn note_preview(&self, user: &UserName, track: &EntityRef) {
        record(&self.preview, user, track);
    }

    /// Record a soft playback refusal (`drm` / `key_unavailable`) for Auto-Radio.
    pub(crate) fn note_playback(&self, user: &UserName, track: &EntityRef) {
        record(&self.playback, user, track);
    }

    /// Whether `provider` recently refused `user`'s account as preview-only on
    /// two or more distinct tracks.
    pub(crate) fn is_preview_refused(&self, user: &UserName, provider: &ProviderId) -> bool {
        is_account_wide(&self.preview, user, provider)
    }

    /// Whether `provider` recently refused `user`'s account repeatedly for
    /// playback (either preview-only or audio-key/DRM refusals).
    pub(crate) fn is_playback_refused(&self, user: &UserName, provider: &ProviderId) -> bool {
        is_account_wide(&self.preview, user, provider)
            || is_account_wide(&self.playback, user, provider)
    }

    /// Clear all refusals of `(user, provider)` after full audio plays or the
    /// account is linked again.
    pub(crate) fn clear(&self, user: &UserName, provider: &ProviderId) {
        let key = (user.clone(), provider.clone());
        self.preview
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
        self.playback
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
    }

    /// Forget every refusal of `user`.
    pub(crate) fn forget_user(&self, user: &UserName) {
        self.preview
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(owner, _), _| owner != user);
        self.playback
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(owner, _), _| owner != user);
    }
}

fn record(
    table: &Mutex<HashMap<(UserName, ProviderId), Refusal>>,
    user: &UserName,
    track: &EntityRef,
) {
    let Some(provider) = track.source.provider() else {
        return;
    };
    let now = Instant::now();
    let until = now.checked_add(REFUSED_TTL).unwrap_or(now);
    let mut guard = table.lock().unwrap_or_else(PoisonError::into_inner);
    guard.retain(|_, refusal| now < refusal.until);
    guard
        .entry((user.clone(), provider.clone()))
        .and_modify(|refusal| {
            refusal.account_wide |= refusal.first != *track;
            refusal.until = until;
        })
        .or_insert_with(|| Refusal {
            first: track.clone(),
            account_wide: false,
            until,
        });
}

fn is_account_wide(
    table: &Mutex<HashMap<(UserName, ProviderId), Refusal>>,
    user: &UserName,
    provider: &ProviderId,
) -> bool {
    table
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&(user.clone(), provider.clone()))
        .is_some_and(|refusal| refusal.account_wide && Instant::now() < refusal.until)
}

#[cfg(test)]
mod tests {
    use super::*;
    use timbre_kernel::entity::EntityKind;

    fn track(wire: &str) -> EntityRef {
        EntityRef::parse_wire(EntityKind::Track, wire).expect("valid track ref")
    }

    #[test]
    fn two_distinct_key_refusals_mark_playback_refused_without_preview_skip() {
        let refusals = Refusals::default();
        let alice = UserName::normalize("alice").expect("user");
        let t1 = track("spotify~t.one");
        let t2 = track("spotify~t.two");
        let spotify = ProviderId::parse("spotify").expect("provider");

        refusals.note_playback(&alice, &t1);
        assert!(!refusals.is_playback_refused(&alice, &spotify));
        refusals.note_playback(&alice, &t1);
        assert!(!refusals.is_playback_refused(&alice, &spotify));

        refusals.note_playback(&alice, &t2);
        assert!(refusals.is_playback_refused(&alice, &spotify));
        assert!(!refusals.is_preview_refused(&alice, &spotify));

        // Full playback success resets the refusal streak.
        refusals.clear(&alice, &spotify);
        assert!(!refusals.is_playback_refused(&alice, &spotify));
    }

    #[test]
    fn preview_refusal_triggers_both_preview_skip_and_playback_refusal() {
        let refusals = Refusals::default();
        let alice = UserName::normalize("alice").expect("user");
        let spotify = ProviderId::parse("spotify").expect("provider");
        refusals.note_preview(&alice, &track("spotify~t.one"));
        refusals.note_preview(&alice, &track("spotify~t.two"));
        assert!(refusals.is_preview_refused(&alice, &spotify));
        assert!(refusals.is_playback_refused(&alice, &spotify));
    }
}
