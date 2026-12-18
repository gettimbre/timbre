//! Activity, favorites, ratings, play queue, and bookmark endpoints.

use crate::entities::{item_kind_to_entity_kind, materialize_remote_ids, transient_retention};
use crate::support::{
    ApiError, actor, async_scoped_response, client_label, cursor_for_offset, path_param,
    run_blocking, scoped_blocking_response,
};
use timbre_edge_api::convert::{bookmark_wire, page_wire, parse_item_kind, play_queue_wire};
use timbre_edge_api::envelope::{json_ok, no_content, parse_json_body};
use timbre_edge_api::model_activity::{
    NowPlayingRequest, PlayQueueResponseWire, SaveBookmarkRequest, SavePlayQueueRequest,
    ScrobbleRequest, SetRatingRequest,
};
use timbre_edge_api::params;
use timbre_edge_api::time::from_unix_ms;
use timbre_kernel::activity::{Activity, SaveBookmark, SavePlayQueue, Scrobble};
use timbre_kernel::artwork::ArtworkEnricher;
use timbre_kernel::entity::{EntityKind, Retention};
use timbre_kernel::http::{Request, Response};
use timbre_kernel::text::clean_label;
use timbre_kernel::{BoxFuture, Ctx, Fallible, MAX_PAGE_LIMIT, PageRequest};

fn resolve_client(req: &Request, override_client: Option<&str>) -> Result<String, ApiError> {
    match override_client {
        Some(raw) => clean_label(raw, 64)
            .map(str::to_owned)
            .ok_or_else(|| ApiError::invalid_param("Invalid `client` label.")),
        None => Ok(client_label(req)),
    }
}

/// `POST /api/v1/activity/now-playing`.
pub(crate) fn now_playing(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    async_scoped_response(ctx, req, false, |ctx, req| async move {
        let user = actor(&ctx)?;
        let activity = ctx
            .ports()
            .get::<dyn Activity>()
            .ok_or_else(|| ApiError::unavailable("Activity service is not available."))?;
        let body: NowPlayingRequest = parse_json_body(&req)?;
        let client = resolve_client(&req, body.client.as_deref())?;
        let _ = body.position_ms;
        if !body.track_id.contains('~')
            && let Some(enricher) = ctx.ports().get::<dyn ArtworkEnricher>()
        {
            enricher.enqueue_track(&ctx, &body.track_id);
        }
        materialize_remote_ids(
            &ctx,
            &user,
            EntityKind::Track,
            &[body.track_id.as_str()],
            transient_retention(),
        )
        .await?;
        let work_ctx = ctx.clone();
        run_blocking(&ctx, move || {
            activity.scrobble(
                &work_ctx,
                &user,
                &Scrobble {
                    track: &body.track_id,
                    client: &client,
                    at: None,
                    submission: false,
                    op_id: None,
                },
            )?;
            Ok(no_content())
        })
        .await
    })
}

/// `POST /api/v1/activity/scrobble`.
pub(crate) fn scrobble(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    async_scoped_response(ctx, req, false, |ctx, req| async move {
        let user = actor(&ctx)?;
        let activity = ctx
            .ports()
            .get::<dyn Activity>()
            .ok_or_else(|| ApiError::unavailable("Activity service is not available."))?;
        let body: ScrobbleRequest = parse_json_body(&req)?;
        let client = resolve_client(&req, body.client.as_deref())?;
        let at = match body.played_at_ms {
            Some(ms) => Some(
                from_unix_ms(ms)
                    .ok_or_else(|| ApiError::invalid_param("Invalid `played_at_ms` timestamp."))?,
            ),
            None => None,
        };
        materialize_remote_ids(
            &ctx,
            &user,
            EntityKind::Track,
            &[body.track_id.as_str()],
            transient_retention(),
        )
        .await?;
        let work_ctx = ctx.clone();
        run_blocking(&ctx, move || {
            activity.scrobble(
                &work_ctx,
                &user,
                &Scrobble {
                    track: &body.track_id,
                    client: &client,
                    at,
                    submission: true,
                    op_id: body.op_id.as_deref(),
                },
            )?;
            Ok(no_content())
        })
        .await
    })
}

/// `PUT /api/v1/favorites/{kind}/{id}`.
pub(crate) fn add_favorite(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    toggle_favorite(ctx, req, true)
}

/// `DELETE /api/v1/favorites/{kind}/{id}`.
pub(crate) fn remove_favorite(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    toggle_favorite(ctx, req, false)
}

fn toggle_favorite(ctx: Ctx, req: Request, star: bool) -> BoxFuture<Fallible<Response>> {
    async_scoped_response(ctx, req, false, move |ctx, req| async move {
        let user = actor(&ctx)?;
        let activity = ctx
            .ports()
            .get::<dyn Activity>()
            .ok_or_else(|| ApiError::unavailable("Activity service is not available."))?;
        let kind_raw = path_param(&req, "kind")?;
        let kind = parse_item_kind(kind_raw).ok_or_else(|| {
            ApiError::invalid_param("Path `kind` must be track, album, or artist.")
        })?;
        let id = path_param(&req, "id")?.to_owned();
        if star {
            materialize_remote_ids(
                &ctx,
                &user,
                item_kind_to_entity_kind(kind),
                &[id.as_str()],
                Retention::Durable,
            )
            .await?;
        }
        let work_ctx = ctx.clone();
        run_blocking(&ctx, move || {
            if star {
                activity.star(&work_ctx, &user, kind, &[id.as_str()])?;
            } else {
                activity.unstar(&work_ctx, &user, kind, &[id.as_str()])?;
            }
            Ok(no_content())
        })
        .await
    })
}

/// `PUT /api/v1/ratings/{kind}/{id}`.
pub(crate) fn set_rating(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    async_scoped_response(ctx, req, false, |ctx, req| async move {
        let user = actor(&ctx)?;
        let activity = ctx
            .ports()
            .get::<dyn Activity>()
            .ok_or_else(|| ApiError::unavailable("Activity service is not available."))?;
        let kind_raw = path_param(&req, "kind")?;
        let kind = parse_item_kind(kind_raw).ok_or_else(|| {
            ApiError::invalid_param("Path `kind` must be track, album, or artist.")
        })?;
        let id = path_param(&req, "id")?.to_owned();
        let body: SetRatingRequest = parse_json_body(&req)?;
        if !(1..=5).contains(&body.rating) {
            return Err(ApiError::invalid_param(
                "Field `rating` must be between 1 and 5.",
            ));
        }
        materialize_remote_ids(
            &ctx,
            &user,
            item_kind_to_entity_kind(kind),
            &[id.as_str()],
            Retention::Durable,
        )
        .await?;
        let work_ctx = ctx.clone();
        run_blocking(&ctx, move || {
            activity.set_rating(&work_ctx, &user, kind, &id, body.rating)?;
            Ok(no_content())
        })
        .await
    })
}

/// `DELETE /api/v1/ratings/{kind}/{id}`.
pub(crate) fn delete_rating(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    scoped_blocking_response(ctx, req, false, |ctx, req| {
        let user = actor(ctx)?;
        let activity = ctx
            .ports()
            .get::<dyn Activity>()
            .ok_or_else(|| ApiError::unavailable("Activity service is not available."))?;
        let kind_raw = path_param(req, "kind")?;
        let kind = parse_item_kind(kind_raw).ok_or_else(|| {
            ApiError::invalid_param("Path `kind` must be track, album, or artist.")
        })?;
        let id = path_param(req, "id")?;
        activity.set_rating(ctx, &user, kind, id, 0)?;
        Ok(no_content())
    })
}

/// `GET /api/v1/play-queue`.
pub(crate) fn get_play_queue(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    scoped_blocking_response(ctx, req, true, |ctx, _req| {
        let user = actor(ctx)?;
        let activity = ctx
            .ports()
            .get::<dyn Activity>()
            .ok_or_else(|| ApiError::unavailable("Activity service is not available."))?;
        let queue = activity.play_queue(ctx, &user)?.map(play_queue_wire);
        Ok(json_ok(&PlayQueueResponseWire { queue }))
    })
}

/// `PUT /api/v1/play-queue`.
pub(crate) fn save_play_queue(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    async_scoped_response(ctx, req, false, |ctx, req| async move {
        let user = actor(&ctx)?;
        let activity = ctx
            .ports()
            .get::<dyn Activity>()
            .ok_or_else(|| ApiError::unavailable("Activity service is not available."))?;
        let body: SavePlayQueueRequest = parse_json_body(&req)?;
        let changed_by = resolve_client(&req, body.client.as_deref())?;
        let refs: Vec<&str> = body.track_ids.iter().map(String::as_str).collect();
        materialize_remote_ids(&ctx, &user, EntityKind::Track, &refs, transient_retention())
            .await?;
        let work_ctx = ctx.clone();
        run_blocking(&ctx, move || {
            let tracks: Vec<&str> = body.track_ids.iter().map(String::as_str).collect();
            activity.save_play_queue(
                &work_ctx,
                &user,
                &SavePlayQueue {
                    tracks: &tracks,
                    current_index: body.current_index,
                    position_ms: body.position_ms,
                    changed_by: &changed_by,
                },
            )?;
            Ok(no_content())
        })
        .await
    })
}

/// `DELETE /api/v1/play-queue`.
pub(crate) fn delete_play_queue(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    scoped_blocking_response(ctx, req, false, |ctx, req| {
        let user = actor(ctx)?;
        let activity = ctx
            .ports()
            .get::<dyn Activity>()
            .ok_or_else(|| ApiError::unavailable("Activity service is not available."))?;
        let changed_by = client_label(req);
        activity.save_play_queue(
            ctx,
            &user,
            &SavePlayQueue {
                tracks: &[],
                current_index: None,
                position_ms: 0,
                changed_by: &changed_by,
            },
        )?;
        Ok(no_content())
    })
}

/// `GET /api/v1/bookmarks`.
pub(crate) fn list_bookmarks(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    scoped_blocking_response(ctx, req, true, |ctx, req| {
        let user = actor(ctx)?;
        let activity = ctx
            .ports()
            .get::<dyn Activity>()
            .ok_or_else(|| ApiError::unavailable("Activity service is not available."))?;
        let (offset, limit) = params::page_params(req, MAX_PAGE_LIMIT)?;
        let cursor = cursor_for_offset(offset);
        let page = activity.bookmarks(
            ctx,
            &user,
            PageRequest {
                limit,
                cursor: cursor.as_ref(),
            },
        )?;
        Ok(json_ok(&page_wire(page, offset, limit, bookmark_wire)))
    })
}

/// `PUT /api/v1/bookmarks/{track_id}`.
pub(crate) fn save_bookmark(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    async_scoped_response(ctx, req, false, |ctx, req| async move {
        let user = actor(&ctx)?;
        let activity = ctx
            .ports()
            .get::<dyn Activity>()
            .ok_or_else(|| ApiError::unavailable("Activity service is not available."))?;
        let track_id = path_param(&req, "track_id")?.to_owned();
        let body: SaveBookmarkRequest = parse_json_body(&req)?;
        materialize_remote_ids(
            &ctx,
            &user,
            EntityKind::Track,
            &[track_id.as_str()],
            Retention::Durable,
        )
        .await?;
        let work_ctx = ctx.clone();
        run_blocking(&ctx, move || {
            activity.save_bookmark(
                &work_ctx,
                &user,
                &SaveBookmark {
                    track: &track_id,
                    position_ms: body.position_ms,
                    comment: body.comment.as_deref(),
                },
            )?;
            Ok(no_content())
        })
        .await
    })
}

/// `DELETE /api/v1/bookmarks/{track_id}`.
pub(crate) fn delete_bookmark(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    scoped_blocking_response(ctx, req, false, |ctx, req| {
        let user = actor(ctx)?;
        let activity = ctx
            .ports()
            .get::<dyn Activity>()
            .ok_or_else(|| ApiError::unavailable("Activity service is not available."))?;
        let track_id = path_param(req, "track_id")?;
        activity.delete_bookmark(ctx, &user, track_id)?;
        Ok(no_content())
    })
}
