//! Deduplication grouping, best-quality primary selection, and relevance
//! ranking for unified federated search.

use super::normalize::{
    DedupKey, album_keys_match, build_key, canonical_artist_name, canonical_phrase,
    canonical_tokens, effective_duration_ms, group_durations_compatible, score_relevance,
    track_keys_match,
};
use crate::fallback::priority::provider_rank;
use timbre_kernel::entity::{ArtistCreditRef, Delivery, EntityKind, EntityMeta, ProviderId};
use timbre_kernel::providers::{
    LIBRARY_SOURCE, MatchMethod, SourceQuality, UnifiedSearchItem, UnifiedSource,
};

/// Raw candidate gathered from the local library, user favorites, or an external provider.
#[derive(Clone, Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent source state flags carried through dedup before projection"
)]
pub(crate) struct RawCandidate {
    pub(crate) id: String,
    pub(crate) source: String,
    pub(crate) source_name: String,
    pub(crate) kind: EntityKind,
    pub(crate) title: String,
    pub(crate) artists: Vec<ArtistCreditRef>,
    pub(crate) album_ref: Option<String>,
    pub(crate) album_name: Option<String>,
    pub(crate) duration_ms: Option<u64>,
    pub(crate) isrc: Option<String>,
    pub(crate) art_id: Option<String>,
    pub(crate) explicit: Option<bool>,
    pub(crate) track_number: Option<u32>,
    pub(crate) disc_number: Option<u32>,
    pub(crate) year: Option<u32>,
    pub(crate) delivery: Delivery,
    pub(crate) playable: bool,
    pub(crate) is_preview: bool,
    pub(crate) quality: SourceQuality,
    pub(crate) in_library: bool,
    pub(crate) is_favorite: bool,
    pub(crate) playable_formats: Vec<String>,
    pub(crate) provider_liked: Option<bool>,
    pub(crate) region: Option<String>,
    pub(crate) meta: EntityMeta,
    /// Zero-based position inside the originating source's result list.
    pub(crate) source_rank: usize,
}

struct DedupGroup {
    kind: EntityKind,
    members: Vec<(RawCandidate, Option<MatchMethod>)>,
    keys: Vec<DedupKey>,
}

/// Sort key for canonical result ordering (higher wins).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct RankKey {
    library_or_fav: u8,
    favorite_boost: u8,
    playable: u8,
    relevance: u32,
    consensus: u8,
    quality_score: u32,
    inv_source_rank: u32,
}

/// Deduplicate `candidates`, select the highest playable quality source per
/// group as primary, keep alternatives ordered best-to-worst, and lift
/// Favorites/Library matches to the top without duplicates below.
pub(crate) fn deduplicate_and_rank(
    candidates: Vec<RawCandidate>,
    query: &str,
    source_priority: &[ProviderId],
    limit: usize,
) -> Vec<UnifiedSearchItem> {
    if limit == 0 || candidates.is_empty() {
        return Vec::new();
    }
    let mut groups: Vec<DedupGroup> = Vec::new();

    for cand in candidates {
        let key = build_key(&cand);
        let matched = groups
            .iter()
            .enumerate()
            .find_map(|(idx, grp)| match_group(grp, &cand, &key).map(|m| (idx, m)));
        if let Some((idx, method)) = matched {
            if let Some(grp) = groups.get_mut(idx) {
                merge_into_group(grp, cand, key, method);
            }
        } else {
            groups.push(DedupGroup {
                kind: cand.kind,
                members: vec![(cand, None)],
                keys: vec![key],
            });
        }
    }

    let query_canon = canonical_phrase(query);
    let query_tokens = canonical_tokens(query);
    let mut ranked: Vec<(RankKey, UnifiedSearchItem)> = groups
        .into_iter()
        .filter_map(|grp| finalize_group(grp, source_priority, &query_canon, &query_tokens))
        .collect();

    ranked.sort_by(|(a, item_a), (b, item_b)| {
        b.cmp(a)
            .then_with(|| item_a.title.cmp(&item_b.title))
            .then_with(|| item_a.id.cmp(&item_b.id))
    });
    ranked.truncate(limit);
    ranked.into_iter().map(|(_, item)| item).collect()
}

fn project_sources(members: &[(RawCandidate, Option<MatchMethod>)]) -> Vec<UnifiedSource> {
    members
        .iter()
        .enumerate()
        .map(|(idx, (m, method))| UnifiedSource {
            id: m.id.clone(),
            source: m.source.clone(),
            source_name: m.source_name.clone(),
            delivery: m.delivery,
            quality: m.quality.clone(),
            playable: m.playable,
            is_preview: m.is_preview,
            in_library: m.in_library,
            is_favorite: m.is_favorite,
            art_id: m.art_id.clone(),
            duration_ms: m.duration_ms,
            match_method: if idx == 0 {
                None
            } else {
                (*method).or(Some(MatchMethod::Metadata))
            },
        })
        .collect()
}

fn finalize_group(
    mut group: DedupGroup,
    source_priority: &[ProviderId],
    query_canon: &str,
    query_tokens: &[String],
) -> Option<(RankKey, UnifiedSearchItem)> {
    group
        .members
        .sort_by(|(a, _), (b, _)| compare_member_quality(b, a, source_priority));

    let in_library = group.members.iter().any(|(m, _)| m.in_library);
    let is_favorite = group.members.iter().any(|(m, _)| m.is_favorite);
    let library_track_id = group
        .members
        .iter()
        .find(|(m, _)| m.in_library && m.source == LIBRARY_SOURCE)
        .map(|(m, _)| m.id.clone());
    let best_source_rank = group
        .members
        .iter()
        .map(|(m, _)| m.source_rank)
        .min()
        .unwrap_or(usize::MAX);
    let provider_liked = group
        .members
        .iter()
        .find_map(|(m, _)| m.provider_liked.filter(|&v| v))
        .or_else(|| group.members.first().and_then(|(m, _)| m.provider_liked));
    let best_art = group.members.iter().find_map(|(m, _)| m.art_id.clone());
    let best_isrc = group.members.iter().find_map(|(m, _)| m.isrc.clone());
    let best_album_name = group.members.iter().find_map(|(m, _)| {
        m.album_name
            .as_ref()
            .filter(|s| !s.trim().is_empty())
            .cloned()
    });
    let best_year = group.members.iter().find_map(|(m, _)| m.year);
    let best_duration = group
        .members
        .iter()
        .find_map(|(m, _)| effective_duration_ms(m));
    let sources = project_sources(&group.members);

    let mut iter = group.members.into_iter();
    let (mut primary, _) = iter.next()?;
    if !primary.is_preview {
        primary.meta.preview = None;
    }
    let mut relevance = score_relevance(&primary, query_canon, query_tokens);
    for (alt, _) in iter {
        relevance = relevance.max(score_relevance(&alt, query_canon, query_tokens));
    }

    let rank = RankKey {
        library_or_fav: u8::from(in_library || is_favorite),
        favorite_boost: u8::from(is_favorite),
        playable: u8::from(primary.playable),
        relevance,
        consensus: u8::try_from(sources.len().min(6)).unwrap_or(6),
        quality_score: primary.quality.score,
        inv_source_rank: u32::MAX
            .saturating_sub(u32::try_from(best_source_rank).unwrap_or(u32::MAX)),
    };

    let item = UnifiedSearchItem {
        id: primary.id,
        source: primary.source,
        source_name: primary.source_name,
        kind: primary.kind,
        title: primary.title,
        artists: primary.artists,
        album_ref: primary.album_ref,
        album_name: primary
            .album_name
            .filter(|s| !s.trim().is_empty())
            .or(best_album_name),
        duration_ms: primary.duration_ms.or(best_duration),
        isrc: primary.isrc.or(best_isrc),
        art_id: primary.art_id.or(best_art),
        explicit: primary.explicit,
        track_number: primary.track_number,
        disc_number: primary.disc_number,
        year: primary.year.or(best_year),
        delivery: primary.delivery,
        playable: primary.playable,
        quality: primary.quality,
        in_library,
        is_favorite,
        library_track_id,
        playable_formats: primary.playable_formats,
        provider_liked,
        region: primary.region,
        meta: primary.meta,
        sources,
    };
    Some((rank, item))
}

fn compare_member_quality(
    a: &RawCandidate,
    b: &RawCandidate,
    source_priority: &[ProviderId],
) -> std::cmp::Ordering {
    a.playable
        .cmp(&b.playable)
        .then_with(|| (!a.is_preview).cmp(&(!b.is_preview)))
        .then_with(|| a.quality.tier.cmp(&b.quality.tier))
        .then_with(|| a.quality.score.cmp(&b.quality.score))
        .then_with(|| a.in_library.cmp(&b.in_library))
        .then_with(|| {
            provider_sort_key(&b.source, source_priority)
                .cmp(&provider_sort_key(&a.source, source_priority))
        })
        .then_with(|| b.id.cmp(&a.id))
}

fn provider_sort_key(source: &str, configured: &[ProviderId]) -> (u8, usize, u8, u8) {
    if source == LIBRARY_SOURCE {
        return (0, 0, 0, 0);
    }
    if let Ok(pid) = ProviderId::parse(source) {
        let (pos, tier, sub, _) = provider_rank(&pid, configured);
        return (1, pos, tier, sub);
    }
    (2, usize::MAX, 255, 255)
}

fn merge_into_group(
    group: &mut DedupGroup,
    cand: RawCandidate,
    key: DedupKey,
    method: MatchMethod,
) {
    if let Some((existing, _)) = group
        .members
        .iter_mut()
        .find(|(m, _)| m.id == cand.id && m.source == cand.source)
    {
        existing.in_library |= cand.in_library;
        existing.is_favorite |= cand.is_favorite;
        existing.source_rank = existing.source_rank.min(cand.source_rank);
        if cand.quality.score > existing.quality.score {
            existing.quality = cand.quality;
            existing.playable = cand.playable;
            existing.is_preview = cand.is_preview;
            existing.delivery = cand.delivery;
            existing.meta = cand.meta;
        }
        if existing.art_id.is_none() {
            existing.art_id = cand.art_id;
        }
        if existing.isrc.is_none() {
            existing.isrc = cand.isrc;
        }
        return;
    }
    group.members.push((cand, Some(method)));
    group.keys.push(key);
}

fn match_group(group: &DedupGroup, cand: &RawCandidate, key: &DedupKey) -> Option<MatchMethod> {
    if group.kind != cand.kind {
        return None;
    }
    if group
        .members
        .iter()
        .any(|(m, _)| m.id == cand.id && m.source == cand.source)
    {
        return Some(MatchMethod::Isrc);
    }
    match cand.kind {
        EntityKind::Playlist => None,
        EntityKind::Artist => {
            let cand_name = canonical_artist_name(&cand.title);
            if cand_name.is_empty() {
                return None;
            }
            group
                .members
                .iter()
                .any(|(m, _)| canonical_artist_name(&m.title) == cand_name)
                .then_some(MatchMethod::Metadata)
        }
        EntityKind::Album => group
            .keys
            .iter()
            .any(|existing| album_keys_match(existing, key))
            .then_some(MatchMethod::Metadata),
        EntityKind::Track => {
            if let Some(isrc) = &key.isrc
                && group
                    .keys
                    .iter()
                    .any(|existing| existing.isrc.as_deref() == Some(isrc.as_str()))
            {
                return Some(MatchMethod::Isrc);
            }
            (group_durations_compatible(&group.keys, key)
                && group
                    .keys
                    .iter()
                    .any(|existing| track_keys_match(existing, key)))
            .then_some(MatchMethod::Metadata)
        }
    }
}
