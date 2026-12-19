//! Local library lookup for fallback and Smart Source resolution.

use super::latin::transliterate;
use super::matching::{Candidate, TrackFacts, assess, title_words};
use super::priority::local_quality_rank;
use super::resolve::{NO_MATCH, miss, skipped};
use timbre_kernel::catalog::{Catalog, SearchWindow, SearchWindows, TrackKey};
use timbre_kernel::providers::{FallbackTarget, LIBRARY_SOURCE, MatchMethod, ResolvedFallback};
use timbre_kernel::{Ctx, Fallible};

const LIBRARY_SEARCH_LIMIT: usize = 50;

/// Build library-friendly FTS queries. Local `library_fts` matches each
/// query as a quoted phrase inside one column (`name`, `artist`, or `album`),
/// so searching `"artist title"` as a single string misses tracks without ISRC.
fn library_queries(facts: &TrackFacts) -> Vec<String> {
    let mut queries = Vec::new();
    let mut push = |raw: String| {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !queries.iter().any(|existing| existing == trimmed) {
            queries.push(trimmed.to_owned());
        }
    };
    let clean_title = title_words(&facts.title).join(" ");
    if !clean_title.is_empty() {
        let latin = clean_title
            .split(' ')
            .map(|word| transliterate(word, false))
            .collect::<Vec<_>>()
            .join(" ");
        push(clean_title);
        push(latin);
    }
    push(facts.title.clone());
    if let Some(artist) = &facts.artist {
        let latin = artist
            .split_whitespace()
            .map(|word| transliterate(word, false))
            .collect::<Vec<_>>()
            .join(" ");
        push(artist.clone());
        push(latin);
    }
    for q in facts.queries() {
        push(q);
    }
    queries
}

/// `None` when there is no library to ask.
pub(super) async fn from_library(
    ctx: &Ctx,
    facts: &TrackFacts,
) -> Fallible<Option<Result<ResolvedFallback, String>>> {
    let Some(catalog) = ctx.ports().get::<dyn Catalog>() else {
        return Ok(None);
    };
    let facts = facts.clone();
    let work_ctx = ctx.clone();
    let found = ctx
        .blocking(move || library_match(&work_ctx, &*catalog, &facts))
        .await?;
    Ok(Some(match found {
        Ok(Some(found)) => Ok(found),
        Ok(None) => Err(miss(LIBRARY_SOURCE, NO_MATCH)),
        Err(failure) => {
            skipped(ctx, LIBRARY_SOURCE, &*failure);
            Err(miss(LIBRARY_SOURCE, failure.code().as_str()))
        }
    }))
}

fn library_match(
    ctx: &Ctx,
    catalog: &dyn Catalog,
    facts: &TrackFacts,
) -> Fallible<Option<ResolvedFallback>> {
    let library = |track_id: String, match_method: MatchMethod| ResolvedFallback {
        target: FallbackTarget::Library { track_id },
        match_method,
    };
    if let Some(isrc) = &facts.isrc
        && let Some((_, track_id)) = catalog
            .tracks_by_key(ctx, TrackKey::Isrc, &[isrc.as_str()])?
            .into_iter()
            .map(|hit| {
                let rank = catalog
                    .track(ctx, &hit.track_id)
                    .ok()
                    .map_or((0_u8, 0_u32), |tr| local_quality_rank(&tr));
                (rank, hit.track_id)
            })
            .max_by_key(|(rank, _)| *rank)
    {
        return Ok(Some(library(track_id, MatchMethod::Isrc)));
    }
    for query in library_queries(facts) {
        let windows = SearchWindows {
            tracks: SearchWindow {
                count: LIBRARY_SEARCH_LIMIT,
                offset: 0,
            },
            ..SearchWindows::default()
        };
        let found = catalog.search(ctx, &query, windows)?;
        let best = found
            .tracks
            .items
            .iter()
            .filter_map(|track| {
                let candidate = Candidate {
                    title: &track.title,
                    artist: &track.display_artist,
                    duration_ms: u64::try_from(track.duration.as_millis()).ok(),
                    isrcs: &track.isrc,
                    preview: false,
                };
                assess(facts, &candidate)
                    .map(|verdict| (local_quality_rank(track), verdict, track.id.clone()))
            })
            .max_by_key(|(quality, verdict, _)| (*quality, verdict.score));
        if let Some((_, verdict, id)) = best {
            return Ok(Some(library(id, verdict.method)));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use timbre_kernel::catalog::{
        Album, AlbumDetail, AlbumOrder, Artist, ArtistDetail, CatalogSyncPage, Genre, Lyrics,
        MediaSource, OpenedMedia, RandomTracksFilter, ScanStatus, SearchResults, Track,
    };
    use timbre_kernel::{Page, PageRequest, Port, SyncCursor};

    struct SingleColumnFtsCatalog {
        track: Track,
    }

    impl Port for SingleColumnFtsCatalog {}

    impl Catalog for SingleColumnFtsCatalog {
        fn artists(&self, _: &Ctx, _: PageRequest<'_>) -> Fallible<Page<Artist>> {
            unreachable!()
        }
        fn artist(&self, _: &Ctx, _: &str, _: PageRequest<'_>) -> Fallible<ArtistDetail> {
            unreachable!()
        }
        fn album(&self, _: &Ctx, _: &str, _: PageRequest<'_>) -> Fallible<AlbumDetail> {
            unreachable!()
        }
        fn track(&self, _: &Ctx, _: &str) -> Fallible<Track> {
            Ok(self.track.clone())
        }
        fn tracks(&self, _: &Ctx, _: &[&str], _: PageRequest<'_>) -> Fallible<Page<Track>> {
            unreachable!()
        }
        fn track_durations(&self, _: &Ctx, _: &[&str]) -> Fallible<Vec<(String, Duration)>> {
            unreachable!()
        }
        fn albums_by_ids(&self, _: &Ctx, _: &[&str], _: PageRequest<'_>) -> Fallible<Page<Album>> {
            unreachable!()
        }
        fn artists_by_ids(
            &self,
            _: &Ctx,
            _: &[&str],
            _: PageRequest<'_>,
        ) -> Fallible<Page<Artist>> {
            unreachable!()
        }
        fn albums(&self, _: &Ctx, _: AlbumOrder<'_>, _: PageRequest<'_>) -> Fallible<Page<Album>> {
            unreachable!()
        }
        fn genres(&self, _: &Ctx, _: PageRequest<'_>) -> Fallible<Page<Genre>> {
            unreachable!()
        }
        fn tracks_by_genre(&self, _: &Ctx, _: &str, _: usize, _: usize) -> Fallible<Page<Track>> {
            unreachable!()
        }
        fn random_tracks(
            &self,
            _: &Ctx,
            _: RandomTracksFilter<'_>,
            _: usize,
        ) -> Fallible<Vec<Track>> {
            unreachable!()
        }
        fn artist_tracks(&self, _: &Ctx, _: &str, _: PageRequest<'_>) -> Fallible<Page<Track>> {
            unreachable!()
        }
        fn search(&self, _: &Ctx, query: &str, _: SearchWindows) -> Fallible<SearchResults> {
            // Simulate SQLite FTS5 single-column quoted phrase matching:
            // "artist title" fails because artist and title live in separate columns.
            let q = query.to_ascii_lowercase();
            let title = self.track.title.to_ascii_lowercase();
            let artist = self.track.display_artist.to_ascii_lowercase();
            let hit = title.contains(&q) || artist.contains(&q);
            Ok(SearchResults {
                artists: Page {
                    items: Vec::new(),
                    next: None,
                },
                albums: Page {
                    items: Vec::new(),
                    next: None,
                },
                tracks: Page {
                    items: if hit {
                        vec![self.track.clone()]
                    } else {
                        Vec::new()
                    },
                    next: None,
                },
            })
        }
        fn lyrics(&self, _: &Ctx, _: &str, _: PageRequest<'_>) -> Fallible<Page<Lyrics>> {
            unreachable!()
        }
        fn media_source(&self, _: &Ctx, _: &str) -> Fallible<MediaSource> {
            unreachable!()
        }
        fn open_media(&self, _: &Ctx, _: &str) -> Fallible<OpenedMedia> {
            unreachable!()
        }
        fn scan_status(&self, _: &Ctx) -> Fallible<ScanStatus> {
            unreachable!()
        }
        fn start_scan(&self, _: &Ctx, _: bool) -> Fallible<ScanStatus> {
            unreachable!()
        }
        fn sync_since(&self, _: &Ctx, _: SyncCursor, _: usize) -> Fallible<CatalogSyncPage> {
            unreachable!()
        }
    }

    #[test]
    fn library_match_finds_track_without_isrc_under_single_column_fts() {
        let track = Track {
            id: "42".to_owned(),
            title: "Midnight Signal".to_owned(),
            sort_name: None,
            album_id: "7".to_owned(),
            album: "Demo".to_owned(),
            display_artist: "Quiet Artist".to_owned(),
            display_album_artist: "Quiet Artist".to_owned(),
            display_composer: String::new(),
            credits: Vec::new(),
            track_number: Some(1),
            disc_number: Some(1),
            year: Some(2026),
            genres: Vec::new(),
            musicbrainz_id: None,
            isrc: Vec::new(),
            moods: Vec::new(),
            bpm: None,
            comment: None,
            media_type: None,
            explicit_status: None,
            movements: Vec::new(),
            groupings: Vec::new(),
            works: Vec::new(),
            show_movement: None,
            replay_gain: timbre_kernel::catalog::ReplayGain::default(),
            cover_art: None,
            duration: Duration::from_secs(182),
            size: 10_000_000,
            bitrate_kbps: Some(900),
            sample_rate: Some(44_100),
            channels: Some(2),
            bit_depth: Some(16),
            suffix: "flac".to_owned(),
            container: Some("flac".to_owned()),
            codec: Some("flac".to_owned()),
            validator: None,
            created: std::time::SystemTime::UNIX_EPOCH,
        };
        let catalog = SingleColumnFtsCatalog { track };
        let facts = TrackFacts::new("Midnight Signal", Some("Quiet Artist"), Some(182_500), None)
            .expect("valid facts");
        let rt = std::sync::Arc::new(timbre_kernel::ThreadRuntime::new());
        let kernel = timbre_kernel::Registry::new().finish_with_resources(
            timbre_kernel::Logger::new(
                timbre_kernel::LogFilter::parse("error").expect("filter"),
                timbre_kernel::Format::Json,
                Box::new(std::io::sink()),
                std::time::SystemTime::now,
            ),
            rt,
            timbre_kernel::Resources::default(),
        );
        let ctx = Ctx::root(&kernel);
        let found = library_match(&ctx, &catalog, &facts).expect("match ok");
        assert_eq!(
            found,
            Some(ResolvedFallback {
                target: FallbackTarget::Library {
                    track_id: "42".to_owned()
                },
                match_method: MatchMethod::Metadata,
            })
        );
    }
}
