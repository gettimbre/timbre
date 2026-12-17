//! Unified deduplicated search endpoint (`GET /api/v1/search/unified`).
//!
//! Defaults to `source=all`, fanning out across the local library, user
//! favorites, and all connected providers via [`UnifiedSearch`]. When the
//! `providers` module is absent, `source=all` and `source=library` still serve
//! local catalog and favorites results gracefully.

use crate::support::{ApiError, actor, run_blocking};
use std::collections::HashSet;
use std::time::{Duration, Instant};
use timbre_edge_api::envelope::json_ok;
use timbre_edge_api::model_unified_search::unified_search_wire;
use timbre_edge_api::params;
use timbre_kernel::activity::{Activity, ItemKind};
use timbre_kernel::catalog::{Catalog, SearchWindow, SearchWindows, Track};
use timbre_kernel::entity::{ArtistCreditRef, Delivery, EntityKind, EntityMeta, ProviderId};
use timbre_kernel::http::{Request, Response};
use timbre_kernel::providers::{
    LIBRARY_SOURCE, QualityTier, SourceQuality, UnifiedSearch, UnifiedSearchItem,
    UnifiedSearchRequest, UnifiedSearchResponse, UnifiedSearchScope, UnifiedSource,
    UnifiedSourceState, UnifiedSourceStatus,
};
use timbre_kernel::{BoxFuture, Ctx, Fallible, MAX_PAGE_LIMIT};

const DEFAULT_UNIFIED_LIMIT: usize = 30;
const LOSSLESS_EXTS: &[&str] = &[
    "flac", "alac", "wav", "aiff", "aif", "pcm", "wv", "ape", "dsd",
];

/// `GET /api/v1/search/unified`.
pub(crate) fn search(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    Box::pin(async move {
        let user = match actor(&ctx) {
            Ok(user) => user,
            Err(err) => return Ok(err.into_response(&ctx)),
        };
        let query = match params::bounded_str(&req, "q") {
            Ok(Some(q)) if !q.trim().is_empty() => q.trim().to_owned(),
            Ok(_) => {
                return Ok(
                    ApiError::invalid_param("Query parameter `q` is required.").into_response(&ctx)
                );
            }
            Err(err) => return Ok(ApiError::from(err).into_response(&ctx)),
        };
        let scope = match parse_scope(&req) {
            Ok(s) => s,
            Err(err) => return Ok(err.into_response(&ctx)),
        };
        let kinds = match parse_kinds(&req) {
            Ok(k) => k,
            Err(err) => return Ok(err.into_response(&ctx)),
        };
        let limit = match parse_limit(&req) {
            Ok(l) => l,
            Err(err) => return Ok(err.into_response(&ctx)),
        };
        let provider_timeout = match params::opt_u64(&req, "timeout_ms") {
            Ok(Some(0)) => {
                return Ok(ApiError::invalid_param(
                    "Query parameter `timeout_ms` must be positive.",
                )
                .into_response(&ctx));
            }
            Ok(ms) => ms.map(Duration::from_millis),
            Err(err) => return Ok(ApiError::from(err).into_response(&ctx)),
        };

        if let Some(unified) = ctx.ports().get::<dyn UnifiedSearch>() {
            let request = UnifiedSearchRequest {
                query,
                scope,
                kinds,
                limit,
                provider_timeout,
            };
            return match unified.unified_search(&ctx, &user, request).await {
                Ok(resp) => Ok(json_ok(&unified_search_wire(resp))),
                Err(err) => Ok(ApiError::Domain(err).into_response(&ctx)),
            };
        }

        // Graceful fallback when the `providers` module is not compiled/registered.
        if matches!(scope, UnifiedSearchScope::Provider(_)) {
            return Ok(
                ApiError::unavailable("External providers service is not available.")
                    .into_response(&ctx),
            );
        }
        let work_ctx = ctx.clone();
        let work_user = user.clone();
        let resp = run_blocking(&ctx, move || {
            fallback_local_search(&work_ctx, &work_user, &query, &scope, &kinds, limit)
        })
        .await;
        match resp {
            Ok(data) => Ok(json_ok(&unified_search_wire(data))),
            Err(err) => Ok(err.into_response(&ctx)),
        }
    })
}

fn parse_scope(req: &Request) -> Result<UnifiedSearchScope, ApiError> {
    let Some(raw) = params::bounded_str(req, "source")? else {
        return Ok(UnifiedSearchScope::All);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
        return Ok(UnifiedSearchScope::All);
    }
    if trimmed.eq_ignore_ascii_case(LIBRARY_SOURCE) {
        return Ok(UnifiedSearchScope::Library);
    }
    let pid = ProviderId::parse(trimmed)
        .map_err(|_| ApiError::invalid_param("Invalid `source` parameter."))?;
    Ok(UnifiedSearchScope::Provider(pid))
}

fn parse_kinds(req: &Request) -> Result<Vec<EntityKind>, ApiError> {
    let Some(raw) = params::bounded_str(req, "kind")? else {
        return Ok(Vec::new());
    };
    raw.split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| {
            EntityKind::from_label(part)
                .ok_or_else(|| ApiError::invalid_param("Unknown entity kind."))
        })
        .collect()
}

fn parse_limit(req: &Request) -> Result<usize, ApiError> {
    let limit = params::opt_usize(req, "limit")?.unwrap_or(DEFAULT_UNIFIED_LIMIT);
    if limit == 0 || limit > MAX_PAGE_LIMIT {
        return Err(ApiError::invalid_param(
            "Query parameter `limit` is out of range.",
        ));
    }
    Ok(limit)
}

fn fallback_local_search(
    ctx: &Ctx,
    user: &timbre_kernel::identity::UserName,
    query: &str,
    scope: &UnifiedSearchScope,
    kinds: &[EntityKind],
    limit: usize,
) -> Result<UnifiedSearchResponse, ApiError> {
    let started = Instant::now();
    let wants_tracks = kinds.is_empty() || kinds.contains(&EntityKind::Track);
    let mut items = Vec::new();
    if wants_tracks && let Some(catalog) = ctx.ports().get::<dyn Catalog>() {
        let found = catalog.search(
            ctx,
            query,
            SearchWindows {
                tracks: SearchWindow {
                    count: limit,
                    offset: 0,
                },
                ..SearchWindows::default()
            },
        )?;
        let id_refs: Vec<&str> = found.tracks.items.iter().map(|t| t.id.as_str()).collect();
        let fav_ids: HashSet<String> = ctx
            .ports()
            .get::<dyn Activity>()
            .and_then(|act| {
                act.starred_by_ids(ctx, user, ItemKind::Track, &id_refs)
                    .ok()
            })
            .map_or_default(|list| list.into_iter().map(|s| s.id).collect());
        for track in found.tracks.items {
            let is_fav = fav_ids.contains(&track.id);
            items.push(local_track_unified(track, is_fav));
        }
        items.sort_by_key(|item| std::cmp::Reverse(item.is_favorite));
    }
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let count = items.len();
    Ok(UnifiedSearchResponse {
        query: query.to_owned(),
        scope: scope.as_str().to_owned(),
        items,
        sources: vec![UnifiedSourceStatus {
            source: LIBRARY_SOURCE.to_owned(),
            source_name: "Library".to_owned(),
            state: UnifiedSourceState::Ok,
            item_count: count,
            elapsed_ms,
            error: None,
        }],
        degraded: None,
        elapsed_ms,
    })
}

fn local_track_unified(track: Track, is_favorite: bool) -> UnifiedSearchItem {
    let codec = track
        .codec
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&track.suffix)
        .to_ascii_lowercase();
    let lossless = LOSSLESS_EXTS.contains(&codec.as_str());
    let quality = SourceQuality {
        tier: if lossless {
            QualityTier::LocalLossless
        } else {
            QualityTier::LossyStandard
        },
        score: if lossless { 616_044 } else { 200_192 },
        label: if lossless {
            codec.to_ascii_uppercase()
        } else {
            track
                .bitrate_kbps
                .map_or_else(|| codec.to_ascii_uppercase(), |k| format!("{k}k"))
        },
        codec: (!codec.is_empty()).then_some(codec),
        bitrate_kbps: track.bitrate_kbps,
        sample_rate_hz: track.sample_rate,
        bit_depth: track.bit_depth,
        lossless,
    };
    let duration_ms = u64::try_from(track.duration.as_millis()).ok();
    let source = UnifiedSource {
        id: track.id.clone(),
        source: LIBRARY_SOURCE.to_owned(),
        source_name: "Library".to_owned(),
        delivery: Delivery::Bytes,
        quality: quality.clone(),
        playable: true,
        is_preview: false,
        in_library: true,
        is_favorite,
        art_id: track.cover_art.clone(),
        duration_ms,
        match_method: None,
    };
    let artists = (!track.display_artist.trim().is_empty())
        .then(|| ArtistCreditRef {
            id: String::new(),
            name: track.display_artist,
            role: Some("main".to_owned()),
        })
        .into_iter()
        .collect();
    UnifiedSearchItem {
        id: track.id.clone(),
        source: LIBRARY_SOURCE.to_owned(),
        source_name: "Library".to_owned(),
        kind: EntityKind::Track,
        title: track.title,
        artists,
        album_ref: Some(track.album_id),
        album_name: Some(track.album),
        duration_ms,
        isrc: track.isrc.into_iter().next(),
        art_id: track.cover_art,
        explicit: None,
        track_number: track.track_number,
        disc_number: track.disc_number,
        year: track.year,
        delivery: Delivery::Bytes,
        playable: true,
        quality,
        in_library: true,
        is_favorite,
        library_track_id: Some(track.id),
        playable_formats: Vec::new(),
        provider_liked: None,
        region: None,
        meta: EntityMeta::default(),
        sources: vec![source],
    }
}
