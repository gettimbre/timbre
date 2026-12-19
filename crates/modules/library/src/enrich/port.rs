//! `ArtworkEnricher` port implementation and Priority 2 linked provider lookup.

use super::store::CommitEnriched;
use super::targets::{EnrichTarget, TargetKind};
use super::{EnrichOutcome, disk, preview_cover_id, resolve_target, store, targets};
use crate::Library;
use crate::config::shared_db;
use crate::log_events::ART_ENRICH_FAILED;
use std::io::Read as _;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
use timbre_edge_coverart::{MAX_IMAGE_BYTES, validate_and_encode_image};
use timbre_kernel::artwork::{Artwork as _, ArtworkEnricher, Image, ImageBody};
use timbre_kernel::entities::Entities;
use timbre_kernel::entity::ArtId;
use timbre_kernel::providers::RemoteArtwork;
use timbre_kernel::{BoxFuture, Ctx, Fallible, Port, log};

/// Maximum concurrent background enrichments triggered by playback.
const MAX_BG_INFLIGHT: usize = 2;

/// Priority 2: reuse remote provider artwork from a linked canonical entity.
pub(super) async fn try_provider_art(
    ctx: &Ctx,
    target: &EnrichTarget,
    lookup_key: &str,
    max_cache_bytes: u64,
    dry_run: bool,
) -> Fallible<Option<EnrichOutcome>> {
    let Some(track_id) = target.sample_track_id else {
        return Ok(None);
    };
    let Some(user) = ctx.principal().map(|p| p.user().clone()) else {
        return Ok(None);
    };
    let (Some(entities), Some(remote_art)) = (
        ctx.ports().get::<dyn Entities>(),
        ctx.ports().get::<dyn RemoteArtwork>(),
    ) else {
        return Ok(None);
    };
    let tid_str = track_id.to_string();
    let e_ctx = ctx.clone();
    let linked = ctx
        .blocking(move || entities.linked_art_id(&e_ctx, &user, &tid_str))
        .await??;
    let Some(raw_art_id) = linked else {
        return Ok(None);
    };
    let Ok(ArtId::Remote(hash)) = ArtId::parse(&raw_art_id) else {
        return Ok(None);
    };
    let Ok(image) = remote_art.image(ctx, &hash, None).await else {
        return Ok(None);
    };
    let Some(raw_bytes) = read_body(image.body) else {
        return Ok(None);
    };
    let Ok(validated) = validate_and_encode_image(ctx, "provider", Some(&image.mime), &raw_bytes)
    else {
        return Ok(None);
    };
    let cover_art = if dry_run {
        preview_cover_id(&target.kind, &validated.hash)
    } else {
        let c_ctx = ctx.clone();
        let kind_c = target.kind.clone();
        let key_c = lookup_key.to_owned();
        let bytes_len = u64::try_from(validated.bytes.len()).unwrap_or(u64::MAX);
        ctx.blocking(move || {
            let shared = shared_db(&c_ctx)?;
            let db = shared.get(&c_ctx)?;
            let file_name = disk::write_original(db.path(), &validated.hash, &validated.bytes)?;
            store::commit_enriched(
                db,
                &CommitEnriched {
                    target: &kind_c,
                    lookup_key: &key_c,
                    hash: &validated.hash,
                    provider: "provider",
                    source_url: None,
                    file_name: &file_name,
                    bytes_len,
                    width: validated.width,
                    height: validated.height,
                    max_cache_bytes,
                },
            )
        })
        .await??
    };
    Ok(Some(EnrichOutcome::Enriched {
        cover_art,
        source: "provider".to_owned(),
    }))
}

fn read_body(body: ImageBody) -> Option<Vec<u8>> {
    match body {
        ImageBody::Bytes(bytes) => Some(bytes),
        ImageBody::CacheFile(file) => {
            let cap = u64::try_from(MAX_IMAGE_BYTES).unwrap_or(u64::MAX);
            let mut bytes = Vec::new();
            file.take(cap.saturating_add(1))
                .read_to_end(&mut bytes)
                .ok()?;
            (bytes.len() <= MAX_IMAGE_BYTES).then_some(bytes)
        }
    }
}

fn parse_entity_art_id(raw: &str) -> Option<TargetKind> {
    if let Some(rest) = raw.strip_prefix("al-") {
        let album_id = rest.parse::<i64>().ok()?;
        return Some(TargetKind::Album { album_id });
    }
    if let Some(rest) = raw.strip_prefix("tr-") {
        let track_id = rest.parse::<i64>().ok()?;
        return Some(TargetKind::Track { track_id });
    }
    None
}

struct BgGuard {
    library: Arc<Library>,
    track_id: i64,
}

impl Drop for BgGuard {
    fn drop(&mut self) {
        self.library
            .enrich
            .bg_inflight
            .fetch_sub(1, Ordering::AcqRel);
        self.library
            .enrich
            .bg_queued
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.track_id);
    }
}

/// Shared `Arc<Library>` adapter registered as `dyn ArtworkEnricher`.
pub(crate) struct LibraryEnricher(pub(crate) Arc<Library>);

impl Port for LibraryEnricher {}

impl ArtworkEnricher for LibraryEnricher {
    fn resolve_on_demand(
        &self,
        ctx: &Ctx,
        raw_id: &str,
        size: Option<u32>,
    ) -> BoxFuture<Fallible<Option<Image>>> {
        let lib = Arc::clone(&self.0);
        let ctx = ctx.clone();
        let raw_id = raw_id.to_owned();
        Box::pin(async move {
            lib.require_read(&ctx)?;
            let Some(kind) = parse_entity_art_id(&raw_id) else {
                return Ok(None);
            };
            let settings = Arc::clone(crate::settings(lib.as_ref())?);
            let load_ctx = ctx.clone();
            let target = ctx
                .blocking(move || {
                    let shared = shared_db(&load_ctx)?;
                    let db = shared.get(&load_ctx)?;
                    match kind {
                        TargetKind::Album { album_id } => targets::load_album_target(db, album_id),
                        TargetKind::Track { track_id } => targets::load_track_target(db, track_id),
                    }
                })
                .await??;
            let Some(target) = target else {
                return Ok(None);
            };
            let art_id = if let Some(existing) =
                target.existing_cover.clone().filter(|c| !c.is_empty())
            {
                Some(existing)
            } else if settings.enrich_enabled() {
                match resolve_target(&lib.enrich, &ctx, &settings, target, false, false, true).await
                {
                    Ok(
                        EnrichOutcome::Enriched { cover_art, .. }
                        | EnrichOutcome::FromCache { cover_art },
                    ) => Some(cover_art),
                    Ok(_) => None,
                    Err(err) => {
                        log!(
                            ctx,
                            warn,
                            ART_ENRICH_FAILED,
                            target = raw_id.as_str(),
                            code = err.code().as_str()
                        );
                        None
                    }
                }
            } else {
                None
            };
            let Some(art_id) = art_id else {
                return Ok(None);
            };
            let img_ctx = ctx.clone();
            let lib_img = Arc::clone(&lib);
            let image = ctx
                .blocking(move || lib_img.image(&img_ctx, &art_id, size))
                .await??;
            Ok(Some(image))
        })
    }

    fn enqueue_track(&self, ctx: &Ctx, track_id: &str) {
        let Ok(track_num) = track_id.parse::<i64>() else {
            return;
        };
        let Ok(settings) = crate::settings(self.0.as_ref()) else {
            return;
        };
        if !settings.enrich_enabled() {
            return;
        }
        let settings = Arc::clone(settings);
        {
            let mut queued = self
                .0
                .enrich
                .bg_queued
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if queued.contains(&track_num) {
                return;
            }
            if self.0.enrich.bg_inflight.load(Ordering::Acquire) >= MAX_BG_INFLIGHT {
                return;
            }
            queued.insert(track_num);
            self.0.enrich.bg_inflight.fetch_add(1, Ordering::AcqRel);
        }
        let lib = Arc::clone(&self.0);
        let bg_ctx = ctx.clone();
        ctx.spawn(Box::pin(async move {
            let _guard = BgGuard {
                library: Arc::clone(&lib),
                track_id: track_num,
            };
            let load_ctx = bg_ctx.clone();
            let loaded = bg_ctx
                .blocking(move || {
                    let shared = shared_db(&load_ctx)?;
                    let db = shared.get(&load_ctx)?;
                    targets::load_track_target(db, track_num)
                })
                .await;
            let Ok(Ok(Some(target))) = loaded else {
                return;
            };
            if target
                .existing_cover
                .as_deref()
                .is_some_and(|c| !c.is_empty())
            {
                return;
            }
            if let Err(err) =
                resolve_target(&lib.enrich, &bg_ctx, &settings, target, false, false, true).await
            {
                log!(
                    bg_ctx,
                    warn,
                    ART_ENRICH_FAILED,
                    target = track_num,
                    code = err.code().as_str()
                );
            }
        }));
    }
}
