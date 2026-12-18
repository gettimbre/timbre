//! Synced-first lyrics enrichment port implementation (`LyricsEnricher`):
//! 1) Local embedded (`SYLT`/`USLT`) and sidecar `.lrc` (immediate if synced)
//! 2) Origin provider (`ProviderDiscovery::lyrics`, for remote tracks)
//! 3) Ready, non-open-circuit lyrics providers (`apple` -> `yandex` -> `tidal` -> `ytm`)
//! 4) LRCLIB (`synced` preferred over `plain`)
//! 5) `NetEase` Cloud Music (synced LRC fallback)

mod cascade;
mod match_item;
mod providers_search;
mod store;

use crate::Library;
use crate::config::{LyricsResolverOverride, Settings, shared_db};
use crate::enrich::flight::SingleFlight;
use crate::{media, views};
use cascade::{FlightResult, load_provider_statuses, run_enriched};
use match_item::{
    ProviderLyricsOutcome, TrackMeta, has_synced, load_remote_meta, order_synced_first,
};
use providers_search::try_origin_provider;
use std::sync::{Arc, OnceLock};
use timbre_edge_lyrics::{LyricsQuery, LyricsResolver, ResolverConfig};
use timbre_kernel::catalog::{Lyrics, TrackKey, normalize_key};
use timbre_kernel::entity::EntityRef;
use timbre_kernel::identity::UserName;
use timbre_kernel::lyrics::LyricsEnricher;
use timbre_kernel::page::Window;
use timbre_kernel::providers::ProviderDiscovery;
use timbre_kernel::{BoxFuture, Ctx, Fallible, MAX_PAGE_LIMIT, PageRequest, Port};

/// Shared enrichment coordinator owned by `Library`.
#[derive(Default)]
pub(crate) struct LyricsEnricherState {
    resolver: OnceLock<Arc<LyricsResolver>>,
    flight: SingleFlight<String, FlightResult>,
}

impl LyricsEnricherState {
    fn resolver(&self, ctx: &Ctx, settings: &Settings) -> Fallible<Arc<LyricsResolver>> {
        if let Some(override_cfg) = ctx.resource::<LyricsResolverOverride>() {
            return Ok(Arc::new(LyricsResolver::new(override_cfg.0.clone())?));
        }
        if let Some(existing) = self.resolver.get() {
            return Ok(Arc::clone(existing));
        }
        let cfg = ResolverConfig {
            netease_enabled: settings.enrich_lyrics_netease,
            ..ResolverConfig::default()
        };
        let created = Arc::new(LyricsResolver::new(cfg)?);
        let _ = self.resolver.set(Arc::clone(&created));
        Ok(self.resolver.get().map_or(created, Arc::clone))
    }
}

/// Shared `Arc<Library>` adapter registered as `dyn LyricsEnricher`.
pub(crate) struct LibraryLyricsEnricher(pub(crate) Arc<Library>);

impl Port for LibraryLyricsEnricher {}

impl LyricsEnricher for LibraryLyricsEnricher {
    fn resolve_local(
        &self,
        ctx: &Ctx,
        user: Option<&UserName>,
        track_id: &str,
    ) -> BoxFuture<Fallible<Vec<Lyrics>>> {
        let lib = Arc::clone(&self.0);
        let ctx = ctx.clone();
        let user = user.cloned();
        let track_id = track_id.to_owned();
        Box::pin(async move {
            lib.require_read(&ctx)?;
            let settings = Arc::clone(crate::settings(lib.as_ref())?);
            let tid = crate::store::id(&track_id)?;

            let load_ctx = ctx.clone();
            let (meta, local) = ctx
                .blocking(move || load_local_track_and_lyrics(&load_ctx, tid))
                .await??;
            if has_synced(&local) {
                return Ok(order_synced_first(local));
            }
            if !settings.lyrics_enrich_enabled() {
                return Ok(local);
            }

            let Some(query) = query_from_meta(&meta) else {
                return Ok(local);
            };
            let Some(lookup_key) = query.lookup_key() else {
                return Ok(local);
            };
            let result = run_enriched(
                &lib.lyrics_enrich,
                &ctx,
                &settings,
                user.as_ref(),
                None,
                &meta,
                query,
                lookup_key,
                !local.is_empty(),
            )
            .await?;

            if result.synced {
                Ok(result.lyrics)
            } else if !local.is_empty() {
                Ok(local)
            } else {
                Ok(result.lyrics)
            }
        })
    }

    fn resolve_remote(
        &self,
        ctx: &Ctx,
        user: &UserName,
        track: EntityRef,
    ) -> BoxFuture<Fallible<Vec<Lyrics>>> {
        let lib = Arc::clone(&self.0);
        let ctx = ctx.clone();
        let user = user.clone();
        Box::pin(async move {
            let settings = Arc::clone(crate::settings(lib.as_ref())?);
            if !settings.lyrics_enrich_enabled() {
                return raw_origin_lyrics(&ctx, &user, track).await;
            }
            let statuses = load_provider_statuses(&ctx, &user).await;
            let meta = load_remote_meta(&ctx, &user, &track, &statuses).await;
            let Some(meta) = meta else {
                return match try_origin_provider(&ctx, &user, &track, &statuses).await {
                    ProviderLyricsOutcome::Synced { lyrics, .. }
                    | ProviderLyricsOutcome::Plain { lyrics, .. } => Ok(lyrics),
                    ProviderLyricsOutcome::Miss {
                        fatal_if_unmatched: Some(err),
                        ..
                    } => Err(err),
                    ProviderLyricsOutcome::Miss { .. } => Ok(Vec::new()),
                };
            };
            let query = query_from_meta(&meta);
            let lookup_key = query
                .as_ref()
                .and_then(LyricsQuery::lookup_key)
                .unwrap_or_else(|| format!("track:{}", track.encode_wire()));
            let Some(query) = query else {
                return raw_origin_lyrics(&ctx, &user, track).await;
            };
            let result = run_enriched(
                &lib.lyrics_enrich,
                &ctx,
                &settings,
                Some(&user),
                Some(&track),
                &meta,
                query,
                lookup_key,
                false,
            )
            .await?;
            Ok(result.lyrics)
        })
    }
}

fn load_local_track_and_lyrics(ctx: &Ctx, track_id: i64) -> Fallible<(TrackMeta, Vec<Lyrics>)> {
    let shared = shared_db(ctx)?;
    let db = shared.get(ctx)?;
    db.read(|sql| {
        let track = views::track(sql, track_id)?;
        let source = views::source(sql, track_id)?;
        let mut all_lyrics = Vec::new();
        let mut cursor = None;
        for _ in 0..16 {
            let win = Window::new(PageRequest {
                limit: MAX_PAGE_LIMIT,
                cursor: cursor.as_ref(),
            })?;
            let page = media::lyrics(sql, track_id, source.properties, win)?;
            all_lyrics.extend(page.items);
            cursor = page.next;
            if cursor.is_none() {
                break;
            }
        }
        let duration_ms = u64::try_from(track.duration.as_millis())
            .ok()
            .filter(|&d| d > 0);
        let isrc: Vec<String> = track
            .isrc
            .iter()
            .filter_map(|raw| normalize_key(TrackKey::Isrc, raw))
            .collect();
        let meta = TrackMeta {
            artist: track.display_artist,
            title: track.title,
            album: (!track.album.trim().is_empty()).then_some(track.album),
            duration_ms,
            isrc,
        };
        Ok((meta, all_lyrics))
    })
}

fn query_from_meta(meta: &TrackMeta) -> Option<LyricsQuery> {
    if meta.title.trim().is_empty() {
        return None;
    }
    Some(LyricsQuery {
        artist: meta.artist.clone(),
        title: meta.title.clone(),
        album: meta.album.clone(),
        duration_ms: meta.duration_ms,
    })
}

async fn raw_origin_lyrics(ctx: &Ctx, user: &UserName, track: EntityRef) -> Fallible<Vec<Lyrics>> {
    let Some(discovery) = ctx.ports().get::<dyn ProviderDiscovery>() else {
        return Ok(Vec::new());
    };
    discovery.lyrics(ctx, user, track).await
}
