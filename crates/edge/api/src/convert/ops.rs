//! Stream, activity, playlist, and delta sync conversions.

use super::{album_wire, artist_wire, track_wire};
use crate::model_activity::{BookmarkWire, PlayQueueWire, PlaylistSummaryWire};
use crate::model_stream::{StreamDecisionWire, StreamSourceWire, TranscodeTargetWire};
use crate::model_sync::{
    ActivitySyncWire, ActivityTombstoneWire, CatalogSyncWire, CatalogTombstoneWire,
    PlaylistSyncWire, PlaylistTombstoneWire, SyncedRatingWire, SyncedStarWire, TrackStatsWire,
};
use crate::time::{duration_ms, to_unix_ms};
use timbre_kernel::activity::{
    ActivitySyncPage, ActivityTombstoneKind, Bookmark, ItemKind, PlayQueue,
};
use timbre_kernel::catalog::{CatalogEntityKind, CatalogSyncPage, MediaSource};
use timbre_kernel::media::{PlaybackDecision, TranscodeReason};
use timbre_kernel::playlists::{PlaylistSummary, PlaylistSyncPage};

/// Convert [`MediaSource`] and [`PlaybackDecision`] to [`StreamDecisionWire`].
#[must_use]
pub fn stream_decision_wire(
    source: &MediaSource,
    decision: &PlaybackDecision,
) -> StreamDecisionWire {
    let source_wire = StreamSourceWire {
        container: source.container.clone(),
        codec: source.codec.clone(),
        bitrate_kbps: source.bitrate_kbps,
        sample_rate: source.sample_rate,
        channels: source.channels,
        bit_depth: source.bit_depth,
        duration_ms: duration_ms(source.duration),
        size: source.size,
    };
    match *decision {
        PlaybackDecision::DirectPlay { .. } => StreamDecisionWire {
            mode: "direct",
            target: None,
            reason: None,
            source: source_wire,
            is_preview: false,
            resolved_source: None,
            resolved_id: None,
        },
        PlaybackDecision::Transcode {
            codec,
            container,
            bitrate_kbps,
            sample_rate,
            channels,
            reason,
        } => StreamDecisionWire {
            mode: "transcode",
            target: Some(TranscodeTargetWire {
                codec: codec.codec_name(),
                container,
                bitrate_kbps,
                sample_rate,
                channels,
            }),
            reason: Some(transcode_reason_label(reason)),
            source: source_wire,
            is_preview: false,
            resolved_source: None,
            resolved_id: None,
        },
    }
}

/// Convert [`PlayQueue`] to [`PlayQueueWire`].
#[must_use]
pub fn play_queue_wire(queue: PlayQueue) -> PlayQueueWire {
    PlayQueueWire {
        track_ids: queue.tracks,
        current_index: queue.current_index,
        position_ms: queue.position_ms,
        changed_by: queue.changed_by,
        changed_at_ms: to_unix_ms(queue.changed_at),
    }
}

/// Convert [`Bookmark`] to [`BookmarkWire`].
#[must_use]
pub fn bookmark_wire(bookmark: Bookmark) -> BookmarkWire {
    BookmarkWire {
        track_id: bookmark.track,
        position_ms: bookmark.position_ms,
        comment: bookmark.comment,
        created_at_ms: to_unix_ms(bookmark.created_at),
        updated_at_ms: to_unix_ms(bookmark.updated_at),
    }
}

/// Convert [`PlaylistSummary`] to [`PlaylistSummaryWire`].
#[must_use]
pub fn playlist_summary_wire(summary: PlaylistSummary) -> PlaylistSummaryWire {
    PlaylistSummaryWire {
        id: summary.id,
        name: summary.name,
        comment: summary.comment,
        owner: summary.owner.as_str().to_owned(),
        public: summary.public,
        song_count: summary.song_count,
        duration_ms: duration_ms(summary.duration),
        created_at_ms: to_unix_ms(summary.created_at),
        updated_at_ms: to_unix_ms(summary.updated_at),
    }
}

/// Convert [`CatalogSyncPage`] to [`CatalogSyncWire`].
#[must_use]
pub fn catalog_sync_wire(page: CatalogSyncPage) -> CatalogSyncWire {
    CatalogSyncWire {
        latest_seq: page.latest_seq,
        next_cursor: page.next_cursor.encode(),
        has_more: page.has_more,
        reset_required: page.reset_required,
        artists: page.artists.into_iter().map(artist_wire).collect(),
        albums: page.albums.into_iter().map(album_wire).collect(),
        tracks: page.tracks.into_iter().map(track_wire).collect(),
        tombstones: page
            .tombstones
            .into_iter()
            .map(|t| CatalogTombstoneWire {
                seq: t.seq,
                kind: catalog_entity_label(t.kind),
                id: t.id,
            })
            .collect(),
    }
}

/// Convert [`PlaylistSyncPage`] to [`PlaylistSyncWire`].
#[must_use]
pub fn playlist_sync_wire(page: PlaylistSyncPage) -> PlaylistSyncWire {
    PlaylistSyncWire {
        latest_seq: page.latest_seq,
        next_cursor: page.next_cursor.encode(),
        has_more: page.has_more,
        reset_required: page.reset_required,
        playlists: page
            .playlists
            .into_iter()
            .map(playlist_summary_wire)
            .collect(),
        tombstones: page
            .tombstones
            .into_iter()
            .map(|t| PlaylistTombstoneWire {
                seq: t.seq,
                id: t.id,
            })
            .collect(),
    }
}

/// Convert [`ActivitySyncPage`] to [`ActivitySyncWire`].
#[must_use]
pub fn activity_sync_wire(page: ActivitySyncPage) -> ActivitySyncWire {
    ActivitySyncWire {
        latest_seq: page.latest_seq,
        next_cursor: page.next_cursor.encode(),
        has_more: page.has_more,
        reset_required: page.reset_required,
        stars: page
            .stars
            .into_iter()
            .map(|star| SyncedStarWire {
                kind: item_kind_label(star.kind),
                id: star.id,
                starred_at_ms: to_unix_ms(star.starred_at),
            })
            .collect(),
        ratings: page
            .ratings
            .into_iter()
            .map(|rating| SyncedRatingWire {
                kind: item_kind_label(rating.kind),
                id: rating.id,
                rating: rating.rating,
                updated_at_ms: to_unix_ms(rating.updated_at),
            })
            .collect(),
        track_plays: page
            .track_plays
            .into_iter()
            .map(|stats| TrackStatsWire {
                track_id: stats.track,
                play_count: stats.play_count,
                last_played_at_ms: stats.last_played.map(to_unix_ms),
            })
            .collect(),
        bookmarks: page.bookmarks.into_iter().map(bookmark_wire).collect(),
        play_queue: page.play_queue.map(play_queue_wire),
        tombstones: page
            .tombstones
            .into_iter()
            .map(|t| {
                let (kind, entity_kind) = match t.kind {
                    ActivityTombstoneKind::Star(k) => ("star", Some(item_kind_label(k))),
                    ActivityTombstoneKind::Rating(k) => ("rating", Some(item_kind_label(k))),
                    ActivityTombstoneKind::Bookmark => ("bookmark", None),
                    ActivityTombstoneKind::PlayQueue => ("play_queue", None),
                };
                ActivityTombstoneWire {
                    seq: t.seq,
                    kind,
                    entity_kind,
                    id: t.id,
                }
            })
            .collect(),
    }
}

/// Parse a path `{kind}` segment into [`ItemKind`].
#[must_use]
pub fn parse_item_kind(raw: &str) -> Option<ItemKind> {
    match raw {
        "track" => Some(ItemKind::Track),
        "album" => Some(ItemKind::Album),
        "artist" => Some(ItemKind::Artist),
        _ => None,
    }
}

const fn catalog_entity_label(kind: CatalogEntityKind) -> &'static str {
    match kind {
        CatalogEntityKind::Artist => "artist",
        CatalogEntityKind::Album => "album",
        CatalogEntityKind::Track => "track",
    }
}

const fn item_kind_label(kind: ItemKind) -> &'static str {
    match kind {
        ItemKind::Track => "track",
        ItemKind::Album => "album",
        ItemKind::Artist => "artist",
    }
}

const fn transcode_reason_label(reason: TranscodeReason) -> &'static str {
    match reason {
        TranscodeReason::UnsupportedContainer => "unsupported_container",
        TranscodeReason::UnsupportedCodec => "unsupported_codec",
        TranscodeReason::BitrateExceeded => "bitrate_exceeded",
        TranscodeReason::ChannelsExceeded => "channels_exceeded",
        TranscodeReason::SampleRateExceeded => "sample_rate_exceeded",
    }
}
