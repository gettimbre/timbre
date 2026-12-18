//! Origin-provider and cross-provider synced lyrics lookup respecting
//! per-provider circuit breaker status (`apple` -> `yandex` -> `tidal` -> `ytm`).

use super::match_item::{
    ProviderLyricsOutcome, TrackMeta, build_search_text, classify_provider_lyrics, is_circuit_open,
    rank_provider_items,
};
use timbre_kernel::catalog::Lyrics;
use timbre_kernel::entity::{EntityKind, EntityRef, ProviderId};
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::{
    ProviderCapability, ProviderDiscovery, ProviderHealth, ProviderStatus, Providers, SearchQuery,
};
use timbre_kernel::{Ctx, Failure};

/// Maximum search candidates fetched per cross-provider lookup.
const SEARCH_LIMIT: usize = 8;
/// Maximum top-matched candidates probed for lyrics per provider.
const MAX_CANDIDATES_PER_PROVIDER: usize = 2;

/// Query the track's own origin provider via `ProviderDiscovery::lyrics`.
pub(crate) async fn try_origin_provider(
    ctx: &Ctx,
    user: &UserName,
    track: &EntityRef,
    statuses: &[ProviderStatus],
) -> ProviderLyricsOutcome {
    let Some(discovery) = ctx.ports().get::<dyn ProviderDiscovery>() else {
        return empty_miss();
    };
    let Some(origin) = track.source.provider() else {
        return empty_miss();
    };
    if let Some(status) = statuses.iter().find(|s| &s.descriptor.id == origin) {
        if !status.descriptor.supports(ProviderCapability::Lyrics) {
            return empty_miss();
        }
        if is_circuit_open(status) || status.health != ProviderHealth::Ready {
            return ProviderLyricsOutcome::Miss {
                had_transient: status.health != ProviderHealth::Disabled,
                fatal_if_unmatched: None,
            };
        }
        if !status.descriptor.account_optional && !status.account_linked {
            return empty_miss();
        }
    }

    match discovery.lyrics(ctx, user, track.clone()).await {
        Ok(list) => classify_provider_lyrics(origin.as_str(), list, None),
        Err(err) => {
            if is_transient_provider_err(&*err) {
                ProviderLyricsOutcome::Miss {
                    had_transient: true,
                    fatal_if_unmatched: None,
                }
            } else {
                let fatal = matches!(
                    err.code().as_str(),
                    "providers.unknown_provider" | "providers.bad_request"
                )
                .then_some(err);
                ProviderLyricsOutcome::Miss {
                    had_transient: false,
                    fatal_if_unmatched: fatal,
                }
            }
        }
    }
}

/// Search ready, non-open-circuit providers advertising `ProviderCapability::Lyrics`
/// in priority order (`apple` -> `yandex` -> `tidal` -> `ytm`).
pub(crate) async fn try_cross_providers(
    ctx: &Ctx,
    user: &UserName,
    origin_provider: Option<&ProviderId>,
    meta: &TrackMeta,
    statuses: &[ProviderStatus],
) -> ProviderLyricsOutcome {
    let (Some(providers), Some(discovery)) = (
        ctx.ports().get::<dyn Providers>(),
        ctx.ports().get::<dyn ProviderDiscovery>(),
    ) else {
        return empty_miss();
    };

    let targets = eligible_lyrics_providers(statuses, origin_provider);
    if targets.is_empty() {
        return empty_miss();
    }

    let search_text = build_search_text(meta);
    if search_text.is_empty() {
        return empty_miss();
    }
    let query = SearchQuery {
        text: search_text,
        kinds: vec![EntityKind::Track],
    };

    let mut had_transient = false;
    let mut best_plain: Option<(String, Vec<Lyrics>)> = None;

    for provider_id in targets {
        let page = match providers
            .search(ctx, user, &provider_id, query.clone(), SEARCH_LIMIT, 0)
            .await
        {
            Ok(page) => page,
            Err(err) => {
                if is_transient_provider_err(&*err) {
                    had_transient = true;
                }
                continue;
            }
        };

        let candidates = rank_provider_items(meta, &page.items.items);
        for candidate_ref in candidates.into_iter().take(MAX_CANDIDATES_PER_PROVIDER) {
            match discovery.lyrics(ctx, user, candidate_ref).await {
                Ok(list) => {
                    match classify_provider_lyrics(provider_id.as_str(), list, meta.duration_ms) {
                        ProviderLyricsOutcome::Synced { source, lyrics } => {
                            return ProviderLyricsOutcome::Synced { source, lyrics };
                        }
                        ProviderLyricsOutcome::Plain { source, lyrics, .. } => {
                            if best_plain.is_none() {
                                best_plain = Some((source, lyrics));
                            }
                        }
                        ProviderLyricsOutcome::Miss { .. } => {}
                    }
                }
                Err(err) => {
                    if is_transient_provider_err(&*err) {
                        had_transient = true;
                        break;
                    }
                }
            }
        }
    }

    if let Some((source, lyrics)) = best_plain {
        ProviderLyricsOutcome::Plain {
            source,
            lyrics,
            had_transient,
        }
    } else {
        ProviderLyricsOutcome::Miss {
            had_transient,
            fatal_if_unmatched: None,
        }
    }
}

/// Filter and rank ready, linked (or account-optional), non-open-circuit
/// providers with `Lyrics` + `Search` capabilities (`apple` -> `yandex` ->
/// `tidal` -> `ytm`).
pub(crate) fn eligible_lyrics_providers(
    statuses: &[ProviderStatus],
    origin_provider: Option<&ProviderId>,
) -> Vec<ProviderId> {
    let mut eligible: Vec<ProviderId> = statuses
        .iter()
        .filter(|status| {
            status.health == ProviderHealth::Ready
                && !is_circuit_open(status)
                && status.descriptor.supports(ProviderCapability::Lyrics)
                && status.descriptor.supports_search
                && (status.descriptor.account_optional || status.account_linked)
                && origin_provider != Some(&status.descriptor.id)
        })
        .map(|status| status.descriptor.id.clone())
        .collect();
    eligible.sort_by(|a, b| {
        lyrics_provider_rank(a.as_str())
            .cmp(&lyrics_provider_rank(b.as_str()))
            .then_with(|| a.as_str().cmp(b.as_str()))
    });
    eligible
}

fn lyrics_provider_rank(id: &str) -> u8 {
    match id {
        "apple" => 0,
        "yandex" => 1,
        "tidal" => 2,
        "ytm" => 3,
        _ => 10,
    }
}

fn empty_miss() -> ProviderLyricsOutcome {
    ProviderLyricsOutcome::Miss {
        had_transient: false,
        fatal_if_unmatched: None,
    }
}

fn is_transient_provider_err(err: &dyn Failure) -> bool {
    let status = err.status();
    if status == 429 || (500..=599).contains(&status) {
        return true;
    }
    matches!(
        err.code().as_str(),
        "providers.circuit_open"
            | "providers.timeout"
            | "providers.rate_limited"
            | "providers.upstream_error"
            | "plugin.timeout"
            | "plugin.crashed"
    )
}
