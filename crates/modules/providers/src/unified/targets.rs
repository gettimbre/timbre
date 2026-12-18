//! Provider target resolution and remote item candidate construction for unified search.

use super::dedup::RawCandidate;
use super::quality::{non_track_quality, rank_remote_snapshot};
use crate::failures::ProvidersFailure;
use crate::service::ProvidersCore;
use crate::supervisor::SlotSummary;
use timbre_kernel::Fallible;
use timbre_kernel::entity::{Delivery, EntityKind, ProviderId};
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::{
    ProviderHealth, ProviderItem, UnifiedSourceState, UnifiedSourceStatus,
};

pub(crate) struct ProviderTarget {
    pub(crate) id: ProviderId,
    pub(crate) display_name: String,
    pub(crate) streamable: bool,
}

pub(crate) fn resolve_single_provider(
    core: &ProvidersCore,
    user: &UserName,
    pid: &ProviderId,
) -> Fallible<ProviderTarget> {
    let Some(slot) = core.supervisor.summary(pid) else {
        return Err(ProvidersFailure::UnknownProvider(pid.as_str().to_owned()).boxed());
    };
    if !slot.descriptor.supports_search {
        return Err(ProvidersFailure::NotSupported("Provider does not support search.").boxed());
    }
    let linked = core.accounts.is_linked(user, pid);
    let streamable = slot.health == ProviderHealth::Ready
        && (!slot.requires_account || linked)
        && slot
            .descriptor
            .deliveries
            .iter()
            .any(|d| matches!(d, Delivery::Bytes | Delivery::Timed));
    Ok(ProviderTarget {
        id: slot.descriptor.id,
        display_name: slot.descriptor.display_name,
        streamable,
    })
}

pub(crate) fn partition_providers(
    core: &ProvidersCore,
    user: &UserName,
    slots: &[SlotSummary],
) -> (Vec<ProviderTarget>, Vec<UnifiedSourceStatus>) {
    let mut active = Vec::new();
    let mut skipped = Vec::new();
    for slot in slots {
        let id = &slot.descriptor.id;
        let name = slot.descriptor.display_name.clone();
        if slot.health == ProviderHealth::Disabled {
            continue;
        }
        if slot.health != ProviderHealth::Ready {
            skipped.push(UnifiedSourceStatus {
                source: id.as_str().to_owned(),
                source_name: name,
                state: UnifiedSourceState::Skipped,
                item_count: 0,
                elapsed_ms: 0,
                error: Some(slot.health.as_str().to_owned()),
            });
            continue;
        }
        let snap = core.breaker.snapshot(id);
        if snap.is_open {
            skipped.push(UnifiedSourceStatus {
                source: id.as_str().to_owned(),
                source_name: name,
                state: UnifiedSourceState::Skipped,
                item_count: 0,
                elapsed_ms: 0,
                error: Some(snap.health_state.as_str().to_owned()),
            });
            continue;
        }
        if !slot.descriptor.supports_search {
            continue;
        }
        if slot.requires_account && !core.accounts.is_linked(user, id) {
            skipped.push(UnifiedSourceStatus {
                source: id.as_str().to_owned(),
                source_name: name,
                state: UnifiedSourceState::Skipped,
                item_count: 0,
                elapsed_ms: 0,
                error: Some("account_not_linked".to_owned()),
            });
            continue;
        }
        let streamable = slot
            .descriptor
            .deliveries
            .iter()
            .any(|d| matches!(d, Delivery::Bytes | Delivery::Timed));
        active.push(ProviderTarget {
            id: id.clone(),
            display_name: name,
            streamable,
        });
    }
    (active, skipped)
}

pub(crate) fn remote_item_candidate(
    item: ProviderItem,
    target: &ProviderTarget,
    is_starred: impl Fn(&str) -> bool,
    rank: usize,
) -> RawCandidate {
    let id = item.entity_ref.encode_wire();
    let kind = item.entity_ref.kind;
    let is_preview = item.snapshot.meta.preview.is_some_and(|p| p.is_preview);
    let (playable, quality) = if kind == EntityKind::Track {
        rank_remote_snapshot(
            target.id.as_str(),
            item.delivery,
            &item.snapshot,
            target.streamable,
        )
    } else {
        (target.streamable, non_track_quality(target.streamable))
    };
    let is_favorite = is_starred(&id);
    let snap = item.snapshot;
    RawCandidate {
        id,
        source: target.id.as_str().to_owned(),
        source_name: target.display_name.clone(),
        kind,
        title: snap.title,
        artists: snap.artists,
        album_ref: snap.album_ref,
        album_name: snap.album_name,
        duration_ms: snap.duration_ms,
        isrc: snap.isrc,
        art_id: snap.art_id,
        explicit: snap.explicit,
        track_number: snap.track_number,
        disc_number: snap.disc_number,
        year: snap.year,
        delivery: item.delivery,
        playable,
        is_preview,
        quality,
        in_library: false,
        is_favorite,
        playable_formats: snap.playable_formats,
        provider_liked: snap.provider_liked,
        region: snap.region,
        meta: snap.meta,
        source_rank: rank,
    }
}
