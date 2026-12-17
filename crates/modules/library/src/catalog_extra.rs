use crate::failures::LibraryFailure;
use crate::search::hydrate_page;
use crate::store::{all, id, one};
use crate::views;
use std::fmt::Write as _;
use timbre_edge_sqlite::rusqlite::{Connection, Params, params, types::Value};
use timbre_edge_tags::{Codec, Container};
use timbre_edge_text::fold;
use timbre_kernel::catalog::{Album, AlbumOrder, MediaSource, RandomTracksFilter, Track};
use timbre_kernel::page::Window;
use timbre_kernel::{Fallible, Page};

pub(crate) fn by_ids<T>(
    sql: &Connection,
    inputs: &[&str],
    exists_query: &str,
    win: Window,
    read: impl Fn(&Connection, i64) -> Fallible<T>,
) -> Fallible<Page<T>> {
    let mut matching = Vec::new();
    let mut skip = win.offset();
    for input in inputs {
        let Ok(row_id) = id(input) else { continue };
        let exists: bool = one(sql, exists_query, [row_id], |row| row.get(0))?;
        if !exists {
            continue;
        }
        if skip != 0 {
            skip -= 1;
            continue;
        }
        matching.push(row_id);
        if matching.len() > win.count() {
            break;
        }
    }
    hydrate_page(sql, matching, win, read)
}

pub(crate) fn ids<T>(
    sql: &Connection,
    query: &str,
    values: impl Params,
    win: Window,
    read: impl Fn(&Connection, i64) -> Fallible<T>,
) -> Fallible<Page<T>> {
    let matches = all(sql, query, values, |row| row.get(0))?;
    hydrate_page(sql, matches, win, read)
}

pub(crate) fn browse(
    sql: &Connection,
    order: &AlbumOrder<'_>,
    win: Window,
) -> Fallible<Page<Album>> {
    let page = params![win.limit(), win.skip()];
    let matches = match order {
        AlbumOrder::Newest => all(
            sql,
            "SELECT id FROM library_albums ORDER BY created DESC,id LIMIT ?1 OFFSET ?2",
            page,
            |row| row.get(0),
        ),
        AlbumOrder::Name => all(
            sql,
            "SELECT id FROM library_albums ORDER BY order_name,id LIMIT ?1 OFFSET ?2",
            page,
            |row| row.get(0),
        ),
        AlbumOrder::Artist => all(
            sql,
            "SELECT id FROM library_albums ORDER BY artist_order,order_name,id LIMIT ?1 OFFSET ?2",
            page,
            |row| row.get(0),
        ),
        AlbumOrder::Random => all(
            sql,
            "SELECT a.id FROM library_albums a CROSS JOIN library_state s ORDER BY (((a.id & 2147483647) * 1103515245 + (s.tree_version & 2147483647) * 12345) & 2147483647),a.id LIMIT ?1 OFFSET ?2",
            page,
            |row| row.get(0),
        ),
        AlbumOrder::Genre(name) => all(
            sql,
            "SELECT a.id FROM library_albums a WHERE EXISTS(SELECT 1 FROM library_tracks t JOIN library_track_genres g ON g.track_id=t.id WHERE t.album_id=a.id AND g.folded_name=?1) ORDER BY a.order_name,a.id LIMIT ?2 OFFSET ?3",
            params![fold(name), win.limit(), win.skip()],
            |row| row.get(0),
        ),
        AlbumOrder::Year { from, to } => {
            let order = if from <= to { "ASC" } else { "DESC" };
            let query = format!(
                "SELECT id FROM library_albums WHERE year BETWEEN ?1 AND ?2 ORDER BY year {order},id LIMIT ?3 OFFSET ?4"
            );
            all(
                sql,
                &query,
                params![from.min(to), from.max(to), win.limit(), win.skip()],
                |row| row.get(0),
            )
        }
    }?;
    hydrate_page(sql, matches, win, views::album)
}

pub(crate) fn tracks_by_genre(sql: &Connection, genre: &str, win: Window) -> Fallible<Page<Track>> {
    let matches = all(
        sql,
        "SELECT DISTINCT t.id FROM library_track_genres g JOIN library_tracks t ON t.id=g.track_id WHERE g.folded_name=?1 AND t.album_id IS NOT NULL ORDER BY t.order_name,t.id LIMIT ?2 OFFSET ?3",
        params![fold(genre), win.limit(), win.skip()],
        |row| row.get(0),
    )?;
    hydrate_page(sql, matches, win, views::track)
}

pub(crate) fn random_tracks(
    sql: &Connection,
    filter: RandomTracksFilter<'_>,
    limit: usize,
) -> Fallible<Vec<Track>> {
    Window::check_limit(limit)?;
    if limit == 0 {
        return Ok(Vec::new());
    }
    if let (Some(from), Some(to)) = (filter.from_year, filter.to_year)
        && from > to
    {
        return Ok(Vec::new());
    }
    let root_row = match filter.root_id {
        Some(raw) => match id(raw) {
            Ok(parsed) => Some(parsed),
            Err(_) => return Ok(Vec::new()),
        },
        None => None,
    };
    let needs_album_join = filter.from_year.is_some() || filter.to_year.is_some();
    let mut query = String::from(if needs_album_join {
        "SELECT t.id FROM library_tracks t JOIN library_albums a ON a.id=t.album_id WHERE t.album_id IS NOT NULL"
    } else {
        "SELECT t.id FROM library_tracks t WHERE t.album_id IS NOT NULL"
    });
    let mut values: Vec<Value> = Vec::new();
    if let Some(genre) = filter.genre {
        values.push(Value::Text(fold(genre)));
        let idx = values.len();
        let _ = write!(
            query,
            " AND EXISTS(SELECT 1 FROM library_track_genres g WHERE g.track_id=t.id AND g.folded_name=?{idx})"
        );
    }
    if let Some(from) = filter.from_year {
        values.push(Value::Integer(i64::from(from)));
        let idx = values.len();
        let _ = write!(query, " AND a.year>=?{idx}");
    }
    if let Some(to) = filter.to_year {
        values.push(Value::Integer(i64::from(to)));
        let idx = values.len();
        let _ = write!(query, " AND a.year<=?{idx}");
    }
    if let Some(root) = root_row {
        values.push(Value::Integer(root));
        let idx = values.len();
        let _ = write!(
            query,
            " AND EXISTS(SELECT 1 FROM library_track_paths p WHERE p.track_id=t.id AND p.root_id=?{idx})"
        );
    }
    values.push(Value::Integer(i64::try_from(limit).unwrap_or(i64::MAX)));
    let limit_idx = values.len();
    let _ = write!(query, " ORDER BY random() LIMIT ?{limit_idx}");

    let matches = all(
        sql,
        &query,
        timbre_edge_sqlite::rusqlite::params_from_iter(values),
        |row| row.get::<_, i64>(0),
    )?;
    let mut tracks = Vec::with_capacity(matches.len());
    for track_id in matches {
        tracks.push(views::track(sql, track_id)?);
    }
    Ok(tracks)
}

pub(crate) fn artist_tracks(
    sql: &Connection,
    artist_id: &str,
    win: Window,
) -> Fallible<Page<Track>> {
    let artist = id(artist_id)?;
    let exists: bool = one(
        sql,
        "SELECT EXISTS(SELECT 1 FROM library_artists WHERE id=?1)",
        [artist],
        |row| row.get(0),
    )?;
    if !exists {
        return Err(LibraryFailure::NotFound.boxed());
    }
    let matches = all(
        sql,
        "SELECT t.id FROM library_tracks t WHERE t.album_id IS NOT NULL AND t.id IN (SELECT c.track_id FROM library_credits c WHERE c.artist_id=?1 AND c.track_id IS NOT NULL UNION SELECT at.id FROM library_credits c JOIN library_tracks at ON at.album_id=c.album_id WHERE c.artist_id=?1 AND c.album_id IS NOT NULL) ORDER BY t.order_name,t.id LIMIT ?2 OFFSET ?3",
        params![artist, win.limit(), win.skip()],
        |row| row.get(0),
    )?;
    hydrate_page(sql, matches, win, views::track)
}

pub(crate) fn media_source_from(
    properties: &timbre_edge_tags::Properties,
    path: std::path::PathBuf,
    size: u64,
) -> MediaSource {
    MediaSource {
        path,
        container: container_name(properties.container).to_owned(),
        codec: codec_name(properties.codec),
        bitrate_kbps: properties.bitrate_kbps,
        sample_rate: properties.sample_rate,
        channels: properties.channels,
        bit_depth: properties.bit_depth,
        duration: properties.duration,
        size,
    }
}

/// Canonical container name. The tag crate's `Debug` spelling is a Rust
/// detail; clients read these names, so the mapping is written out.
pub(crate) fn container_name(container: Container) -> &'static str {
    match container {
        Container::Mpeg => "mp3",
        Container::Flac => "flac",
        Container::Ogg => "ogg",
        Container::Mp4 => "mp4",
        Container::Wav => "wav",
        Container::Aiff => "aiff",
        Container::WavPack => "wavpack",
        Container::Ape => "ape",
    }
}

/// Canonical codec name, including the numeric WAVE tags and AIFF-C
/// four-character codes that carry no name of their own.
pub(crate) fn codec_name(codec: Codec) -> String {
    match codec {
        Codec::Mp3 => "mp3".to_owned(),
        Codec::Flac => "flac".to_owned(),
        Codec::Vorbis => "vorbis".to_owned(),
        Codec::Opus => "opus".to_owned(),
        Codec::Aac => "aac".to_owned(),
        Codec::Alac => "alac".to_owned(),
        Codec::Pcm => "pcm".to_owned(),
        Codec::WavPack => "wavpack".to_owned(),
        Codec::MonkeyAudio => "ape".to_owned(),
        Codec::Wav(tag) => match tag {
            0x0001 | 0x0003 | 0xfffe => "pcm".to_owned(),
            0x0002 | 0x0011 => "adpcm".to_owned(),
            0x0006 => "alaw".to_owned(),
            0x0007 => "mulaw".to_owned(),
            0x0055 => "mp3".to_owned(),
            0x2000 => "ac3".to_owned(),
            other => format!("wav_{other:04x}"),
        },
        Codec::Aiff(code) => aiff_codec(code),
    }
}

fn aiff_codec(code: [u8; 4]) -> String {
    let name = String::from_utf8_lossy(&code).trim().to_ascii_lowercase();
    match name.as_str() {
        "none" | "sowt" | "twos" | "raw" | "in24" | "in32" | "fl32" | "fl64" => "pcm".to_owned(),
        "alac" => "alac".to_owned(),
        ".mp3" | "mp3" => "mp3".to_owned(),
        "ima4" => "adpcm".to_owned(),
        "ulaw" => "mulaw".to_owned(),
        "alaw" => "alaw".to_owned(),
        other => other.chars().filter(char::is_ascii_alphanumeric).collect(),
    }
}
