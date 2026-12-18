//! Catalog browsing, lyrics, genres, and search endpoints.

use crate::support::{ApiError, actor, blocking_response, cursor_for_offset, path_param};
use timbre_edge_api::convert::{album_wire, artist_wire, genre_wire, page_wire, track_wire};
use timbre_edge_api::envelope::json_ok;
use timbre_edge_api::model::PageWire;
use timbre_edge_api::model_catalog::{AlbumDetailWire, ArtistDetailWire, SearchWire};
use timbre_edge_api::params;
use timbre_kernel::activity::{Activity, AlbumActivityList};
use timbre_kernel::catalog::{AlbumOrder, Catalog, SearchWindow, SearchWindows};
use timbre_kernel::http::{Request, Response};
use timbre_kernel::{BoxFuture, Ctx, Fallible, MAX_PAGE_LIMIT, PageRequest};

const DEFAULT_BROWSE_LIMIT: usize = 50;
const DEFAULT_SEARCH_LIMIT: usize = 20;

/// `GET /api/v1/albums`.
pub(crate) fn albums(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    blocking_response(ctx, req, |ctx, req| {
        let user = actor(ctx)?;
        let catalog = ctx
            .ports()
            .get::<dyn Catalog>()
            .ok_or_else(|| ApiError::unavailable("Catalog service is not available."))?;
        let (offset, limit) = params::page_params(req, DEFAULT_BROWSE_LIMIT)?;
        let cursor = cursor_for_offset(offset);
        let page_req = PageRequest {
            limit,
            cursor: cursor.as_ref(),
        };

        let sort = params::opt_str(req, "sort")?;
        let genre = params::bounded_str(req, "genre")?.filter(|g| !g.is_empty());
        let from_year = params::opt_u32(req, "from_year")?;
        let to_year = params::opt_u32(req, "to_year")?;
        let artist_id = params::opt_str(req, "artist_id")?;
        let starred = params::opt_bool(req, "starred")?;

        if let Some(artist) = artist_id {
            if sort.is_some()
                || genre.is_some()
                || from_year.is_some()
                || to_year.is_some()
                || starred.is_some()
            {
                return Err(ApiError::invalid_param(
                    "Parameter `artist_id` cannot be combined with other album filters.",
                ));
            }
            let detail = catalog.artist(ctx, artist, page_req)?;
            return Ok(json_ok(&page_wire(
                detail.albums,
                offset,
                limit,
                album_wire,
            )));
        }

        let activity_list = match (starred, sort) {
            (Some(true), None | Some("starred")) | (None, Some("starred")) => {
                Some(AlbumActivityList::Starred)
            }
            (Some(true), Some(_)) | (Some(false), Some("starred")) => {
                return Err(ApiError::invalid_param(
                    "Conflicting `starred` and `sort` parameters.",
                ));
            }
            (None | Some(false), Some("frequent")) => Some(AlbumActivityList::Frequent),
            (None | Some(false), Some("recent")) => Some(AlbumActivityList::Recent),
            (None | Some(false), Some("highest")) => Some(AlbumActivityList::Highest),
            _ => None,
        };

        if let Some(list) = activity_list {
            if genre.is_some() || from_year.is_some() || to_year.is_some() {
                return Err(ApiError::invalid_param(
                    "Activity album lists cannot be combined with genre or year filters.",
                ));
            }
            let activity = ctx
                .ports()
                .get::<dyn Activity>()
                .ok_or_else(|| ApiError::unavailable("Activity service is not available."))?;
            let act_page = activity.albums(ctx, &user, list, page_req)?;
            let has_more = act_page.next.is_some();
            let next_cursor = act_page.next.map(|c| c.as_str().to_owned());
            let id_refs: Vec<&str> = act_page.items.iter().map(String::as_str).collect();
            let items = if id_refs.is_empty() {
                Vec::new()
            } else {
                catalog
                    .albums_by_ids(
                        ctx,
                        &id_refs,
                        PageRequest {
                            limit: id_refs.len(),
                            cursor: None,
                        },
                    )?
                    .items
                    .into_iter()
                    .map(album_wire)
                    .collect()
            };
            return Ok(json_ok(&PageWire {
                items,
                offset,
                limit,
                has_more,
                next_cursor,
            }));
        }

        let order = resolve_album_order(sort, genre, from_year, to_year)?;
        let page = catalog.albums(ctx, order, page_req)?;
        Ok(json_ok(&page_wire(page, offset, limit, album_wire)))
    })
}

fn resolve_album_order<'a>(
    sort: Option<&str>,
    genre: Option<&'a str>,
    from_year: Option<u32>,
    to_year: Option<u32>,
) -> Result<AlbumOrder<'a>, ApiError> {
    let has_year = from_year.is_some() || to_year.is_some();
    if genre.is_some() && has_year {
        return Err(ApiError::invalid_param(
            "Parameters `genre` and year bounds cannot be combined.",
        ));
    }
    match sort {
        None | Some("genre") if genre.is_some() => {
            let name = genre.ok_or_else(|| {
                ApiError::invalid_param("Query parameter `genre` is required for `sort=genre`.")
            })?;
            Ok(AlbumOrder::Genre(name))
        }
        Some("genre") => Err(ApiError::invalid_param(
            "Query parameter `genre` is required for `sort=genre`.",
        )),
        None | Some("year") if has_year => Ok(AlbumOrder::Year {
            from: from_year.unwrap_or(0),
            to: to_year.unwrap_or(9999),
        }),
        Some("year") if genre.is_none() => Ok(AlbumOrder::Year { from: 0, to: 9999 }),
        None => Ok(AlbumOrder::Name),
        Some("name") if genre.is_none() && !has_year => Ok(AlbumOrder::Name),
        Some("newest") if genre.is_none() && !has_year => Ok(AlbumOrder::Newest),
        Some("artist") if genre.is_none() && !has_year => Ok(AlbumOrder::Artist),
        Some("random") if genre.is_none() && !has_year => Ok(AlbumOrder::Random),
        Some("name" | "newest" | "artist" | "random" | "year") => Err(ApiError::invalid_param(
            "Requested `sort` cannot be combined with `genre` or year filters.",
        )),
        Some(_) => Err(ApiError::invalid_param("Unknown `sort` parameter.")),
    }
}

/// `GET /api/v1/albums/{id}`.
pub(crate) fn album(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    blocking_response(ctx, req, |ctx, req| {
        let catalog = ctx
            .ports()
            .get::<dyn Catalog>()
            .ok_or_else(|| ApiError::unavailable("Catalog service is not available."))?;
        let id = path_param(req, "id")?;
        let (offset, limit) = params::page_params(req, MAX_PAGE_LIMIT)?;
        let cursor = cursor_for_offset(offset);
        let detail = catalog.album(
            ctx,
            id,
            PageRequest {
                limit,
                cursor: cursor.as_ref(),
            },
        )?;
        Ok(json_ok(&AlbumDetailWire {
            album: album_wire(detail.album),
            tracks: page_wire(detail.tracks, offset, limit, track_wire),
        }))
    })
}

/// `GET /api/v1/artists`.
pub(crate) fn artists(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    blocking_response(ctx, req, |ctx, req| {
        let catalog = ctx
            .ports()
            .get::<dyn Catalog>()
            .ok_or_else(|| ApiError::unavailable("Catalog service is not available."))?;
        let (offset, limit) = params::page_params(req, DEFAULT_BROWSE_LIMIT)?;
        let cursor = cursor_for_offset(offset);
        let page = catalog.artists(
            ctx,
            PageRequest {
                limit,
                cursor: cursor.as_ref(),
            },
        )?;
        Ok(json_ok(&page_wire(page, offset, limit, artist_wire)))
    })
}

/// `GET /api/v1/artists/{id}`.
pub(crate) fn artist(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    blocking_response(ctx, req, |ctx, req| {
        let catalog = ctx
            .ports()
            .get::<dyn Catalog>()
            .ok_or_else(|| ApiError::unavailable("Catalog service is not available."))?;
        let id = path_param(req, "id")?;
        let (offset, limit) = params::page_params(req, MAX_PAGE_LIMIT)?;
        let cursor = cursor_for_offset(offset);
        let detail = catalog.artist(
            ctx,
            id,
            PageRequest {
                limit,
                cursor: cursor.as_ref(),
            },
        )?;
        Ok(json_ok(&ArtistDetailWire {
            artist: artist_wire(detail.artist),
            albums: page_wire(detail.albums, offset, limit, album_wire),
        }))
    })
}

/// `GET /api/v1/artists/{id}/tracks`.
pub(crate) fn artist_tracks(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    blocking_response(ctx, req, |ctx, req| {
        let catalog = ctx
            .ports()
            .get::<dyn Catalog>()
            .ok_or_else(|| ApiError::unavailable("Catalog service is not available."))?;
        let id = path_param(req, "id")?;
        let (offset, limit) = params::page_params(req, DEFAULT_BROWSE_LIMIT)?;
        let cursor = cursor_for_offset(offset);
        let page = catalog.artist_tracks(
            ctx,
            id,
            PageRequest {
                limit,
                cursor: cursor.as_ref(),
            },
        )?;
        Ok(json_ok(&page_wire(page, offset, limit, track_wire)))
    })
}

/// `GET /api/v1/tracks/{id}`.
pub(crate) fn track(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    blocking_response(ctx, req, |ctx, req| {
        let catalog = ctx
            .ports()
            .get::<dyn Catalog>()
            .ok_or_else(|| ApiError::unavailable("Catalog service is not available."))?;
        let id = path_param(req, "id")?;
        let item = catalog.track(ctx, id)?;
        Ok(json_ok(&track_wire(item)))
    })
}

/// `GET /api/v1/genres`.
pub(crate) fn genres(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    blocking_response(ctx, req, |ctx, req| {
        let catalog = ctx
            .ports()
            .get::<dyn Catalog>()
            .ok_or_else(|| ApiError::unavailable("Catalog service is not available."))?;
        let (offset, limit) = params::page_params(req, MAX_PAGE_LIMIT)?;
        let cursor = cursor_for_offset(offset);
        let page = catalog.genres(
            ctx,
            PageRequest {
                limit,
                cursor: cursor.as_ref(),
            },
        )?;
        Ok(json_ok(&page_wire(page, offset, limit, genre_wire)))
    })
}

/// `GET /api/v1/search`.
pub(crate) fn search(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    blocking_response(ctx, req, |ctx, req| {
        let catalog = ctx
            .ports()
            .get::<dyn Catalog>()
            .ok_or_else(|| ApiError::unavailable("Catalog service is not available."))?;
        let query = params::bounded_str(req, "q")?.unwrap_or("");
        let artist_limit = search_limit(req, "artist_limit")?;
        let album_limit = search_limit(req, "album_limit")?;
        let track_limit = search_limit(req, "track_limit")?;
        let artist_offset = params::opt_usize(req, "artist_offset")?.unwrap_or(0);
        let album_offset = params::opt_usize(req, "album_offset")?.unwrap_or(0);
        let track_offset = params::opt_usize(req, "track_offset")?.unwrap_or(0);

        let results = catalog.search(
            ctx,
            query,
            SearchWindows {
                artists: SearchWindow {
                    count: artist_limit,
                    offset: artist_offset,
                },
                albums: SearchWindow {
                    count: album_limit,
                    offset: album_offset,
                },
                tracks: SearchWindow {
                    count: track_limit,
                    offset: track_offset,
                },
            },
        )?;

        Ok(json_ok(&SearchWire {
            artists: page_wire(results.artists, artist_offset, artist_limit, artist_wire),
            albums: page_wire(results.albums, album_offset, album_limit, album_wire),
            tracks: page_wire(results.tracks, track_offset, track_limit, track_wire),
        }))
    })
}

fn search_limit(req: &Request, key: &str) -> Result<usize, ApiError> {
    let limit = params::opt_usize(req, key)?.unwrap_or(DEFAULT_SEARCH_LIMIT);
    if limit > MAX_PAGE_LIMIT {
        return Err(ApiError::invalid_param(
            "Search limit exceeds maximum page size.",
        ));
    }
    Ok(limit)
}
