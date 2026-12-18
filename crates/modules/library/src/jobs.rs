use crate::config::{Settings, shared_db};
use crate::failures::SCAN_RUNNING;
use crate::log_events::WATCH_OVERFLOW;
use crate::scan::{self, Running, STABLE, WatchScope};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};
use timbre_edge_fswatch::{Event, Watcher};
use timbre_kernel::{BoxFuture, Ctx, Fallible, log};

const POLL: Duration = Duration::from_millis(200);
/// The wait with nothing pending: only the stop flag needs looking at.
const IDLE_POLL: Duration = Duration::from_secs(1);
const MAX_PENDING: usize = 16_384;
/// The longest wait before a reconcile when overflows keep coming.
const MAX_RESCAN_DELAY: Duration = Duration::from_mins(10);
/// This long without an overflow after a reconcile, and the next one is new.
const CALM: Duration = Duration::from_mins(1);

pub(crate) fn scan(ctx: Ctx) -> BoxFuture<Fallible> {
    Box::pin(async move {
        let library = crate::state(&ctx)?;
        let settings = Arc::clone(crate::settings(library.as_ref())?);
        if !settings.scan_on_start || settings.roots.is_empty() {
            return Ok(());
        }
        let running = match Running::begin(library) {
            Ok(running) => running,
            Err(error) if error.code() == SCAN_RUNNING => return Ok(()),
            Err(error) => return Err(error),
        };
        scan::stoppable(&ctx, move |stop, ctx| {
            scan::run(&ctx, &running, &settings, false, &stop)
        })
        .await?;
        Ok(())
    })
}

pub(crate) fn watch(ctx: Ctx) -> BoxFuture<Fallible> {
    Box::pin(async move {
        let library = crate::state(&ctx)?;
        let settings = Arc::clone(crate::settings(library.as_ref())?);
        if !settings.watch || settings.roots.is_empty() {
            return Ok(());
        }
        scan::stoppable(&ctx, move |stop, ctx| watching(&ctx, &settings, &stop)).await
    })
}

fn watching(ctx: &Ctx, settings: &Settings, stop: &Arc<AtomicBool>) -> Fallible {
    let roots = settings.canonical_roots(shared_db(ctx)?.path())?;
    let mut watcher = Watcher::new(&roots, POLL)?;
    let library = crate::state(ctx)?;
    let mut pending = Pending::default();
    while !stop.load(Ordering::Acquire) {
        let wait = if pending.is_empty() { IDLE_POLL } else { POLL };
        if let Some(event) = watcher.recv_timeout(wait)?
            && let Some(delay) = pending.add(event, Instant::now())
        {
            log!(ctx, warn, WATCH_OVERFLOW, rescan_in = delay);
        }
        if let Some(scope) = pending.ready(Instant::now()) {
            match Running::begin(Arc::clone(&library)) {
                Ok(run) => {
                    scan::run_watched(ctx, &run, settings, stop, &scope)?;
                    if matches!(scope, WatchScope::Reconcile) {
                        pending.reconciled = Some(Instant::now());
                    }
                }
                // The paths stay queued until a pass can take them.
                Err(error) if error.code() == SCAN_RUNNING => pending.restore(scope),
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct Pending {
    paths: BTreeMap<PathBuf, (Option<(u64, SystemTime)>, Instant)>,
    /// When the queued reconcile may run.
    rescan: Option<Instant>,
    /// The wait the last overflow was given.
    delay: Duration,
    /// When the last reconcile ended.
    reconciled: Option<Instant>,
}

impl Pending {
    fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.rescan.is_none()
    }

    /// Queue an event. Returns the wait when it is an overflow that queued a
    /// new reconcile.
    fn add(&mut self, event: Event, now: Instant) -> Option<Duration> {
        if let Event::Paths(paths) = event {
            for path in paths {
                if !scan::watchable(&path) {
                    continue;
                }
                let stamp = scan::observe(&path);
                self.paths
                    .entry(path)
                    .and_modify(|old| {
                        if old.0 != stamp {
                            *old = (stamp, now);
                        }
                    })
                    .or_insert((stamp, now));
            }
            if self.paths.len() < MAX_PENDING {
                return None;
            }
        }
        self.paths.clear();
        if self.rescan.is_some() {
            return None;
        }
        let repeated = self
            .reconciled
            .is_some_and(|ended| now.saturating_duration_since(ended) < CALM);
        self.delay = if repeated {
            self.delay.saturating_mul(2).clamp(STABLE, MAX_RESCAN_DELAY)
        } else {
            STABLE
        };
        self.rescan = Some(now + self.delay);
        Some(self.delay)
    }

    /// The paths whose size and modification time have held still across
    /// two observations [`STABLE`] apart. One slow copy no longer keeps
    /// every other queued path waiting.
    fn ready(&mut self, now: Instant) -> Option<WatchScope> {
        if self.rescan.is_some_and(|due| now >= due) {
            self.rescan = None;
            self.paths.clear();
            return Some(WatchScope::Reconcile);
        }
        let mut ready = HashSet::new();
        self.paths.retain(|path, (stamp, since)| {
            if now.saturating_duration_since(*since) < STABLE {
                return true;
            }
            let current = scan::observe(path);
            if current == *stamp {
                ready.insert(path.clone());
                return false;
            }
            *stamp = current;
            *since = now;
            true
        });
        (!ready.is_empty()).then_some(WatchScope::Paths(ready))
    }

    /// Put a scope back after a scan refused to start.
    fn restore(&mut self, scope: WatchScope) {
        let now = Instant::now();
        let ready = now.checked_sub(STABLE).unwrap_or(now);
        match scope {
            WatchScope::Reconcile => self.rescan = Some(now),
            WatchScope::Paths(paths) => {
                for path in paths {
                    let stamp = scan::observe(&path);
                    self.paths.entry(path).or_insert((stamp, ready));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Overflow, wait, reconcile; returns the wait and when the pass ended.
    fn pass(pending: &mut Pending, at: Instant) -> (Duration, Instant) {
        let delay = pending.add(Event::Rescan, at).unwrap();
        let due = at + delay;
        assert!(pending.ready(at + delay / 2).is_none());
        assert!(matches!(pending.ready(due), Some(WatchScope::Reconcile)));
        let ended = due + Duration::from_secs(3);
        pending.reconciled = Some(ended);
        (delay, ended)
    }

    #[test]
    fn repeated_overflows_back_off_and_a_calm_spell_resets_them() {
        let mut pending = Pending::default();
        let mut now = Instant::now();
        let mut waits = Vec::new();
        for _ in 0..12 {
            let (delay, ended) = pass(&mut pending, now);
            waits.push(delay.as_secs());
            now = ended;
        }
        assert_eq!(waits, [2, 4, 8, 16, 32, 64, 128, 256, 512, 600, 600, 600]);
        let (delay, _) = pass(&mut pending, now + CALM);
        assert_eq!(delay, STABLE);
    }

    #[test]
    fn overflows_while_a_reconcile_is_queued_do_not_postpone_it() {
        let mut pending = Pending::default();
        let start = Instant::now();
        assert_eq!(pending.add(Event::Rescan, start), Some(STABLE));
        assert_eq!(
            pending.add(Event::Rescan, start + Duration::from_secs(1)),
            None
        );
        assert!(matches!(
            pending.ready(start + STABLE),
            Some(WatchScope::Reconcile)
        ));
    }
}
