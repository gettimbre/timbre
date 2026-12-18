//! Synced-first track lyrics endpoint (`GET /api/v1/tracks/{id}/lyrics`)
//! supporting both local library tracks and remote provider tracks.

use crate::support::{ApiError, actor, async_scoped_response, path_param};
use timbre_edge_api::convert::lyrics_wire;
use timbre_edge_api::envelope::json_ok;
use timbre_edge_api::model_catalog::LyricsListWire;
use timbre_kernel::catalog::Catalog;
use timbre_kernel::entity::{EntityKind, EntityRef};
use timbre_kernel::http::{Request, Response};
use timbre_kernel::lyrics::LyricsEnricher;
use timbre_kernel::providers::ProviderDiscovery;
use timbre_kernel::{BoxFuture, Ctx, Fallible, MAX_PAGE_LIMIT, PageRequest};

const MAX_LYRICS_PAGES: usize = 16;

/// `GET /api/v1/tracks/{id}/lyrics`; resolves local and remote (`provider~native`)
/// tracks through [`LyricsEnricher`] when registered, falling back cleanly to
/// raw [`Catalog`] or [`ProviderDiscovery`] when absent.
pub(crate) fn track_lyrics(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    if path_param(&req, "id").is_ok_and(|id| id.contains('~')) {
        return remote_lyrics(ctx, req);
    }
    async_scoped_response(ctx, req, false, |ctx, req| async move {
        let id = path_param(&req, "id")?.to_owned();
        if let Some(enricher) = ctx.ports().get::<dyn LyricsEnricher>() {
            let user = ctx.principal().map(|p| p.user().clone());
            let lyrics = enricher.resolve_local(&ctx, user.as_ref(), &id).await?;
            return Ok(json_ok(&LyricsListWire {
                lyrics: lyrics.into_iter().map(lyrics_wire).collect(),
            }));
        }
        let catalog = ctx
            .ports()
            .get::<dyn Catalog>()
            .ok_or_else(|| ApiError::unavailable("Catalog service is not available."))?;
        let work_ctx = ctx.clone();
        let lyrics = ctx
            .blocking(move || {
                let mut out = Vec::new();
                let mut cursor = None;
                for _ in 0..MAX_LYRICS_PAGES {
                    let page = catalog.lyrics(
                        &work_ctx,
                        &id,
                        PageRequest {
                            limit: MAX_PAGE_LIMIT,
                            cursor: cursor.as_ref(),
                        },
                    )?;
                    out.extend(page.items.into_iter().map(lyrics_wire));
                    cursor = page.next;
                    if cursor.is_none() {
                        break;
                    }
                }
                Ok::<_, Box<dyn timbre_kernel::Failure>>(out)
            })
            .await??;
        Ok(json_ok(&LyricsListWire { lyrics }))
    })
}

fn remote_lyrics(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    async_scoped_response(ctx, req, false, |ctx, req| async move {
        let user = actor(&ctx)?;
        let track = EntityRef::parse_wire(EntityKind::Track, path_param(&req, "id")?)
            .ok()
            .filter(|r| !r.is_local())
            .ok_or_else(|| ApiError::invalid_param("Invalid track identifier."))?;
        if let Some(enricher) = ctx.ports().get::<dyn LyricsEnricher>() {
            let lyrics = enricher.resolve_remote(&ctx, &user, track).await?;
            return Ok(json_ok(&LyricsListWire {
                lyrics: lyrics.into_iter().map(lyrics_wire).collect(),
            }));
        }
        let discovery = ctx
            .ports()
            .get::<dyn ProviderDiscovery>()
            .ok_or_else(|| ApiError::unavailable("External providers service is not available."))?;
        let lyrics = discovery.lyrics(&ctx, &user, track).await?;
        Ok(json_ok(&LyricsListWire {
            lyrics: lyrics.into_iter().map(lyrics_wire).collect(),
        }))
    })
}
