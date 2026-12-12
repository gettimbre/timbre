//! Fake catalog and activity ports for `subsonic` behavioral tests.

#![expect(
    clippy::unwrap_used,
    reason = "test fixture setup failures must fail the test"
)]

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use timbre_kernel::activity::{
    Activity, ActivitySyncPage, AlbumActivityList, AlbumStats, Bookmark, ItemKind, NowPlayingEntry,
    PlayQueue, RatedItem, SaveBookmark, SavePlayQueue, Scrobble, StarredItem, TrackStats,
};
use timbre_kernel::catalog::{
    Album, AlbumDetail, AlbumOrder, Artist, ArtistDetail, Catalog, CatalogSyncPage, Genre, Lyrics,
    MediaSource, OpenedMedia, RandomTracksFilter, ReplayGain, ScanStatus, SearchResults,
    SearchWindows, Track,
};
use timbre_kernel::identity::UserName;
use timbre_kernel::page::{Page, PageRequest};
use timbre_kernel::{Ctx, Fallible, Port, SyncCursor};

pub(crate) struct FakeActivity;
impl Port for FakeActivity {}
impl Activity for FakeActivity {
    fn star(&self, _: &Ctx, _: &UserName, _: ItemKind, _: &[&str]) -> Fallible {
        Ok(())
    }
    fn unstar(&self, _: &Ctx, _: &UserName, _: ItemKind, _: &[&str]) -> Fallible {
        Ok(())
    }
    fn starred(
        &self,
        _: &Ctx,
        _: &UserName,
        _: ItemKind,
        _: PageRequest<'_>,
    ) -> Fallible<Page<StarredItem>> {
        Ok(Page {
            items: Vec::new(),
            next: None,
        })
    }
    fn starred_by_ids(
        &self,
        _: &Ctx,
        _: &UserName,
        _: ItemKind,
        _: &[&str],
    ) -> Fallible<Vec<StarredItem>> {
        Ok(Vec::new())
    }
    fn set_rating(&self, _: &Ctx, _: &UserName, _: ItemKind, _: &str, _: u8) -> Fallible {
        Ok(())
    }
    fn ratings(&self, _: &Ctx, _: &UserName, _: ItemKind, _: &[&str]) -> Fallible<Vec<RatedItem>> {
        Ok(Vec::new())
    }
    fn scrobble(&self, _: &Ctx, _: &UserName, _: &Scrobble<'_>) -> Fallible {
        Ok(())
    }
    fn now_playing(
        &self,
        _: &Ctx,
        user: Option<&UserName>,
        _: PageRequest<'_>,
    ) -> Fallible<Page<NowPlayingEntry>> {
        let all = vec![
            NowPlayingEntry {
                user: UserName::normalize("alice").unwrap(),
                track: "t1".to_owned(),
                client: "Lantern".to_owned(),
                updated_at: SystemTime::now(),
            },
            NowPlayingEntry {
                user: UserName::normalize("admin").unwrap(),
                track: "t1".to_owned(),
                client: "Feishin".to_owned(),
                updated_at: SystemTime::now(),
            },
        ];
        let items = match user {
            Some(u) => all.into_iter().filter(|e| e.user == *u).collect(),
            None => all,
        };
        Ok(Page { items, next: None })
    }
    fn track_stats(&self, _: &Ctx, _: &UserName, _: &[&str]) -> Fallible<Vec<TrackStats>> {
        Ok(Vec::new())
    }
    fn album_stats(&self, _: &Ctx, _: &UserName, _: &[&str]) -> Fallible<Vec<AlbumStats>> {
        Ok(Vec::new())
    }
    fn top_tracks(
        &self,
        _: &Ctx,
        _: Option<&UserName>,
        _: PageRequest<'_>,
    ) -> Fallible<Page<TrackStats>> {
        Ok(Page {
            items: Vec::new(),
            next: None,
        })
    }
    fn albums(
        &self,
        _: &Ctx,
        _: &UserName,
        _: AlbumActivityList,
        _: PageRequest<'_>,
    ) -> Fallible<Page<String>> {
        Ok(Page {
            items: Vec::new(),
            next: None,
        })
    }
    fn play_queue(&self, _: &Ctx, _: &UserName) -> Fallible<Option<PlayQueue>> {
        Ok(None)
    }
    fn save_play_queue(&self, _: &Ctx, _: &UserName, _: &SavePlayQueue<'_>) -> Fallible {
        Ok(())
    }
    fn bookmarks(&self, _: &Ctx, _: &UserName, _: PageRequest<'_>) -> Fallible<Page<Bookmark>> {
        Ok(Page {
            items: Vec::new(),
            next: None,
        })
    }
    fn save_bookmark(&self, _: &Ctx, _: &UserName, _: &SaveBookmark<'_>) -> Fallible {
        Ok(())
    }
    fn delete_bookmark(&self, _: &Ctx, _: &UserName, _: &str) -> Fallible {
        Ok(())
    }
    fn sync_since(
        &self,
        _: &Ctx,
        _: &UserName,
        _: SyncCursor,
        _: usize,
    ) -> Fallible<ActivitySyncPage> {
        unreachable!()
    }
}

pub(crate) struct FakeCatalog;
impl Port for FakeCatalog {}
impl Catalog for FakeCatalog {
    fn artists(&self, _: &Ctx, _: PageRequest<'_>) -> Fallible<Page<Artist>> {
        Ok(Page {
            items: Vec::new(),
            next: None,
        })
    }
    fn artist(&self, _: &Ctx, _: &str, _: PageRequest<'_>) -> Fallible<ArtistDetail> {
        unreachable!()
    }
    fn album(&self, _: &Ctx, _: &str, _: PageRequest<'_>) -> Fallible<AlbumDetail> {
        unreachable!()
    }
    fn track(&self, _: &Ctx, id: &str) -> Fallible<Track> {
        Ok(sample_track(id))
    }
    fn tracks(&self, _: &Ctx, ids: &[&str], _: PageRequest<'_>) -> Fallible<Page<Track>> {
        Ok(Page {
            items: ids.iter().map(|id| sample_track(id)).collect(),
            next: None,
        })
    }
    fn track_durations(&self, _: &Ctx, _: &[&str]) -> Fallible<Vec<(String, Duration)>> {
        Ok(Vec::new())
    }
    fn albums_by_ids(&self, _: &Ctx, _: &[&str], _: PageRequest<'_>) -> Fallible<Page<Album>> {
        Ok(Page {
            items: Vec::new(),
            next: None,
        })
    }
    fn artists_by_ids(&self, _: &Ctx, _: &[&str], _: PageRequest<'_>) -> Fallible<Page<Artist>> {
        Ok(Page {
            items: Vec::new(),
            next: None,
        })
    }
    fn albums(&self, _: &Ctx, _: AlbumOrder<'_>, _: PageRequest<'_>) -> Fallible<Page<Album>> {
        Ok(Page {
            items: Vec::new(),
            next: None,
        })
    }
    fn genres(&self, _: &Ctx, _: PageRequest<'_>) -> Fallible<Page<Genre>> {
        Ok(Page {
            items: Vec::new(),
            next: None,
        })
    }
    fn tracks_by_genre(&self, _: &Ctx, _: &str, _: usize, _: usize) -> Fallible<Page<Track>> {
        Ok(Page {
            items: Vec::new(),
            next: None,
        })
    }
    fn random_tracks(&self, _: &Ctx, _: RandomTracksFilter<'_>, _: usize) -> Fallible<Vec<Track>> {
        Ok(Vec::new())
    }
    fn artist_tracks(&self, _: &Ctx, _: &str, _: PageRequest<'_>) -> Fallible<Page<Track>> {
        Ok(Page {
            items: Vec::new(),
            next: None,
        })
    }
    fn search(&self, _: &Ctx, _: &str, _: SearchWindows) -> Fallible<SearchResults> {
        unreachable!()
    }
    fn lyrics(&self, _: &Ctx, _: &str, _: PageRequest<'_>) -> Fallible<Page<Lyrics>> {
        Ok(Page {
            items: Vec::new(),
            next: None,
        })
    }
    fn media_source(&self, _: &Ctx, _: &str) -> Fallible<MediaSource> {
        Ok(MediaSource {
            path: PathBuf::from("t1.flac"),
            container: "flac".to_owned(),
            codec: "flac".to_owned(),
            bitrate_kbps: Some(900),
            sample_rate: Some(44_100),
            channels: Some(2),
            bit_depth: Some(16),
            duration: Duration::from_secs(180),
            size: 20_000_000,
        })
    }
    fn open_media(&self, _: &Ctx, _: &str) -> Fallible<OpenedMedia> {
        unreachable!()
    }
    fn scan_status(&self, _: &Ctx) -> Fallible<ScanStatus> {
        Ok(ScanStatus::default())
    }
    fn start_scan(&self, _: &Ctx, _: bool) -> Fallible<ScanStatus> {
        Ok(ScanStatus::default())
    }
    fn sync_since(&self, _: &Ctx, _: SyncCursor, _: usize) -> Fallible<CatalogSyncPage> {
        unreachable!()
    }
}

fn sample_track(id: &str) -> Track {
    Track {
        id: id.to_owned(),
        title: format!("Track {id}"),
        sort_name: None,
        album_id: "al1".to_owned(),
        album: "Album".to_owned(),
        display_artist: "Artist".to_owned(),
        display_album_artist: "Artist".to_owned(),
        display_composer: String::new(),
        credits: Vec::new(),
        track_number: Some(1),
        disc_number: Some(1),
        year: Some(2025),
        genres: vec!["Ambient".to_owned()],
        musicbrainz_id: None,
        isrc: Vec::new(),
        moods: Vec::new(),
        bpm: None,
        comment: None,
        media_type: Some("song".to_owned()),
        explicit_status: None,
        movements: Vec::new(),
        groupings: Vec::new(),
        works: Vec::new(),
        show_movement: None,
        replay_gain: ReplayGain::default(),
        cover_art: None,
        duration: Duration::from_secs(180),
        size: 1024,
        bitrate_kbps: Some(320),
        sample_rate: Some(44_100),
        channels: Some(2),
        bit_depth: Some(16),
        suffix: "flac".to_owned(),
        container: Some("flac".to_owned()),
        codec: Some("flac".to_owned()),
        validator: None,
        created: UNIX_EPOCH,
    }
}
