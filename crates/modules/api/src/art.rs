//! Artwork serving (`GET` and `HEAD /api/v1/artwork/{id}`) with bounded size,
//! strong `ETag` / `304`, accurate `Cache-Control`, and a queued concurrency cap.

use crate::failures::ApiFailure;
use crate::support::{ApiError, acquire_art_permit, actor, from_failure, path_param, settings};
use std::io::Read as _;
use timbre_edge_api::params;
use timbre_edge_byteserve::if_none_match_etag;
use timbre_kernel::artwork::{Artwork, ArtworkEnricher, Image, ImageBody};
use timbre_kernel::catalog::Catalog;
use timbre_kernel::entity::{ArtHash, ArtId};
use timbre_kernel::http::{Body, Method, Request, Response};
use timbre_kernel::identity::UserName;
use timbre_kernel::playlists::Playlists;
use timbre_kernel::providers::RemoteArtwork;
use timbre_kernel::text::is_valid_id;
use timbre_kernel::{BoxFuture, Ctx, Fallible, PageRequest};

/// Upper bound on artwork bytes read from a cached thumbnail file handle.
const MAX_ART_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum playlist entries inspected when resolving `pl-<id>` cover art.
const MAX_PLAYLIST_ART_LOOKAHEAD: usize = 20;
/// Cache policy for content-addressed `al-<id>-<32-hex>` album artwork.
const IMMUTABLE_CACHE: &[u8] = b"private, max-age=31536000, immutable";
/// Cache policy for mutable artwork URLs (playlists or non-content-addressed ids).
const REVALIDATE_CACHE: &[u8] = b"private, max-age=300, must-revalidate";

/// `GET` and `HEAD /api/v1/artwork/{id}`.
pub(crate) fn artwork(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    Box::pin(async move {
        let raw_id = match path_param(&req, "id") {
            Ok(id) if is_valid_id(id, 128) => id.to_owned(),
            Ok(_) => {
                return Ok(ApiError::invalid_param("Invalid artwork id.").into_response(&ctx));
            }
            Err(err) => return Ok(err.into_response(&ctx)),
        };
        let Ok(parsed_art) = ArtId::parse(&raw_id) else {
            return Ok(ApiError::invalid_param("Invalid artwork id.").into_response(&ctx));
        };
        let size = match params::opt_u32(&req, "size") {
            Ok(Some(0)) => {
                return Ok(
                    ApiError::invalid_param("Parameter `size` must be positive.")
                        .into_response(&ctx),
                );
            }
            Ok(value) => value.map(|s| s.min(settings(&ctx).max_cover_art_size)),
            Err(err) => return Ok(ApiError::from(err).into_response(&ctx)),
        };
        let Some(permit) = acquire_art_permit(&ctx).await else {
            return Ok(from_failure(&ctx, &ApiFailure::Busy));
        };
        let user = match actor(&ctx) {
            Ok(user) => user,
            Err(err) => return Ok(err.into_response(&ctx)),
        };
        let is_head = req.method == Method::Head;
        let inm_headers: Vec<(String, Vec<u8>)> = req
            .headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("if-none-match"))
            .cloned()
            .collect();

        // Dispatch `pa~<32-hex>` to async `RemoteArtwork` independently of local
        // `Artwork` so remote covers work even when `library` is removed.
        if let ArtId::Remote(hash) = parsed_art {
            let outcome = serve_remote_art(&ctx, &hash, size, is_head, &inm_headers).await;
            drop(permit);
            return Ok(render_art_outcome(&ctx, outcome, is_head));
        }

        // Unhashed local entity ids (`al-<id>` or `tr-<id>`) resolve existing
        // cover art or enrich on demand via `ArtworkEnricher`.
        if is_enrichable_entity_art_id(&raw_id)
            && let Some(enricher) = ctx.ports().get::<dyn ArtworkEnricher>()
        {
            let outcome = serve_enriched_art(
                &ctx,
                enricher.as_ref(),
                &raw_id,
                size,
                is_head,
                &inm_headers,
            )
            .await;
            drop(permit);
            return Ok(render_art_outcome(&ctx, outcome, is_head));
        }

        let Some(artwork) = ctx.ports().get::<dyn Artwork>() else {
            return Ok(
                ApiError::unavailable("Artwork service is not available.").into_response(&ctx)
            );
        };

        let work_ctx = ctx.clone();
        let outcome = match ctx
            .blocking(move || {
                // Keep the permit alive on the worker thread until decode/read completes.
                let _permit = permit;
                load_art(
                    &work_ctx,
                    artwork.as_ref(),
                    &user,
                    &raw_id,
                    size,
                    is_head,
                    &inm_headers,
                )
            })
            .await
        {
            Ok(res) => res,
            Err(panic_failure) => return Ok(from_failure(&ctx, &*panic_failure)),
        };

        Ok(render_art_outcome(&ctx, outcome, is_head))
    })
}

fn render_art_outcome(ctx: &Ctx, outcome: Result<ArtOutcome, ApiError>, is_head: bool) -> Response {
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
        Err(err) => err.into_response(ctx),
    }
}

async fn serve_remote_art(
    ctx: &Ctx,
    hash: &ArtHash,
    size: Option<u32>,
    is_head: bool,
    inm_headers: &[(String, Vec<u8>)],
) -> Result<ArtOutcome, ApiError> {
    let remote = ctx
        .ports()
        .get::<dyn RemoteArtwork>()
        .ok_or_else(|| ApiError::unavailable("Remote artwork service is not available."))?;
    let image = remote.image(ctx, hash, size).await?;
    finish_image(image, REVALIDATE_CACHE, is_head, inm_headers)
}

async fn serve_enriched_art(
    ctx: &Ctx,
    enricher: &dyn ArtworkEnricher,
    raw_id: &str,
    size: Option<u32>,
    is_head: bool,
    inm_headers: &[(String, Vec<u8>)],
) -> Result<ArtOutcome, ApiError> {
    let Some(image) = enricher.resolve_on_demand(ctx, raw_id, size).await? else {
        return Err(ApiError::not_found("Artwork was not found."));
    };
    finish_image(image, REVALIDATE_CACHE, is_head, inm_headers)
}

fn finish_image(
    image: Image,
    cache: &'static [u8],
    is_head: bool,
    inm_headers: &[(String, Vec<u8>)],
) -> Result<ArtOutcome, ApiError> {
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

enum ArtOutcome {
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

fn load_art(
    ctx: &Ctx,
    artwork: &dyn Artwork,
    user: &UserName,
    raw_id: &str,
    size: Option<u32>,
    is_head: bool,
    inm_headers: &[(String, Vec<u8>)],
) -> Result<ArtOutcome, ApiError> {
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

/// Only `al-<digits>-<32-lowercase-hex>` and `tr-<digits>-<32-lowercase-hex>`
/// embed the original image's content hash in the URL and are safe to mark
/// `immutable`. Mutable ids (such as `pl-<id>` or unhashed ids) always revalidate.
fn is_content_hashed_art_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("al-").or_else(|| id.strip_prefix("tr-")) else {
        return false;
    };
    let Some((num, hash)) = rest.split_once('-') else {
        return false;
    };
    !num.is_empty()
        && num.bytes().all(|b| b.is_ascii_digit())
        && hash.len() == 32
        && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `id` is an unhashed local album or track artwork request (`al-<digits>`
/// or `tr-<digits>`) eligible for on-demand cover art enrichment.
fn is_enrichable_entity_art_id(id: &str) -> bool {
    let Some(num) = id.strip_prefix("al-").or_else(|| id.strip_prefix("tr-")) else {
        return false;
    };
    !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit())
}

fn map_art_lookup_err(err: Box<dyn timbre_kernel::Failure>) -> ApiError {
    if matches!(err.status(), 400 | 404) {
        ApiError::not_found("Artwork was not found.")
    } else {
        ApiError::Domain(err)
    }
}

fn resolve_art_id(
    ctx: &Ctx,
    user: &UserName,
    raw_id: &str,
) -> Result<(String, &'static [u8]), ApiError> {
    if let Some(pl_id) = raw_id.strip_prefix("pl-") {
        let playlists = ctx
            .ports()
            .get::<dyn Playlists>()
            .ok_or_else(|| ApiError::not_found("Artwork was not found."))?;
        let catalog = ctx
            .ports()
            .get::<dyn Catalog>()
            .ok_or_else(|| ApiError::not_found("Artwork was not found."))?;
        let detail = playlists
            .get(
                ctx,
                user,
                pl_id,
                PageRequest {
                    limit: MAX_PLAYLIST_ART_LOOKAHEAD,
                    cursor: None,
                },
            )
            .map_err(map_art_lookup_err)?;
        if detail.entries.items.is_empty() {
            return Err(ApiError::not_found("Artwork was not found."));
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
            .map_err(map_art_lookup_err)?;
        let art = tracks
            .items
            .into_iter()
            .find_map(|track| track.cover_art)
            .ok_or_else(|| ApiError::not_found("Artwork was not found."))?;
        return Ok((art, REVALIDATE_CACHE));
    }
    let cache = if is_content_hashed_art_id(raw_id) {
        IMMUTABLE_CACHE
    } else {
        REVALIDATE_CACHE
    };
    Ok((raw_id.to_owned(), cache))
}

fn read_image_body(body: ImageBody, is_head: bool) -> Result<(u64, Vec<u8>), ApiError> {
    match body {
        ImageBody::Bytes(data) => {
            let len = u64::try_from(data.len()).unwrap_or(u64::MAX);
            Ok((len, if is_head { Vec::new() } else { data }))
        }
        ImageBody::CacheFile(mut file) => {
            let meta_len = file
                .metadata()
                .map_err(|_| ApiFailure::MediaIo("Failed to read cached artwork metadata."))?
                .len();
            if meta_len > MAX_ART_BYTES {
                return Err(ApiFailure::MediaIo("Artwork exceeds size cap.").into());
            }
            if is_head {
                return Ok((meta_len, Vec::new()));
            }
            let mut data = Vec::new();
            (&mut file)
                .take(MAX_ART_BYTES.saturating_add(1))
                .read_to_end(&mut data)
                .map_err(|_| ApiFailure::MediaIo("Failed to read cached artwork."))?;
            let len = u64::try_from(data.len()).unwrap_or(u64::MAX);
            if len > MAX_ART_BYTES {
                return Err(ApiFailure::MediaIo("Artwork exceeds size cap.").into());
            }
            Ok((len, data))
        }
    }
}
