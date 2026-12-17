//! Auto-Radio (`POST /api/v1/radio/auto`) HTTP endpoint.

use crate::support::{ApiError, actor, async_scoped_response};
use std::sync::Arc;
use timbre_edge_api::envelope::{json_ok, parse_json_body};
use timbre_edge_api::model_radio::{AutoRadioRequestWire, auto_radio_batch_wire};
use timbre_kernel::http::{Request, Response};
use timbre_kernel::radio::{AutoRadio, AutoRadioAction, AutoRadioEvent, AutoRadioRequest};
use timbre_kernel::{BoxFuture, Ctx, Fallible};

const MAX_EXCLUSION_IDS: usize = 256;

fn auto_radio(ctx: &Ctx) -> Result<Arc<dyn AutoRadio>, ApiError> {
    ctx.ports()
        .get::<dyn AutoRadio>()
        .ok_or_else(|| ApiError::unavailable("Auto-Radio service is not available."))
}

fn parse_request(body: AutoRadioRequestWire) -> Result<AutoRadioRequest, ApiError> {
    let action = AutoRadioAction::parse(body.action.as_str())
        .ok_or_else(|| ApiError::invalid_param("Unknown Auto-Radio action."))?;
    let event = match body.event.as_deref() {
        None => None,
        Some(raw) => Some(
            AutoRadioEvent::parse(raw)
                .ok_or_else(|| ApiError::invalid_param("Unknown Auto-Radio event."))?,
        ),
    };
    if body.queue_track_ids.len() > MAX_EXCLUSION_IDS
        || body.recent_track_ids.len() > MAX_EXCLUSION_IDS
    {
        return Err(ApiError::invalid_param(
            "Too many queue or recent track ids in Auto-Radio request.",
        ));
    }
    Ok(AutoRadioRequest {
        action: Some(action),
        seed_track_id: body.seed_track_id.filter(|s| !s.trim().is_empty()),
        session_id: body.session_id.filter(|s| !s.trim().is_empty()),
        queue_track_ids: body.queue_track_ids,
        recent_track_ids: body.recent_track_ids,
        limit: body.limit,
        event,
        track_id: body.track_id.filter(|s| !s.trim().is_empty()),
        position_ms: body.position_ms,
        duration_ms: body.duration_ms,
    })
}

/// `POST /api/v1/radio/auto`.
pub(crate) fn step(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    async_scoped_response(ctx, req, false, |ctx, req| async move {
        let user = actor(&ctx)?;
        let body: AutoRadioRequestWire = parse_json_body(&req)?;
        let request = parse_request(body)?;
        let batch = auto_radio(&ctx)?.step(&ctx, &user, request).await?;
        Ok(json_ok(&auto_radio_batch_wire(batch)))
    })
}
