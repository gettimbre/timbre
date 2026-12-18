//! Stateful server-side Auto-Radio (`Autoplay`) engine implementing
//! [`timbre_kernel::radio::AutoRadio`].

mod candidates;
mod filter;
mod local;

use crate::failures::RadioFailure;
use crate::log_events::{AUTO_BATCH, AUTO_FEEDBACK, AUTO_STARTED};
use candidates::{UpstreamStation, harvest};
use filter::SessionFilter;
use local::{SeedMeta, load_seed};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use timbre_kernel::entity::{EntityKind, EntityRef};
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::{ProviderDiscovery, StationAction, StationEvent, StationRequest};
use timbre_kernel::radio::{
    AutoRadio, AutoRadioAction, AutoRadioBatch, AutoRadioEvent, AutoRadioRequest, AutoRadioTrack,
};
use timbre_kernel::{BoxFuture, Ctx, Fallible, Port, log};

const DEFAULT_BATCH_LIMIT: usize = 10;
const MAX_BATCH_LIMIT: usize = 25;
const MAX_SESSIONS: usize = 256;
const SESSION_TTL: Duration = Duration::from_hours(2);
const MAX_REMEMBERED_TRACKS: usize = 128;

struct AutoSession {
    seed: Option<SeedMeta>,
    station: Option<UpstreamStation>,
    related_cursor: Option<String>,
    filter: SessionFilter,
    emitted: HashMap<String, AutoRadioTrack>,
    last_used: Instant,
}

/// Bounded in-memory Auto-Radio session coordinator.
#[derive(Clone, Default)]
pub(crate) struct AutoRadioEngine {
    inner: Arc<AutoRadioInner>,
}

#[derive(Default)]
struct AutoRadioInner {
    sessions: Mutex<HashMap<(UserName, String), AutoSession>>,
    next_id: AtomicU64,
}

impl Port for AutoRadioEngine {}

impl AutoRadioInner {
    fn alloc_id(&self) -> String {
        let seq = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        format!("ar-{seq}")
    }

    fn insert_session(&self, user: &UserName, id: &str, session: AutoSession) {
        let now = Instant::now();
        let mut guard = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        guard.retain(|_, s| now.saturating_duration_since(s.last_used) < SESSION_TTL);
        if guard.len() >= MAX_SESSIONS
            && let Some(oldest) = guard
                .iter()
                .min_by_key(|(_, s)| s.last_used)
                .map(|(k, _)| k.clone())
        {
            guard.remove(&oldest);
        }
        guard.insert((user.clone(), id.to_owned()), session);
    }

    fn take_session(&self, user: &UserName, id: &str) -> Option<AutoSession> {
        let now = Instant::now();
        let mut guard = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let session = guard.remove(&(user.clone(), id.to_owned()))?;
        (now.saturating_duration_since(session.last_used) < SESSION_TTL).then_some(session)
    }

    async fn handle_start(
        &self,
        ctx: &Ctx,
        user: &UserName,
        req: AutoRadioRequest,
        limit: usize,
    ) -> Fallible<AutoRadioBatch> {
        let seed = match req
            .seed_track_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(id) => load_seed(ctx, user, id).await,
            None => None,
        };
        let mut filter = SessionFilter::with_seed_title(seed.as_ref().map(|s| s.title.as_str()));
        if let Some(s) = &seed {
            filter.exclude_ids([s.id.as_str()]);
        }
        filter.exclude_ids(req.queue_track_ids.iter().map(String::as_str));
        filter.exclude_ids(req.recent_track_ids.iter().map(String::as_str));

        let harvested = harvest(ctx, user, seed.as_ref(), None, None, limit).await;
        let items = filter.select_batch(harvested.candidates, limit);

        let mut emitted = HashMap::with_capacity(items.len());
        for item in &items {
            emitted.insert(item.id.clone(), item.clone());
        }
        let session_id = self.alloc_id();
        self.insert_session(
            user,
            &session_id,
            AutoSession {
                seed,
                station: harvested.station,
                related_cursor: harvested.related_cursor,
                filter,
                emitted,
                last_used: Instant::now(),
            },
        );
        log!(
            ctx,
            info,
            AUTO_STARTED,
            user = user.as_str(),
            session = session_id.as_str(),
            source = harvested.source.as_str(),
            items = u64::try_from(items.len()).unwrap_or(u64::MAX)
        );
        Ok(AutoRadioBatch {
            session_id,
            source: harvested.source,
            items,
        })
    }

    async fn handle_next(
        &self,
        ctx: &Ctx,
        user: &UserName,
        req: AutoRadioRequest,
        limit: usize,
    ) -> Fallible<AutoRadioBatch> {
        let session_id = req
            .session_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                RadioFailure::InvalidInput("Auto-Radio `next` requires a `session_id`.").boxed()
            })?
            .to_owned();
        let mut session = self
            .take_session(user, &session_id)
            .ok_or_else(|| RadioFailure::NotFound.boxed())?;
        session
            .filter
            .exclude_ids(req.queue_track_ids.iter().map(String::as_str));
        session
            .filter
            .exclude_ids(req.recent_track_ids.iter().map(String::as_str));

        let harvested = harvest(
            ctx,
            user,
            session.seed.as_ref(),
            session.station.as_ref(),
            session.related_cursor.as_deref(),
            limit,
        )
        .await;
        let items = session.filter.select_batch(harvested.candidates, limit);
        session.station = harvested.station;
        session.related_cursor = harvested.related_cursor;
        if session.emitted.len() > MAX_REMEMBERED_TRACKS {
            session.emitted.clear();
        }
        for item in &items {
            session.emitted.insert(item.id.clone(), item.clone());
        }
        session.last_used = Instant::now();
        self.insert_session(user, &session_id, session);
        log!(
            ctx,
            debug,
            AUTO_BATCH,
            user = user.as_str(),
            session = session_id.as_str(),
            source = harvested.source.as_str(),
            items = u64::try_from(items.len()).unwrap_or(u64::MAX)
        );
        Ok(AutoRadioBatch {
            session_id,
            source: harvested.source,
            items,
        })
    }

    async fn handle_feedback(
        &self,
        ctx: &Ctx,
        user: &UserName,
        req: AutoRadioRequest,
    ) -> Fallible<AutoRadioBatch> {
        let session_id = req
            .session_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                RadioFailure::InvalidInput("Auto-Radio `feedback` requires a `session_id`.").boxed()
            })?
            .to_owned();
        let event = req.event.ok_or_else(|| {
            RadioFailure::InvalidInput("Auto-Radio `feedback` requires an `event`.").boxed()
        })?;
        let mut session = self
            .take_session(user, &session_id)
            .ok_or_else(|| RadioFailure::NotFound.boxed())?;

        let track = req
            .track_id
            .as_deref()
            .and_then(|id| session.emitted.get(id))
            .cloned();
        let should_drift =
            session
                .filter
                .record_feedback(event, track.as_ref(), req.position_ms, req.duration_ms);
        if should_drift
            && let Some(tid) = req.track_id.as_deref()
            && let Some(new_seed) = load_seed(ctx, user, tid).await
        {
            session.seed = Some(new_seed);
            session.related_cursor = None;
        }
        let upstream = session.station.clone();
        session.last_used = Instant::now();
        self.insert_session(user, &session_id, session);

        // Forward listening telemetry to the upstream provider station (e.g. Yandex My Wave).
        if let Some(st) = upstream
            && let Some(tid) = req.track_id.as_deref()
            && let Ok(eref) = EntityRef::parse_wire(EntityKind::Track, tid)
            && eref.source.provider() == Some(&st.provider)
            && let Some(discovery) = ctx.ports().get::<dyn ProviderDiscovery>()
        {
            let _ = discovery
                .station(
                    ctx,
                    user,
                    StationRequest {
                        provider: st.provider,
                        action: StationAction::Feedback,
                        seed: None,
                        station: None,
                        session: Some(st.session),
                        event: Some(map_station_event(event)),
                        track: Some(eref),
                        position_ms: req.position_ms,
                    },
                )
                .await;
        }
        log!(
            ctx,
            debug,
            AUTO_FEEDBACK,
            user = user.as_str(),
            session = session_id.as_str(),
            event = event.as_str()
        );
        Ok(AutoRadioBatch {
            session_id,
            source: "feedback".to_owned(),
            items: Vec::new(),
        })
    }
}

fn map_station_event(event: AutoRadioEvent) -> StationEvent {
    match event {
        AutoRadioEvent::Started => StationEvent::Started,
        AutoRadioEvent::Finished => StationEvent::Finished,
        AutoRadioEvent::Skip => StationEvent::Skip,
        AutoRadioEvent::Like => StationEvent::Like,
        AutoRadioEvent::Dislike => StationEvent::Dislike,
    }
}

impl AutoRadio for AutoRadioEngine {
    fn step(
        &self,
        ctx: &Ctx,
        user: &UserName,
        request: AutoRadioRequest,
    ) -> BoxFuture<Fallible<AutoRadioBatch>> {
        let inner = Arc::clone(&self.inner);
        let ctx = ctx.clone();
        let user = user.clone();
        Box::pin(async move {
            let action = request.action.ok_or_else(|| {
                RadioFailure::InvalidInput("Auto-Radio request requires an `action`.").boxed()
            })?;
            let limit = request
                .limit
                .unwrap_or(DEFAULT_BATCH_LIMIT)
                .clamp(1, MAX_BATCH_LIMIT);
            match action {
                AutoRadioAction::Start => inner.handle_start(&ctx, &user, request, limit).await,
                AutoRadioAction::Next => inner.handle_next(&ctx, &user, request, limit).await,
                AutoRadioAction::Feedback => inner.handle_feedback(&ctx, &user, request).await,
            }
        })
    }
}
