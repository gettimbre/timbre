//! Local album and artist candidate constructors for unified search.

use super::dedup::RawCandidate;
use super::library::LIBRARY_SOURCE_NAME;
use super::quality::non_track_quality;
use timbre_kernel::catalog::{Album, Artist};
use timbre_kernel::entity::{ArtistCreditRef, Delivery, EntityKind, EntityMeta};
use timbre_kernel::providers::LIBRARY_SOURCE;

struct LocalEntityArgs {
    id: String,
    kind: EntityKind,
    title: String,
    artists: Vec<ArtistCreditRef>,
    duration_ms: Option<u64>,
    art_id: Option<String>,
    year: Option<u32>,
    meta: EntityMeta,
    rank: usize,
}

fn local_simple_candidate(args: LocalEntityArgs) -> RawCandidate {
    RawCandidate {
        id: args.id,
        source: LIBRARY_SOURCE.to_owned(),
        source_name: LIBRARY_SOURCE_NAME.to_owned(),
        kind: args.kind,
        title: args.title,
        artists: args.artists,
        album_ref: None,
        album_name: None,
        duration_ms: args.duration_ms,
        isrc: None,
        art_id: args.art_id,
        explicit: None,
        track_number: None,
        disc_number: None,
        year: args.year,
        delivery: Delivery::Bytes,
        playable: true,
        is_preview: false,
        quality: non_track_quality(true),
        in_library: true,
        is_favorite: false,
        playable_formats: Vec::new(),
        provider_liked: None,
        region: None,
        meta: args.meta,
        source_rank: args.rank,
    }
}

pub(super) fn local_album_candidate(album: Album, rank: usize) -> RawCandidate {
    let artists = (!album.display_artist.trim().is_empty())
        .then(|| ArtistCreditRef {
            id: String::new(),
            name: album.display_artist,
            role: Some("main".to_owned()),
        })
        .into_iter()
        .collect();
    let meta = EntityMeta {
        genres: album.genres,
        track_count: u32::try_from(album.song_count).ok(),
        ..EntityMeta::default()
    };
    local_simple_candidate(LocalEntityArgs {
        id: album.id,
        kind: EntityKind::Album,
        title: album.name,
        artists,
        duration_ms: u64::try_from(album.duration.as_millis()).ok(),
        art_id: album.cover_art,
        year: album.year,
        meta,
        rank,
    })
}

pub(super) fn local_artist_candidate(artist: Artist, rank: usize) -> RawCandidate {
    local_simple_candidate(LocalEntityArgs {
        id: artist.id,
        kind: EntityKind::Artist,
        title: artist.name,
        artists: Vec::new(),
        duration_ms: None,
        art_id: artist.cover_art,
        year: None,
        meta: EntityMeta::default(),
        rank,
    })
}
