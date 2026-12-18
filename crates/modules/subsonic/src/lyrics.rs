//! Lyrics OpenSubsonic endpoints (`getLyrics` and `getLyricsBySongId`).

use crate::remote;
use crate::support::{SubsonicError, actor, blocking_payload};
use timbre_edge_subsonic::convert::{lyrics_to_structured, structured_lyrics};
use timbre_edge_subsonic::model::{LyricsListWire, Payload};
use timbre_edge_subsonic::model_media::LyricsWire;
use timbre_edge_subsonic::params;
use timbre_kernel::catalog::{Catalog, SearchWindow, SearchWindows};
use timbre_kernel::entity::{EntityKind, EntityRef};
use timbre_kernel::http::{Request, Response};
use timbre_kernel::lyrics::LyricsEnricher;
use timbre_kernel::providers::ProviderDiscovery;
use timbre_kernel::{BoxFuture, Ctx, Fallible, MAX_PAGE_LIMIT, PageRequest, block_on};

pub(crate) fn get_lyrics(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    blocking_payload(ctx, req, |ctx, req| {
        let catalog = ctx
            .ports()
            .get::<dyn Catalog>()
            .ok_or_else(SubsonicError::unavailable)?;
        let artist = params::bounded_query(req, "artist")
            .map_err(|_| SubsonicError::missing("Parameter `artist` exceeds maximum length."))?
            .filter(|s| !s.is_empty());
        let title = params::bounded_query(req, "title")
            .map_err(|_| SubsonicError::missing("Parameter `title` exceeds maximum length."))?
            .filter(|s| !s.is_empty());
        let query = match (title, artist) {
            (Some(t), _) => t,
            (None, Some(a)) => a,
            (None, None) => {
                return Ok(Payload::Lyrics(LyricsWire {
                    artist: None,
                    title: None,
                    value: String::new(),
                }));
            }
        };
        let found = catalog.search(
            ctx,
            query,
            SearchWindows {
                artists: SearchWindow::default(),
                albums: SearchWindow::default(),
                tracks: SearchWindow {
                    count: 50,
                    offset: 0,
                },
            },
        )?;
        let matched = found.tracks.items.iter().find(|track| {
            let title_ok = title.is_none_or(|t| track.title.eq_ignore_ascii_case(t));
            let artist_ok = artist.is_none_or(|a| {
                track.display_artist.eq_ignore_ascii_case(a)
                    || track
                        .credits
                        .iter()
                        .any(|c| c.artist.name.eq_ignore_ascii_case(a))
            });
            title_ok && artist_ok
        });
        let Some(track) = matched else {
            return Ok(Payload::Lyrics(LyricsWire {
                artist: artist.map(str::to_owned),
                title: title.map(str::to_owned),
                value: String::new(),
            }));
        };
        let items = if let Some(enricher) = ctx.ports().get::<dyn LyricsEnricher>() {
            let user = actor(ctx);
            block_on(enricher.resolve_local(ctx, user.as_ref(), &track.id))?
        } else {
            catalog
                .lyrics(
                    ctx,
                    &track.id,
                    PageRequest {
                        limit: 16,
                        cursor: None,
                    },
                )?
                .items
        };
        let value = items.first().map_or_default(|l| {
            l.lines
                .iter()
                .map(|line| line.text.as_ref())
                .collect::<Vec<&str>>()
                .join("\n")
        });
        Ok(Payload::Lyrics(LyricsWire {
            artist: Some(track.display_artist.clone()),
            title: Some(track.title.clone()),
            value,
        }))
    })
}

pub(crate) fn get_lyrics_by_song_id(ctx: Ctx, req: Request) -> BoxFuture<Fallible<Response>> {
    blocking_payload(ctx, req, |ctx, req| {
        let wire_id = params::required_str(req, "id")
            .ok_or_else(|| SubsonicError::missing("Required parameter `id` is missing."))?;
        let id = remote::track_raw(ctx, wire_id).ok_or_else(SubsonicError::not_found)?;
        if remote::is_remote_raw(id) {
            return remote_lyrics(ctx, id);
        }
        let catalog = ctx
            .ports()
            .get::<dyn Catalog>()
            .ok_or_else(SubsonicError::unavailable)?;
        let track = catalog.track(ctx, id)?;
        let mut structured = Vec::new();
        if let Some(enricher) = ctx.ports().get::<dyn LyricsEnricher>() {
            let user = actor(ctx);
            let found = block_on(enricher.resolve_local(ctx, user.as_ref(), &track.id))?;
            for lyrics in &found {
                structured.push(lyrics_to_structured(&track, lyrics));
            }
        } else {
            let mut cursor = None;
            for _ in 0..10 {
                let page = catalog.lyrics(
                    ctx,
                    &track.id,
                    PageRequest {
                        limit: MAX_PAGE_LIMIT,
                        cursor: cursor.as_ref(),
                    },
                )?;
                for lyrics in &page.items {
                    structured.push(lyrics_to_structured(&track, lyrics));
                }
                cursor = page.next;
                if cursor.is_none() {
                    break;
                }
            }
        }
        Ok(Payload::LyricsList(LyricsListWire {
            structured_lyrics: structured,
        }))
    })
}

fn remote_lyrics(ctx: &Ctx, id: &str) -> Result<Payload, SubsonicError> {
    let user = actor(ctx).ok_or_else(SubsonicError::forbidden)?;
    let track =
        EntityRef::parse_wire(EntityKind::Track, id).map_err(|_| SubsonicError::not_found())?;
    let found = if let Some(enricher) = ctx.ports().get::<dyn LyricsEnricher>() {
        block_on(enricher.resolve_remote(ctx, &user, track))?
    } else {
        let discovery = ctx
            .ports()
            .get::<dyn ProviderDiscovery>()
            .ok_or_else(SubsonicError::unavailable)?;
        block_on(discovery.lyrics(ctx, &user, track))?
    };
    let snapshot = remote::snapshot(ctx, &user, id).unwrap_or_default();
    let artist = snapshot
        .artists
        .iter()
        .map(|a| a.name.as_str())
        .collect::<Vec<&str>>()
        .join(", ");
    Ok(Payload::LyricsList(LyricsListWire {
        structured_lyrics: found
            .iter()
            .map(|lyrics| structured_lyrics(&artist, &snapshot.title, lyrics))
            .collect(),
    }))
}
