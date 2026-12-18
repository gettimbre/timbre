//! Cover artwork endpoint (`getCoverArt`) with bounded size, `ETag` 304
//! validation, private-playlist authorization, and a queued concurrency cap.

use crate::failures::SubsonicFailure;
use crate::support::{acquire_art_permit, actor, from_failure, missing, settings, unavailable};
use crate::{remote, remote_art};
use std::io::Read as _;
use timbre_edge_byteserve::if_none_match_etag;
use timbre_edge_subsonic::error;
use timbre_edge_subsonic::format::{respond_error, respond_error_status};
use timbre_edge_subsonic::ids::{self, EntityRef};
use timbre_edge_subsonic::params;
use timbre_kernel::artwork::{Artwork, ArtworkEnricher, ImageBody};
use timbre_kernel::catalog::Catalog;
use timbre_kernel::folders::{Folders, Versioned};
use timbre_kernel::http::{Body, Method, Request, Response};
use timbre_kernel::identity::UserName;
use timbre_kernel::library_tree::{FolderEntry, LibraryFile};
use timbre_kernel::playlists::Playlists;
use timbre_kernel::{BoxFuture, Ctx, Fallible, MAX_PAGE_LIMIT, PageRequest};

/// Upper bound on artwork bytes read from a cached thumbnail file handle.
const MAX_ART_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum playlist entries inspected when resolving `pl-<id>` cover art.
const MAX_PLAYLIST_ART_LOOKAHEAD: usize = 20;
/// Cache policy for content-hashed `al-<id>-<32-hex>` album artwork ids.
const HASHED_CACHE: &[u8] = b"private, max-age=86400";
/// Cache policy for mutable artwork ids (`pl-*`, `fd-*`, entity ids).
const REVALIDATE_CACHE: &[u8] = b"private, max-age=300, must-revalidate";

pub(crate) fn get_cover_art(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    Box::pin(async move {
        let ctx = remote::scoped(ctx);
        let Some(raw_id) = params::required_str(&req, "id").map(str::to_owned) else {
            return Ok(missing(&ctx, &req, "Required parameter `id` is missing."));
        };
        let Ok(size) = params::opt_u32(&req, "size") else {
            return Ok(missing(&ctx, &req, "Invalid `size` parameter."));
        };
        if size == Some(0) {
            return Ok(missing(&ctx, &req, "Parameter `size` must be positive."));
        }
        // Ultrasonic asks 2400 for its full-screen player. Thumbnails never
        // upscale, so a clamped request costs what the cap itself does.
        let cap = settings(&ctx).max_cover_art_size;
        let size = size.map(|s| s.min(cap));
        let Some(permit) = acquire_art_permit(&ctx).await else {
            return Ok(respond_error_status(
                &ctx,
                &req,
                503,
                error::GENERIC,
                "Cover art service is temporarily busy.",
            ));
        };
        let user = actor(&ctx);
        let is_head = req.method == Method::Head;
        let inm_headers: Vec<(String, Vec<u8>)> = req
            .headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("if-none-match"))
            .cloned()
            .collect();
        // Remote covers need no library, so they are served before the
        // `Artwork` port is required.
        if let Some(art) = remote_art::parse(&raw_id).filter(|_| remote::federated(&ctx)) {
            let outcome = remote_art::load(&ctx, &art, size, is_head, &inm_headers).await;
            drop(permit);
            return Ok(render_art_outcome(&ctx, &req, is_head, outcome));
        }
        let Some(artwork) = ctx.ports().get::<dyn Artwork>() else {
            return Ok(unavailable(&ctx, &req));
        };

        let work_ctx = ctx.clone();
        let raw_for_blocking = raw_id.clone();
        let inm_for_blocking = inm_headers.clone();
        let outcome = ctx
            .blocking(move || {
                // Keep the permit attached to the blocking thread until decode finishes
                // so disconnecting clients cannot bypass the concurrency cap.
                let _permit = permit;
                load_art(
                    &work_ctx,
                    artwork.as_ref(),
                    user.as_ref(),
                    &raw_for_blocking,
                    size,
                    is_head,
                    &inm_for_blocking,
                )
            })
            .await?;

        let outcome = match outcome {
            Err(ArtErr::NotFound)
                if matches!(
                    ids::parse_entity(&raw_id),
                    Some(EntityRef::Album(_) | EntityRef::Track(_))
                ) =>
            {
                if let Some(enricher) = ctx.ports().get::<dyn ArtworkEnricher>() {
                    match enricher.resolve_on_demand(&ctx, &raw_id, size).await {
                        Ok(Some(image)) => {
                            let etag = format!("\"{}\"", image.etag);
                            if if_none_match_etag(&inm_headers, &image.etag) {
                                Ok(ArtOutcome::NotModified {
                                    etag,
                                    cache: REVALIDATE_CACHE,
                                })
                            } else {
                                read_image_body(image.body, is_head).map(|(len, bytes)| {
                                    ArtOutcome::Found {
                                        mime: image.mime,
                                        etag,
                                        cache: REVALIDATE_CACHE,
                                        len,
                                        bytes,
                                    }
                                })
                            }
                        }
                        Ok(None) => Err(ArtErr::NotFound),
                        Err(err) => Err(ArtErr::Failure(err)),
                    }
                } else {
                    Err(ArtErr::NotFound)
                }
            }
            other => other,
        };

        Ok(render_art_outcome(&ctx, &req, is_head, outcome))
    })
}

fn load_art(
    ctx: &Ctx,
    artwork: &dyn Artwork,
    user: Option<&UserName>,
    raw_id: &str,
    size: Option<u32>,
    is_head: bool,
    inm_headers: &[(String, Vec<u8>)],
) -> Result<ArtOutcome, ArtErr> {
    let (art_id, cache) = resolve_art_id(ctx, user, raw_id)?;
    let image = artwork.image(ctx, &art_id, size)?;
    let etag = format!("\"{}\"", image.etag);
    if if_none_match_etag(inm_headers, &image.etag) {
        return Ok(ArtOutcome::NotModified { etag, cache });
    }
    let (len, bytes) = read_image_body(image.body, is_head)?;
    Ok(ArtOutcome::Found {
        mime: image.mime,
        etag,
        cache,
        len,
        bytes,
    })
}

pub(crate) fn read_image_body(body: ImageBody, is_head: bool) -> Result<(u64, Vec<u8>), ArtErr> {
    match body {
        ImageBody::Bytes(data) => {
            let len = u64::try_from(data.len()).unwrap_or(u64::MAX);
            Ok((len, if is_head { Vec::new() } else { data }))
        }
        ImageBody::CacheFile(mut file) => {
            let meta_len = file
                .metadata()
                .map_err(|_| {
                    SubsonicFailure::MediaIo("Failed to read cached artwork metadata.").boxed()
                })?
                .len();
            if meta_len > MAX_ART_BYTES {
                return Err(SubsonicFailure::MediaIo("Artwork exceeds size cap.")
                    .boxed()
                    .into());
            }
            if is_head {
                return Ok((meta_len, Vec::new()));
            }
            let mut data = Vec::new();
            (&mut file)
                .take(MAX_ART_BYTES.saturating_add(1))
                .read_to_end(&mut data)
                .map_err(|_| SubsonicFailure::MediaIo("Failed to read cached artwork.").boxed())?;
            let len = u64::try_from(data.len()).unwrap_or(u64::MAX);
            if len > MAX_ART_BYTES {
                return Err(SubsonicFailure::MediaIo("Artwork exceeds size cap.")
                    .boxed()
                    .into());
            }
            Ok((len, data))
        }
    }
}

fn render_art_outcome(
    ctx: &Ctx,
    req: &Request,
    is_head: bool,
    outcome: Result<ArtOutcome, ArtErr>,
) -> Response {
    match outcome {
        Ok(ArtOutcome::NotModified { etag, cache }) => Response::new(304)
            .with_header("etag", etag.as_bytes())
            .with_header("cache-control", cache)
            .with_header("x-content-type-options", b"nosniff"),
        Ok(ArtOutcome::Found {
            mime,
            etag,
            cache,
            len,
            bytes,
        }) => {
            let len_text = len.to_string();
            let mut resp = Response::new(200)
                .with_header("content-type", mime.as_bytes())
                .with_header("etag", etag.as_bytes())
                .with_header("cache-control", cache)
                .with_header("x-content-type-options", b"nosniff");
            if is_head {
                resp = resp.with_header("content-length", len_text.as_bytes());
            } else {
                resp = resp.with_body(Body::Bytes(bytes));
            }
            resp
        }
        Err(ArtErr::NotFound) => {
            respond_error(ctx, req, error::NOT_FOUND, "Cover art was not found.")
        }
        Err(ArtErr::Failure(failure)) => from_failure(ctx, req, &*failure),
    }
}

pub(crate) enum ArtOutcome {
    NotModified {
        etag: String,
        cache: &'static [u8],
    },
    Found {
        mime: String,
        etag: String,
        cache: &'static [u8],
        len: u64,
        bytes: Vec<u8>,
    },
}

pub(crate) enum ArtErr {
    NotFound,
    Failure(Box<dyn timbre_kernel::Failure>),
}

impl From<Box<dyn timbre_kernel::Failure>> for ArtErr {
    fn from(f: Box<dyn timbre_kernel::Failure>) -> Self {
        Self::Failure(f)
    }
}

fn resolve_art_id(
    ctx: &Ctx,
    user: Option<&UserName>,
    raw_id: &str,
) -> Result<(String, &'static [u8]), ArtErr> {
    if ids::is_art_id(raw_id) {
        return Ok((raw_id.to_owned(), HASHED_CACHE));
    }
    if let Some(pl_id) = raw_id.strip_prefix("pl-") {
        let Some(actor) = user else {
            return Err(ArtErr::NotFound);
        };
        let Some(playlists) = ctx.ports().get::<dyn Playlists>() else {
            return Err(ArtErr::NotFound);
        };
        let Some(catalog) = ctx.ports().get::<dyn Catalog>() else {
            return Err(ArtErr::NotFound);
        };
        let detail = playlists
            .get(
                ctx,
                actor,
                pl_id,
                PageRequest {
                    limit: MAX_PLAYLIST_ART_LOOKAHEAD,
                    cursor: None,
                },
            )
            .map_err(|_| ArtErr::NotFound)?;
        if detail.entries.items.is_empty() {
            return Err(ArtErr::NotFound);
        }
        let ids: Vec<&str> = detail.entries.items.iter().map(String::as_str).collect();
        let tracks = catalog
            .tracks(
                ctx,
                &ids,
                PageRequest {
                    limit: ids.len(),
                    cursor: None,
                },
            )
            .map_err(|_| ArtErr::NotFound)?;
        let art = tracks
            .items
            .into_iter()
            .find_map(|track| track.cover_art)
            .ok_or(ArtErr::NotFound)?;
        return Ok((art, REVALIDATE_CACHE));
    }
    let Some(catalog) = ctx.ports().get::<dyn Catalog>() else {
        return Err(ArtErr::NotFound);
    };
    if let Some(folder_id) = ids::parse_folder(raw_id) {
        return folder_art(ctx, catalog.as_ref(), folder_id).map(|id| (id, REVALIDATE_CACHE));
    }
    let page = PageRequest {
        limit: 1,
        cursor: None,
    };
    let art = match ids::parse_entity(raw_id) {
        Some(EntityRef::Album(id)) => catalog
            .album(ctx, id, page)
            .ok()
            .and_then(|d| d.album.cover_art)
            .ok_or(ArtErr::NotFound),
        Some(EntityRef::Track(id)) => catalog
            .track(ctx, id)
            .ok()
            .and_then(|t| t.cover_art)
            .ok_or(ArtErr::NotFound),
        Some(EntityRef::Artist(id)) => catalog
            .artist(ctx, id, page)
            .ok()
            .and_then(|d| d.artist.cover_art)
            .ok_or(ArtErr::NotFound),
        None => Err(ArtErr::NotFound),
    }?;
    Ok((art, REVALIDATE_CACHE))
}

/// A folder shows the art of its first audio file, as `getMusicDirectory`
/// children carry `coverArt=fd-<id>`; a folder of folders has none.
fn folder_art(ctx: &Ctx, catalog: &dyn Catalog, folder_id: &str) -> Result<String, ArtErr> {
    let folders = ctx.ports().get::<dyn Folders>().ok_or(ArtErr::NotFound)?;
    let page = PageRequest {
        limit: MAX_PAGE_LIMIT,
        cursor: None,
    };
    let Ok(Versioned::Changed { value: folder, .. }) = folders.folder(ctx, folder_id, None, page)
    else {
        return Err(ArtErr::NotFound);
    };
    let track_id = folder
        .children
        .items
        .iter()
        .find_map(|entry| match entry {
            FolderEntry::File {
                kind: LibraryFile::Audio { track_id },
                ..
            } => Some(track_id.as_str()),
            _ => None,
        })
        .ok_or(ArtErr::NotFound)?;
    catalog
        .track(ctx, track_id)
        .ok()
        .and_then(|t| t.cover_art)
        .ok_or(ArtErr::NotFound)
}
