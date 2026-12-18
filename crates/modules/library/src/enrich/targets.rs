//! Target loading, coverage accounting, and missing-item enumeration for cover
//! art enrichment and `timbre backfill-artwork`.

use crate::store::{all, one, unsigned};
use std::collections::HashSet;
use timbre_edge_coverart::{CoverQuery, is_generic_album};
use timbre_edge_sqlite::Database;
use timbre_edge_sqlite::rusqlite::OptionalExtension as _;
use timbre_kernel::Fallible;

/// Target entity being enriched: a real album or a single track inside a
/// generic bucket album.
#[derive(Clone, Debug)]
pub(crate) enum TargetKind {
    Album { album_id: i64 },
    Track { track_id: i64 },
}

/// Loaded metadata for one enrichment target.
#[derive(Clone, Debug)]
pub(crate) struct EnrichTarget {
    pub(crate) kind: TargetKind,
    pub(crate) existing_cover: Option<String>,
    pub(crate) sample_track_id: Option<i64>,
    pub(crate) query: CoverQuery,
    pub(crate) lookup_key: Option<String>,
}

/// Artwork coverage snapshot for `timbre backfill-artwork`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CoverageStats {
    pub(crate) total_tracks: u64,
    pub(crate) covered_tracks: u64,
    pub(crate) total_albums: u64,
    pub(crate) covered_albums: u64,
}

struct AlbumTargetRow {
    name: String,
    display_artist: String,
    release_id: Option<String>,
    release_group_id: Option<String>,
    cover_art: Option<String>,
}

struct TrackTargetRow {
    title: String,
    cover_art: Option<String>,
    album_id: Option<i64>,
    album_name: Option<String>,
    album_artist: Option<String>,
    release_id: Option<String>,
    release_group_id: Option<String>,
    source: String,
}

/// Load metadata for one album (`al-<album_id>`).
pub(crate) fn load_album_target(db: &Database, album_id: i64) -> Fallible<Option<EnrichTarget>> {
    db.read(|sql| {
        let row: Option<AlbumTargetRow> = sql
            .query_row(
                "SELECT name, display_artist, release_id, release_group_id, cover_art
                 FROM library_albums WHERE id = ?1",
                [album_id],
                |r| {
                    Ok(AlbumTargetRow {
                        name: r.get(0)?,
                        display_artist: r.get(1)?,
                        release_id: r.get(2)?,
                        release_group_id: r.get(3)?,
                        cover_art: r.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(timbre_edge_sqlite::failures::query_error)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let sample: Option<(i64, String)> = sql
            .query_row(
                "SELECT id, title FROM library_tracks WHERE album_id = ?1 ORDER BY disc, track_number, id LIMIT 1",
                [album_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(timbre_edge_sqlite::failures::query_error)?;
        let (sample_track_id, sample_title) = match sample {
            Some((tid, title)) => (Some(tid), Some(title)),
            None => (None, None),
        };
        let query = CoverQuery {
            artist: row.display_artist,
            album: Some(row.name),
            title: sample_title,
            mb_release_id: row.release_id,
            mb_release_group_id: row.release_group_id,
        };
        let lookup_key = query.lookup_key();
        Ok(Some(EnrichTarget {
            kind: TargetKind::Album { album_id },
            existing_cover: row.cover_art,
            sample_track_id,
            query,
            lookup_key,
        }))
    })
}

/// Load metadata for one track (`tr-<track_id>`), targeting its parent album
/// unless the album is absent or a generic bucket.
pub(crate) fn load_track_target(db: &Database, track_id: i64) -> Fallible<Option<EnrichTarget>> {
    db.read(|sql| {
        let row: Option<TrackTargetRow> = sql
            .query_row(
                "SELECT t.title, t.cover_art, t.album_id, a.name, a.display_artist,
                        a.release_id, a.release_group_id, t.source
                 FROM library_tracks t
                 LEFT JOIN library_albums a ON a.id = t.album_id
                 WHERE t.id = ?1",
                [track_id],
                |r| {
                    Ok(TrackTargetRow {
                        title: r.get(0)?,
                        cover_art: r.get(1)?,
                        album_id: r.get(2)?,
                        album_name: r.get(3)?,
                        album_artist: r.get(4)?,
                        release_id: r.get(5)?,
                        release_group_id: r.get(6)?,
                        source: r.get(7)?,
                    })
                },
            )
            .optional()
            .map_err(timbre_edge_sqlite::failures::query_error)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let track_artist = track_artist_from_source(&row.source);
        let generic = is_generic_album(row.album_name.as_deref());
        let artist = if generic {
            track_artist.or(row.album_artist).unwrap_or_default()
        } else {
            row.album_artist
                .filter(|a| !a.trim().is_empty())
                .or(track_artist)
                .unwrap_or_default()
        };
        let kind = match row.album_id {
            Some(aid) if !generic => TargetKind::Album { album_id: aid },
            _ => TargetKind::Track { track_id },
        };
        let query = CoverQuery {
            artist,
            album: row.album_name,
            title: Some(row.title),
            mb_release_id: row.release_id,
            mb_release_group_id: row.release_group_id,
        };
        let lookup_key = query.lookup_key();
        Ok(Some(EnrichTarget {
            kind,
            existing_cover: row.cover_art,
            sample_track_id: Some(track_id),
            query,
            lookup_key,
        }))
    })
}

fn track_artist_from_source(raw: &str) -> Option<String> {
    let source: crate::scan::Source = timbre_edge_sqlite::json::decode(raw).ok()?;
    let display = crate::credits::display(source.fields.artist.as_ref(), &source.fields.artists);
    (!display.trim().is_empty()).then_some(display)
}

/// Measure current library artwork coverage across tracks and albums.
pub(crate) fn coverage_stats(db: &Database) -> Fallible<CoverageStats> {
    db.read(|sql| {
        let (total_tracks, covered_tracks) = one(
            sql,
            "SELECT COUNT(*), SUM(CASE WHEN cover_art IS NOT NULL AND cover_art != '' THEN 1 ELSE 0 END)
             FROM library_tracks",
            [],
            |r| Ok((unsigned(r, 0)?, r.get::<_, Option<i64>>(1)?.unwrap_or(0))),
        )?;
        let (total_albums, covered_albums) = one(
            sql,
            "SELECT COUNT(*), SUM(CASE WHEN cover_art IS NOT NULL AND cover_art != '' THEN 1 ELSE 0 END)
             FROM library_albums",
            [],
            |r| Ok((unsigned(r, 0)?, r.get::<_, Option<i64>>(1)?.unwrap_or(0))),
        )?;
        Ok(CoverageStats {
            total_tracks,
            covered_tracks: u64::try_from(covered_tracks).unwrap_or(0),
            total_albums,
            covered_albums: u64::try_from(covered_albums).unwrap_or(0),
        })
    })
}

/// Enumerate all local albums and generic-bucket tracks currently lacking cover art.
pub(crate) fn list_missing_targets(db: &Database) -> Fallible<Vec<EnrichTarget>> {
    let album_ids: Vec<(i64, String)> = db.read(|sql| {
        all(
            sql,
            "SELECT id, name FROM library_albums
             WHERE cover_art IS NULL OR cover_art = ''
             ORDER BY id ASC",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
    })?;
    let mut targets = Vec::new();
    let mut generic_album_ids = HashSet::new();
    for (album_id, album_name) in album_ids {
        if is_generic_album(Some(&album_name)) {
            generic_album_ids.insert(album_id);
        } else if let Some(target) = load_album_target(db, album_id)? {
            targets.push(target);
        }
    }
    let track_ids: Vec<i64> = db
        .read(|sql| {
            all(
                sql,
                "SELECT id, album_id FROM library_tracks
             WHERE cover_art IS NULL OR cover_art = ''
             ORDER BY id ASC",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?)),
            )
        })?
        .into_iter()
        .filter_map(|(tid, aid)| match aid {
            None => Some(tid),
            Some(aid) if generic_album_ids.contains(&aid) => Some(tid),
            Some(_) => None,
        })
        .collect();
    for track_id in track_ids {
        if let Some(target) = load_track_target(db, track_id)? {
            targets.push(target);
        }
    }
    Ok(targets)
}
