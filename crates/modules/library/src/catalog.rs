use crate::catalog_extra::{browse, by_ids, ids, media_source_from};
use crate::config::shared_db;
use crate::failures::LibraryFailure;
use crate::store::{all, contained, id, one, open_contained, row_path, unsigned};
use crate::{Library, catalog_extra, media, scan, search, views};
use timbre_edge_sqlite::rusqlite::params;
use timbre_kernel::catalog::{
    Album, AlbumDetail, AlbumOrder, Artist, ArtistDetail, Catalog, CatalogSyncPage, Genre,
    KeyedTrack, Lyrics, MediaSource, OpenedMedia, RandomTracksFilter, ScanStatus, SearchResults,
    SearchWindows, Track, TrackKey,
};
use timbre_kernel::{Ctx, Fallible, Page, PageRequest, SyncCursor, page::Window};

impl Catalog for Library {
    fn artists(&self, ctx: &Ctx, page: PageRequest<'_>) -> Fallible<Page<Artist>> {
        let win = Window::new(page)?;
        if !self.can_read(ctx) {
            return Ok(win.page(Vec::new()));
        }
        shared_db(ctx)?.get(ctx)?.read(|sql| {
            ids(
                sql,
                "SELECT id FROM library_artists ORDER BY order_name,id LIMIT ?1 OFFSET ?2",
                params![win.limit(), win.skip()],
                win,
                views::artist,
            )
        })
    }

    fn artist(&self, ctx: &Ctx, artist: &str, albums: PageRequest<'_>) -> Fallible<ArtistDetail> {
        self.require_read(ctx)?;
        let win = Window::new(albums)?;
        let artist = id(artist)?;
        shared_db(ctx)?.get(ctx)?.read(|sql| {
            Ok(ArtistDetail {
                artist: views::artist(sql, artist)?,
                albums: ids(
                    sql,
                    views::ARTIST_ALBUMS,
                    params![artist, win.limit(), win.skip()],
                    win,
                    views::album,
                )?,
            })
        })
    }

    fn album(&self, ctx: &Ctx, album: &str, tracks: PageRequest<'_>) -> Fallible<AlbumDetail> {
        self.require_read(ctx)?;
        let win = Window::new(tracks)?;
        let album = id(album)?;
        shared_db(ctx)?.get(ctx)?.read(|sql| Ok(AlbumDetail {
            album: views::album(sql, album)?,
            tracks: ids(sql, "SELECT id FROM library_tracks WHERE album_id=?1 ORDER BY disc,track_number,id LIMIT ?2 OFFSET ?3", params![album, win.limit(), win.skip()], win, views::track)?,
        }))
    }

    fn track(&self, ctx: &Ctx, track: &str) -> Fallible<Track> {
        self.require_read(ctx)?;
        let track = id(track)?;
        shared_db(ctx)?
            .get(ctx)?
            .read(|sql| views::track(sql, track))
    }

    fn tracks(&self, ctx: &Ctx, tracks: &[&str], page: PageRequest<'_>) -> Fallible<Page<Track>> {
        Window::check_limit(tracks.len())?;
        let win = Window::new(page)?;
        if !self.can_read(ctx) {
            return Ok(win.page(Vec::new()));
        }
        shared_db(ctx)?.get(ctx)?.read_transaction(|sql| {
            by_ids(
                sql,
                tracks,
                "SELECT EXISTS(SELECT 1 FROM library_tracks WHERE id=?1 AND album_id IS NOT NULL)",
                win,
                views::track,
            )
        })
    }

    fn track_durations(
        &self,
        ctx: &Ctx,
        tracks: &[&str],
    ) -> Fallible<Vec<(String, std::time::Duration)>> {
        Window::check_limit(tracks.len())?;
        if tracks.is_empty() || !self.can_read(ctx) {
            return Ok(Vec::new());
        }
        shared_db(ctx)?.get(ctx)?.read_transaction(|sql| {
            let mut found = Vec::new();
            for input in tracks {
                let Ok(track_id) = id(input) else { continue };
                let result = one(
                    sql,
                    "SELECT source FROM library_tracks WHERE id=?1 AND album_id IS NOT NULL",
                    [track_id],
                    |row| row.get::<_, String>(0),
                );
                match result {
                    Ok(raw) => {
                        let source: crate::scan::Source = timbre_edge_sqlite::json::decode(&raw)?;
                        found.push((track_id.to_string(), source.properties.duration));
                    }
                    Err(failure) if failure.status() == 404 => {}
                    Err(failure) => return Err(failure),
                }
            }
            Ok(found)
        })
    }

    fn albums_by_ids(
        &self,
        ctx: &Ctx,
        albums: &[&str],
        page: PageRequest<'_>,
    ) -> Fallible<Page<Album>> {
        Window::check_limit(albums.len())?;
        let win = Window::new(page)?;
        if !self.can_read(ctx) {
            return Ok(win.page(Vec::new()));
        }
        shared_db(ctx)?.get(ctx)?.read_transaction(|sql| {
            by_ids(
                sql,
                albums,
                "SELECT EXISTS(SELECT 1 FROM library_albums WHERE id=?1)",
                win,
                views::album,
            )
        })
    }

    fn artists_by_ids(
        &self,
        ctx: &Ctx,
        artists: &[&str],
        page: PageRequest<'_>,
    ) -> Fallible<Page<Artist>> {
        Window::check_limit(artists.len())?;
        let win = Window::new(page)?;
        if !self.can_read(ctx) {
            return Ok(win.page(Vec::new()));
        }
        shared_db(ctx)?.get(ctx)?.read_transaction(|sql| {
            by_ids(
                sql,
                artists,
                "SELECT EXISTS(SELECT 1 FROM library_artists WHERE id=?1)",
                win,
                views::artist,
            )
        })
    }

    fn albums(
        &self,
        ctx: &Ctx,
        order: AlbumOrder<'_>,
        page: PageRequest<'_>,
    ) -> Fallible<Page<Album>> {
        let win = Window::new(page)?;
        if !self.can_read(ctx) {
            return Ok(win.page(Vec::new()));
        }
        shared_db(ctx)?
            .get(ctx)?
            .read(|sql| browse(sql, &order, win))
    }

    fn genres(&self, ctx: &Ctx, page: PageRequest<'_>) -> Fallible<Page<Genre>> {
        let win = Window::new(page)?;
        if !self.can_read(ctx) {
            return Ok(win.page(Vec::new()));
        }
        shared_db(ctx)?.get(ctx)?.read(|sql| {
            let genres = all(sql, "SELECT g.name,count(DISTINCT t.album_id),count(*) FROM library_track_genres g JOIN library_tracks t ON t.id=g.track_id GROUP BY g.folded_name,g.name ORDER BY g.folded_name,g.name LIMIT ?1 OFFSET ?2", params![win.limit(), win.skip()], |row| Ok(Genre { name: row.get(0)?, album_count: unsigned(row, 1)?, track_count: unsigned(row, 2)? }))?;
            Ok(win.page(genres))
        })
    }

    fn tracks_by_genre(
        &self,
        ctx: &Ctx,
        genre: &str,
        count: usize,
        offset: usize,
    ) -> Fallible<Page<Track>> {
        let win = Window::from_offset(count, offset)?;
        if !self.can_read(ctx) {
            return Ok(win.page(Vec::new()));
        }
        shared_db(ctx)?
            .get(ctx)?
            .read(|sql| catalog_extra::tracks_by_genre(sql, genre, win))
    }

    fn random_tracks(
        &self,
        ctx: &Ctx,
        filter: RandomTracksFilter<'_>,
        limit: usize,
    ) -> Fallible<Vec<Track>> {
        Window::check_limit(limit)?;
        if !self.can_read(ctx) {
            return Ok(Vec::new());
        }
        shared_db(ctx)?
            .get(ctx)?
            .read(|sql| catalog_extra::random_tracks(sql, filter, limit))
    }

    fn artist_tracks(
        &self,
        ctx: &Ctx,
        artist_id: &str,
        page: PageRequest<'_>,
    ) -> Fallible<Page<Track>> {
        self.require_read(ctx)?;
        let win = Window::new(page)?;
        shared_db(ctx)?
            .get(ctx)?
            .read(|sql| catalog_extra::artist_tracks(sql, artist_id, win))
    }

    fn search(&self, ctx: &Ctx, query: &str, windows: SearchWindows) -> Fallible<SearchResults> {
        let artists_win = Window::from_offset(windows.artists.count, windows.artists.offset)?;
        let albums_win = Window::from_offset(windows.albums.count, windows.albums.offset)?;
        let tracks_win = Window::from_offset(windows.tracks.count, windows.tracks.offset)?;
        if !self.can_read(ctx) {
            return Ok(SearchResults {
                artists: artists_win.page(Vec::new()),
                albums: albums_win.page(Vec::new()),
                tracks: tracks_win.page(Vec::new()),
            });
        }
        shared_db(ctx)?
            .get(ctx)?
            .read(|sql| search::find(sql, query, [artists_win, albums_win, tracks_win]))
    }

    fn lyrics(&self, ctx: &Ctx, track: &str, page: PageRequest<'_>) -> Fallible<Page<Lyrics>> {
        self.require_read(ctx)?;
        let track = id(track)?;
        let win = Window::new(page)?;
        shared_db(ctx)?
            .get(ctx)?
            .read(|sql| media::lyrics(sql, track, views::source(sql, track)?.properties, win))
    }

    fn media_source(&self, ctx: &Ctx, track: &str) -> Fallible<MediaSource> {
        self.require_read(ctx)?;
        let track = id(track)?;
        let live_roots = crate::store::active_roots(self.settings.get());
        let (properties, paths) = shared_db(ctx)?.get(ctx)?.read(|sql| {
            let properties = views::source(sql, track)?.properties;
            let paths = all(sql, "SELECT t.canonical,r.path,p.size FROM library_tracks t JOIN library_track_paths p ON t.id=p.track_id JOIN library_roots r ON r.id=p.root_id WHERE t.id=?1 ORDER BY r.ordinal,p.relative", [track], |row| Ok((row_path(row, 0)?, row_path(row, 1)?, unsigned(row, 2)?)))?;
            Ok((properties, paths))
        })?;
        for (path, root, size) in paths {
            if live_roots.iter().any(|live| live == &root)
                && let Ok(path) = contained(&path, &root)
            {
                return Ok(media_source_from(&properties, path, size));
            }
        }
        Err(LibraryFailure::NotFound.boxed())
    }

    fn open_media(&self, ctx: &Ctx, track: &str) -> Fallible<OpenedMedia> {
        self.require_read(ctx)?;
        let track = id(track)?;
        let live_roots = crate::store::active_roots(self.settings.get());
        let (properties, paths) = shared_db(ctx)?.get(ctx)?.read(|sql| {
            let properties = views::source(sql, track)?.properties;
            let paths = all(sql, "SELECT t.canonical,r.path FROM library_tracks t JOIN library_track_paths p ON t.id=p.track_id JOIN library_roots r ON r.id=p.root_id WHERE t.id=?1 ORDER BY r.ordinal,p.relative", [track], |row| Ok((row_path(row, 0)?, row_path(row, 1)?)))?;
            Ok((properties, paths))
        })?;
        for (path, root) in paths {
            if live_roots.iter().any(|live| live == &root)
                && let Ok((file, canonical, size)) = open_contained(&path, &root)
            {
                return Ok(OpenedMedia {
                    file,
                    source: media_source_from(&properties, canonical, size),
                });
            }
        }
        Err(LibraryFailure::NotFound.boxed())
    }

    fn scan_status(&self, ctx: &Ctx) -> Fallible<ScanStatus> {
        if !self.can_read(ctx) {
            return Ok(ScanStatus::default());
        }
        scan::status(self, ctx)
    }

    fn start_scan(&self, ctx: &Ctx, full: bool) -> Fallible<ScanStatus> {
        if !ctx
            .principal()
            .is_some_and(|actor| actor.has(crate::SCAN_PERMISSION))
        {
            ctx.deny_permission(crate::SCAN_PERMISSION);
            return Err(LibraryFailure::Forbidden.boxed());
        }
        scan::start(ctx, self, full)
    }

    fn sync_since(&self, ctx: &Ctx, cursor: SyncCursor, limit: usize) -> Fallible<CatalogSyncPage> {
        crate::sync_read::check_sync_args(cursor, limit)?;
        if !self.can_read(ctx) {
            let reset_required = match cursor {
                SyncCursor::Bootstrap {
                    after_seq,
                    snapshot_seq,
                } => after_seq > 0 || snapshot_seq > 0,
                SyncCursor::Delta(since) => since > 0,
            };
            return Ok(CatalogSyncPage {
                latest_seq: 0,
                next_cursor: SyncCursor::START,
                has_more: false,
                reset_required,
                artists: Vec::new(),
                albums: Vec::new(),
                tracks: Vec::new(),
                tombstones: Vec::new(),
            });
        }
        shared_db(ctx)?
            .get(ctx)?
            .read_transaction(|sql| crate::sync_read::sync_since(sql, cursor, limit))
    }

    fn tracks_by_key(
        &self,
        ctx: &Ctx,
        key: TrackKey,
        values: &[&str],
    ) -> Fallible<Vec<KeyedTrack>> {
        Window::check_limit(values.len())?;
        if values.is_empty() || !self.can_read(ctx) {
            return Ok(Vec::new());
        }
        shared_db(ctx)?
            .get(ctx)?
            .read(|sql| crate::keys::lookup(sql, key, values))
    }

    fn import_dir(&self, ctx: &Ctx) -> Fallible<Option<std::path::PathBuf>> {
        let settings = self
            .settings
            .get()
            .ok_or_else(|| LibraryFailure::NotConfigured.boxed())?;
        crate::imports::dir(ctx, settings)
    }

    fn index_imported(&self, ctx: &Ctx, path: &std::path::Path) -> Fallible<Option<String>> {
        crate::imports::index(ctx, &crate::state(ctx)?, path)
    }
}
