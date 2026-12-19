//! Smart Source Resolver and playback fallback for remote tracks, with
//! in-memory single-flight deduplication and persistent SQLite caching
//! (`providers_resolver_cache`).
//!
//! Players send a decision, a `HEAD` and many range requests for one track;
//! the first of them resolves and the rest reuse the answer, so every
//! request of one playback reads the same bytes.

mod cache_db;
mod cross_script;
mod deezer;
mod json;
pub(crate) mod latin;
mod library;
pub(crate) mod matching;
pub(crate) mod musicbrainz;
mod pacer;
mod policy;
pub(crate) mod priority;
mod race;
mod refusal;
mod resolve;
mod select;

use crate::flight::SingleFlight;
use crate::service::{ProvidersCore, ProvidersService};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use timbre_kernel::entity::{EntityRef, ProviderId};
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::{PlaybackFallback, ResolvedFallback};
use timbre_kernel::{BoxFuture, Ctx, Failure, Fallible};

/// How long a found fallback or upgrade is reused.
const FOUND_TTL: Duration = Duration::from_mins(30);
/// How long a miss stops new searches for the same track.
const MISS_TTL: Duration = Duration::from_secs(60);
const MAX_ENTRIES: usize = 4_096;

type Key = (UserName, EntityRef);

/// A remembered answer; `None` inside is a remembered miss.
struct Recalled(Option<ResolvedFallback>);

struct Remembered {
    found: Option<ResolvedFallback>,
    until: Instant,
}

/// Remembered fallbacks, preferred-source miss guards, and searches in flight.
#[derive(Default)]
pub(crate) struct Fallbacks {
    remembered: Mutex<HashMap<Key, Remembered>>,
    preferred_misses: Mutex<HashMap<Key, Instant>>,
    bypass_db: Mutex<HashMap<Key, Instant>>,
    flight: SingleFlight<Key, Option<ResolvedFallback>>,
    preferred_flight: SingleFlight<Key, Option<ResolvedFallback>>,
    refusals: refusal::Refusals,
    musicbrainz: musicbrainz::MusicBrainzCache,
}

impl Fallbacks {
    /// The fresh answer for `key`, hit or miss.
    fn recall(&self, key: &Key) -> Option<Recalled> {
        let guard = self
            .remembered
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        guard
            .get(key)
            .filter(|entry| Instant::now() < entry.until)
            .map(|entry| Recalled(entry.found.clone()))
    }

    fn remember(&self, key: Key, found: Option<ResolvedFallback>) {
        let now = Instant::now();
        let ttl = if found.is_some() { FOUND_TTL } else { MISS_TTL };
        let mut guard = self
            .remembered
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if guard.len() >= MAX_ENTRIES {
            guard.retain(|_, entry| now < entry.until);
        }
        if guard.len() >= MAX_ENTRIES {
            guard.clear();
        }
        self.bypass_db
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
        guard.insert(
            key,
            Remembered {
                found,
                until: now.checked_add(ttl).unwrap_or(now),
            },
        );
    }

    fn is_preferred_miss(&self, key: &Key) -> bool {
        self.preferred_misses
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .is_some_and(|&until| Instant::now() < until)
    }

    fn remember_preferred_miss(&self, key: Key) {
        let now = Instant::now();
        let mut guard = self
            .preferred_misses
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if guard.len() >= MAX_ENTRIES {
            guard.retain(|_, until| now < *until);
        }
        if guard.len() >= MAX_ENTRIES {
            guard.clear();
        }
        guard.insert(key, now.checked_add(MISS_TTL).unwrap_or(now));
    }

    fn db_bypassed(&self, key: &Key) -> bool {
        self.bypass_db
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .is_some_and(|&until| Instant::now() < until)
    }

    fn forget(&self, key: &Key) {
        self.remembered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key);
        self.preferred_misses
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key);
        let now = Instant::now();
        self.bypass_db
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone(), now.checked_add(FOUND_TTL).unwrap_or(now));
    }

    /// Forget every in-memory answer and refusal of `user`.
    pub(crate) fn forget_user(&self, user: &UserName) {
        self.remembered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(owner, _), _| owner != user);
        self.preferred_misses
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(owner, _), _| owner != user);
        self.bypass_db
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(owner, _), _| owner != user);
        self.refusals.forget_user(user);
    }

    /// Purge in-memory and persistent SQLite matches for `user`.
    pub(crate) fn purge_user(&self, ctx: &Ctx, user: &UserName) {
        self.forget_user(user);
        cache_db::delete_user_sync(ctx, user);
    }

    /// Clear every in-memory cached resolution after provider configuration changes.
    pub(crate) fn clear_all(&self) {
        self.remembered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.preferred_misses
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// `track`'s own source refused `user`'s account as preview only.
    pub(crate) fn note_refusal(&self, user: &UserName, track: &EntityRef) {
        self.refusals.note_preview(user, track);
    }

    /// `track`'s own source refused playback due to DRM or audio key errors.
    pub(crate) fn note_playback_refusal(&self, user: &UserName, track: &EntityRef) {
        self.refusals.note_playback(user, track);
    }

    fn is_refused(&self, user: &UserName, provider: &ProviderId) -> bool {
        self.refusals.is_preview_refused(user, provider)
    }

    fn is_playback_refused(&self, user: &UserName, provider: &ProviderId) -> bool {
        self.refusals.is_playback_refused(user, provider)
    }

    /// The account played full audio, or was linked again and may carry a
    /// different subscription.
    pub(crate) fn clear_refusal(&self, user: &UserName, provider: &ProviderId) {
        self.refusals.clear(user, provider);
    }
}

fn enabled(core: &ProvidersCore) -> bool {
    core.settings()
        .is_ok_and(|settings| settings.fallback_enabled)
}

fn smart_enabled(core: &ProvidersCore) -> bool {
    core.settings()
        .is_ok_and(|settings| settings.fallback_enabled && settings.smart_resolver_enabled)
}

fn target_circuit_open(core: &ProvidersCore, found: &ResolvedFallback) -> bool {
    match &found.target {
        timbre_kernel::providers::FallbackTarget::Library { .. } => false,
        timbre_kernel::providers::FallbackTarget::Remote { track } => track
            .source
            .provider()
            .is_some_and(|provider| core.breaker.is_open(provider)),
    }
}

impl PlaybackFallback for ProvidersService {
    fn applies_to(&self, failure: &dyn Failure) -> bool {
        enabled(&self.core) && policy::applies_to(failure)
    }

    fn cached(&self, user: &UserName, track: &EntityRef) -> Option<ResolvedFallback> {
        if !enabled(&self.core) {
            return None;
        }
        self.core
            .fallbacks
            .recall(&(user.clone(), track.clone()))
            .and_then(|Recalled(found)| found)
            .filter(|hit| !target_circuit_open(&self.core, hit))
    }

    fn skips_own(&self, user: &UserName, track: &EntityRef) -> bool {
        enabled(&self.core)
            && track.source.provider().is_some_and(|provider| {
                self.core.fallbacks.is_refused(user, provider)
                    || self.core.breaker.is_open(provider)
            })
    }

    fn is_provider_refused(&self, user: &UserName, provider: &ProviderId) -> bool {
        self.core.fallbacks.is_playback_refused(user, provider)
    }

    fn resolve(
        &self,
        ctx: &Ctx,
        user: &UserName,
        track: &EntityRef,
    ) -> BoxFuture<Fallible<Option<ResolvedFallback>>> {
        let core = Arc::clone(&self.core);
        let ctx = ctx.clone();
        let key = (user.clone(), track.clone());
        Box::pin(async move {
            if !enabled(&core) {
                return Ok(None);
            }
            if let Some(Recalled(found)) = core.fallbacks.recall(&key) {
                match found {
                    Some(hit) if target_circuit_open(&core, &hit) => {
                        core.fallbacks.forget(&key);
                    }
                    other => return Ok(other),
                }
            }
            run_resolution(&core, &ctx, key, false).await
        })
    }

    fn resolve_preferred(
        &self,
        ctx: &Ctx,
        user: &UserName,
        track: &EntityRef,
    ) -> BoxFuture<Fallible<Option<ResolvedFallback>>> {
        let core = Arc::clone(&self.core);
        let ctx = ctx.clone();
        let key = (user.clone(), track.clone());
        Box::pin(async move {
            if !smart_enabled(&core) {
                return Ok(None);
            }
            if let Some(Recalled(Some(hit))) = core.fallbacks.recall(&key) {
                if target_circuit_open(&core, &hit) {
                    core.fallbacks.forget(&key);
                } else {
                    return Ok(Some(hit));
                }
            }
            if core.fallbacks.is_preferred_miss(&key) {
                return Ok(None);
            }
            run_resolution(&core, &ctx, key, true).await
        })
    }

    fn select_source(
        &self,
        ctx: &Ctx,
        user: &UserName,
        track: &EntityRef,
        target: &str,
    ) -> BoxFuture<Fallible<Option<ResolvedFallback>>> {
        let core = Arc::clone(&self.core);
        let ctx = ctx.clone();
        let key = (user.clone(), track.clone());
        let normalized = if target.eq_ignore_ascii_case("local") {
            "library".to_owned()
        } else {
            target.to_ascii_lowercase()
        };
        Box::pin(async move {
            if let Some(Recalled(Some(hit))) = core.fallbacks.recall(&key)
                && hit.source_label().eq_ignore_ascii_case(&normalized)
                && !target_circuit_open(&core, &hit)
            {
                return Ok(Some(hit));
            }
            let found =
                select::resolve_explicit_provider(&core, &ctx, &key.0, &key.1, &normalized).await?;
            if let Some(hit) = &found {
                if !key.1.is_local() {
                    let cfg_hash = priority::config_fingerprint(&core, &key.0);
                    cache_db::store(&ctx, &key.0, &key.1, &cfg_hash, hit, FOUND_TTL).await;
                }
                core.fallbacks.remember(key, Some(hit.clone()));
            }
            Ok(found)
        })
    }

    fn forget(&self, user: &UserName, track: &EntityRef) {
        self.core.fallbacks.forget(&(user.clone(), track.clone()));
    }
}

async fn run_resolution(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    key: Key,
    preferred_only: bool,
) -> Fallible<Option<ResolvedFallback>> {
    let leader_core = Arc::clone(core);
    let leader_ctx = ctx.clone();
    let leader_key = key.clone();
    let flight = if preferred_only {
        &core.fallbacks.preferred_flight
    } else {
        &core.fallbacks.flight
    };
    flight
        .run(ctx, key, move || {
            Box::pin(async move {
                let (user, track) = &leader_key;
                let cfg_hash = priority::config_fingerprint(&leader_core, user);
                if !leader_core.fallbacks.db_bypassed(&leader_key)
                    && let Some(hit) = cache_db::load(&leader_ctx, user, track, &cfg_hash).await
                    && !target_circuit_open(&leader_core, &hit)
                {
                    leader_core
                        .fallbacks
                        .remember(leader_key.clone(), Some(hit.clone()));
                    return Ok(Some(hit));
                }
                let found = if preferred_only {
                    resolve::resolve_preferred(&leader_core, &leader_ctx, user, track).await?
                } else {
                    resolve::resolve(&leader_core, &leader_ctx, user, track).await?
                };
                if let Some(hit) = &found {
                    cache_db::store(&leader_ctx, user, track, &cfg_hash, hit, FOUND_TTL).await;
                    leader_core
                        .fallbacks
                        .remember(leader_key.clone(), Some(hit.clone()));
                } else if preferred_only {
                    leader_core
                        .fallbacks
                        .remember_preferred_miss(leader_key.clone());
                } else {
                    leader_core.fallbacks.remember(leader_key.clone(), None);
                }
                Ok(found)
            })
        })
        .await
}
