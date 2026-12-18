//! Provider discovery endpoints: album and artist pages, related tracks,
//! stations, mixes, likes and playlist edits on the provider account.

use crate::support::{ApiError, actor, async_scoped_response, cursor_for_offset, path_param};
use std::sync::Arc;
use timbre_edge_api::envelope::{json_ok, no_content, parse_json_body};
use timbre_edge_api::model::PageWire;
use timbre_edge_api::model_meta::{
    PlaylistTracksWire, StationRequestWire, album_page_wire, artist_page_wire, station_batch_wire,
};
use timbre_edge_api::model_mixes::{mix_feed_wire, mixes_wire};
use timbre_edge_api::model_providers::provider_item_wire;
use timbre_edge_api::params;
use timbre_kernel::entity::{EntityKind, EntityRef, ProviderId};
use timbre_kernel::http::{Request, Response};
use timbre_kernel::providers::{
    LibraryWrite, ProviderDiscovery, StationAction, StationEvent, StationRequest,
};
use timbre_kernel::{BoxFuture, Ctx, Fallible, PageRequest};

const DEFAULT_RELATED_PAGE: usize = 50;
const MAX_PLAYLIST_EDIT: usize = 500;

fn discovery(ctx: &Ctx) -> Result<Arc<dyn ProviderDiscovery>, ApiError> {
    ctx.ports()
        .get::<dyn ProviderDiscovery>()
        .ok_or_else(|| ApiError::unavailable("External providers service is not available."))
}

fn provider_param(req: &Request) -> Result<ProviderId, ApiError> {
    ProviderId::parse(path_param(req, "provider")?)
        .map_err(|_| ApiError::invalid_param("Invalid provider identifier."))
}

/// Accept either a full wire id (`demo~t.1`) of `provider` or its bare native id.
pub(crate) fn remote_ref(
    provider: &ProviderId,
    raw: &str,
    kind: EntityKind,
) -> Result<EntityRef, ApiError> {
    let parsed = if raw.contains('~') {
        EntityRef::parse_wire(kind, raw)
            .ok()
            .filter(|r| r.source.provider() == Some(provider))
    } else {
        EntityRef::remote(provider.clone(), kind, raw).ok()
    };
    parsed.ok_or_else(|| ApiError::invalid_param("Invalid provider item identifier."))
}

/// Optional `?kind=` naming one entity kind.
pub(crate) fn kind_param(req: &Request, default: EntityKind) -> Result<EntityKind, ApiError> {
    match params::bounded_str(req, "kind")? {
        None => Ok(default),
        Some(raw) => EntityKind::from_label(raw)
            .ok_or_else(|| ApiError::invalid_param("Unknown entity kind.")),
    }
}

fn path_ref(req: &Request, provider: &ProviderId, kind: EntityKind) -> Result<EntityRef, ApiError> {
    remote_ref(provider, path_param(req, "id")?, kind)
}

/// `GET /api/v1/providers/{provider}/albums/{id}`.
pub(crate) fn album(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    async_scoped_response(ctx, req, false, |ctx, req| async move {
        let user = actor(&ctx)?;
        let provider = provider_param(&req)?;
        let album = path_ref(&req, &provider, EntityKind::Album)?;
        let page = discovery(&ctx)?.album(&ctx, &user, album).await?;
        Ok(json_ok(&album_page_wire(page)))
    })
}

/// `GET /api/v1/providers/{provider}/artists/{id}`.
pub(crate) fn artist(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    async_scoped_response(ctx, req, false, |ctx, req| async move {
        let user = actor(&ctx)?;
        let provider = provider_param(&req)?;
        let artist = path_ref(&req, &provider, EntityKind::Artist)?;
        let page = discovery(&ctx)?.artist(&ctx, &user, artist).await?;
        Ok(json_ok(&artist_page_wire(page)))
    })
}

/// `GET /api/v1/providers/{provider}/related/{id}`.
pub(crate) fn related(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    async_scoped_response(ctx, req, false, |ctx, req| async move {
        let user = actor(&ctx)?;
        let provider = provider_param(&req)?;
        let seed = path_ref(&req, &provider, kind_param(&req, EntityKind::Track)?)?;
        let (offset, limit) = params::page_params(&req, DEFAULT_RELATED_PAGE)?;
        let cursor = cursor_for_offset(offset);
        let page_req = PageRequest {
            limit,
            cursor: cursor.as_ref(),
        };
        let page = discovery(&ctx)?
            .related(&ctx, &user, seed, page_req)
            .await?;
        let next_cursor = page.next.map(|c| c.as_str().to_owned());
        Ok(json_ok(&PageWire {
            has_more: next_cursor.is_some(),
            items: page
                .items
                .into_iter()
                .map(provider_item_wire)
                .collect::<Vec<_>>(),
            offset,
            limit,
            next_cursor,
        }))
    })
}

fn station_request(
    provider: ProviderId,
    body: StationRequestWire,
) -> Result<StationRequest, ApiError> {
    let action = match body.action.as_str() {
        "start" => StationAction::Start,
        "next" => StationAction::Next,
        "feedback" => StationAction::Feedback,
        _ => return Err(ApiError::invalid_param("Unknown station action.")),
    };
    let event = match body.event.as_deref() {
        None => None,
        Some(raw) => Some(
            StationEvent::parse(raw)
                .ok_or_else(|| ApiError::invalid_param("Unknown station event."))?,
        ),
    };
    let seed_kind = match body.seed_kind.as_deref() {
        None => EntityKind::Track,
        Some(raw) => EntityKind::from_label(raw)
            .ok_or_else(|| ApiError::invalid_param("Unknown entity kind."))?,
    };
    let seed = body
        .seed
        .as_deref()
        .map(|raw| remote_ref(&provider, raw, seed_kind))
        .transpose()?;
    let station = body
        .station
        .as_deref()
        .map(|raw| remote_ref(&provider, raw, EntityKind::Playlist))
        .transpose()?;
    let track = body
        .track
        .as_deref()
        .map(|raw| remote_ref(&provider, raw, EntityKind::Track))
        .transpose()?;
    Ok(StationRequest {
        provider,
        action,
        seed,
        station,
        session: body.session.filter(|s| !s.is_empty()),
        event,
        track,
        position_ms: body.position_ms,
    })
}

/// `POST /api/v1/providers/{provider}/station`.
pub(crate) fn station(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    async_scoped_response(ctx, req, false, |ctx, req| async move {
        let user = actor(&ctx)?;
        let provider = provider_param(&req)?;
        let body: StationRequestWire = parse_json_body(&req)?;
        let request = station_request(provider, body)?;
        let batch = discovery(&ctx)?.station(&ctx, &user, request).await?;
        Ok(json_ok(&station_batch_wire(batch)))
    })
}

/// `GET /api/v1/providers/{provider}/mixes`.
pub(crate) fn mixes(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    async_scoped_response(ctx, req, false, |ctx, req| async move {
        let user = actor(&ctx)?;
        let provider = provider_param(&req)?;
        let list = discovery(&ctx)?.mixes(&ctx, &user, &provider).await?;
        Ok(json_ok(&mixes_wire(list)))
    })
}

/// `GET /api/v1/mixes`.
pub(crate) fn mix_feed(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    async_scoped_response(ctx, req, false, |ctx, _req| async move {
        let user = actor(&ctx)?;
        let sections = discovery(&ctx)?.mix_feed(&ctx, &user).await?;
        Ok(json_ok(&mix_feed_wire(sections)))
    })
}

fn like(ctx: Ctx, req: Request, liked: bool) -> BoxFuture<Fallible<Response>> {
    async_scoped_response(ctx, req, false, move |ctx, req| async move {
        let user = actor(&ctx)?;
        let provider = provider_param(&req)?;
        let target = path_ref(&req, &provider, kind_param(&req, EntityKind::Track)?)?;
        discovery(&ctx)?
            .write(&ctx, &user, &provider, LibraryWrite::Like { target, liked })
            .await?;
        Ok(no_content())
    })
}

/// `PUT /api/v1/providers/{provider}/likes/{id}`.
pub(crate) fn like_put(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    like(ctx, req, true)
}

/// `DELETE /api/v1/providers/{provider}/likes/{id}`.
pub(crate) fn like_delete(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    like(ctx, req, false)
}

fn playlist_tracks(ctx: Ctx, req: Request, add: bool) -> BoxFuture<Fallible<Response>> {
    async_scoped_response(ctx, req, false, move |ctx, req| async move {
        let user = actor(&ctx)?;
        let provider = provider_param(&req)?;
        let playlist = path_ref(&req, &provider, EntityKind::Playlist)?;
        let body: PlaylistTracksWire = parse_json_body(&req)?;
        if body.track_ids.is_empty() || body.track_ids.len() > MAX_PLAYLIST_EDIT {
            return Err(ApiError::invalid_param(
                "`track_ids` must list between 1 and 500 tracks.",
            ));
        }
        let tracks = body
            .track_ids
            .iter()
            .map(|raw| remote_ref(&provider, raw, EntityKind::Track))
            .collect::<Result<Vec<_>, _>>()?;
        let change = LibraryWrite::PlaylistTracks {
            playlist,
            tracks,
            add,
        };
        discovery(&ctx)?
            .write(&ctx, &user, &provider, change)
            .await?;
        Ok(no_content())
    })
}

/// `POST /api/v1/providers/{provider}/playlists/{id}/tracks`.
pub(crate) fn playlist_add(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    playlist_tracks(ctx, req, true)
}

/// `DELETE /api/v1/providers/{provider}/playlists/{id}/tracks`.
pub(crate) fn playlist_remove(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    playlist_tracks(ctx, req, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(station: &str) -> Result<StationRequest, ApiError> {
        let body = StationRequestWire {
            action: "start".to_owned(),
            seed: None,
            seed_kind: None,
            station: Some(station.to_owned()),
            session: None,
            event: None,
            track: None,
            position_ms: None,
        };
        station_request(ProviderId::parse("alpha").expect("provider"), body)
    }

    #[test]
    fn station_body_carries_a_feed_id_of_the_same_provider_only() {
        let Ok(own) = start("alpha~st.focus") else {
            panic!("own station refused");
        };
        assert_eq!(
            own.station.map(|s| s.encode_wire()).as_deref(),
            Some("alpha~st.focus")
        );
        assert!(own.seed.is_none());
        assert!(start("beta~st.focus").is_err());
    }
}
