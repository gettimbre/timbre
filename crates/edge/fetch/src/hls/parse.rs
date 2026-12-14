//! Pure HLS (RFC 8216) media-playlist line parser.

use super::sniff::canonical_init_map_key;
use super::tags::{
    check_encryption_tag, detect_container, parse_byte_range, parse_extinf_duration, parse_map_tag,
    playlist_invalid,
};
use super::{HlsParseOptions, HlsPlaylist, HlsSegment, MAX_HLS_SEGMENTS};
use crate::failures::FetchFailure;
use crate::url::ParsedUrl;
use std::time::Duration;
use timbre_kernel::Fallible;
use timbre_kernel::media::ByteSpan;

/// Parse an HLS VOD media playlist, resolving all segment and `#EXT-X-MAP`
/// URIs against `manifest_url`.
///
/// Rejects master playlists (`#EXT-X-STREAM-INF`), live playlists missing
/// `#EXT-X-ENDLIST`, and encrypted playlists (`#EXT-X-KEY` with
/// `METHOD != NONE`).
///
/// # Errors
/// Returns `fetch.invalid_url`, `fetch.playlist_invalid`,
/// `fetch.master_playlist_unsupported`, `fetch.live_playlist_unsupported`,
/// or `fetch.drm_encrypted`.
pub fn parse_media_playlist(manifest_url: &str, body: &str) -> Fallible<HlsPlaylist> {
    parse_media_playlist_with_options(manifest_url, body, HlsParseOptions::default())
}

/// Parse an HLS media playlist with explicit [`HlsParseOptions`] (for example
/// `allow_live: true` for live internet radio HLS feeds).
///
/// # Errors
/// Returns `fetch.invalid_url`, `fetch.playlist_invalid`,
/// `fetch.master_playlist_unsupported`, `fetch.live_playlist_unsupported`,
/// or `fetch.drm_encrypted`.
pub fn parse_media_playlist_with_options(
    manifest_url: &str,
    body: &str,
    options: HlsParseOptions,
) -> Fallible<HlsPlaylist> {
    let base_url = ParsedUrl::parse(manifest_url)?;
    let stripped = body.strip_prefix('\u{feff}').unwrap_or(body);
    let mut state = ParserState::new(base_url);

    for raw_line in stripped.lines() {
        let line = raw_line.trim_end_matches('\r').trim();
        if !line.is_empty() {
            state.process_line(line)?;
        }
    }

    state.finish(options)
}

struct ParserState {
    base_url: ParsedUrl,
    saw_header: bool,
    has_endlist: bool,
    media_sequence: u64,
    target_duration: Option<Duration>,
    first_init_map: Option<(String, Option<ByteSpan>)>,
    current_init_map: Option<(String, Option<ByteSpan>)>,
    pending_duration: Option<Duration>,
    pending_byte_range: Option<ByteSpan>,
    last_byte_range_end: Option<u64>,
    segments: Vec<HlsSegment>,
    parsed_seg_urls: Vec<ParsedUrl>,
    total_duration: Duration,
}

impl ParserState {
    fn new(base_url: ParsedUrl) -> Self {
        Self {
            base_url,
            saw_header: false,
            has_endlist: false,
            media_sequence: 0,
            target_duration: None,
            first_init_map: None,
            current_init_map: None,
            pending_duration: None,
            pending_byte_range: None,
            last_byte_range_end: None,
            segments: Vec::new(),
            parsed_seg_urls: Vec::new(),
            total_duration: Duration::ZERO,
        }
    }

    fn process_line(&mut self, line: &str) -> Fallible {
        if !self.saw_header {
            if line != "#EXTM3U" {
                return Err(playlist_invalid("playlist must begin with `#EXTM3U`"));
            }
            self.saw_header = true;
            return Ok(());
        }
        if line.starts_with('#') {
            self.process_tag(line)
        } else {
            self.push_segment(line)
        }
    }

    fn process_tag(&mut self, line: &str) -> Fallible {
        if line.starts_with("#EXT-X-STREAM-INF:") || line.starts_with("#EXT-X-I-FRAME-STREAM-INF:")
        {
            return Err(FetchFailure::MasterPlaylistUnsupported.boxed());
        }
        if let Some(attrs) = line
            .strip_prefix("#EXT-X-KEY:")
            .or_else(|| line.strip_prefix("#EXT-X-SESSION-KEY:"))
        {
            return check_encryption_tag(attrs);
        }
        if line == "#EXT-X-DISCONTINUITY" {
            return Err(playlist_invalid(
                "`#EXT-X-DISCONTINUITY` is not supported in raw-copy HLS streams",
            ));
        }
        if line == "#EXT-X-ENDLIST" {
            self.has_endlist = true;
        } else if let Some(val) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            self.media_sequence = val
                .trim()
                .parse::<u64>()
                .map_err(|_| playlist_invalid("invalid `#EXT-X-MEDIA-SEQUENCE` integer"))?;
        } else if let Some(val) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
            let secs = val
                .trim()
                .parse::<u64>()
                .map_err(|_| playlist_invalid("invalid `#EXT-X-TARGETDURATION` integer"))?;
            self.target_duration = Some(Duration::from_secs(secs));
        } else if let Some(attrs) = line.strip_prefix("#EXT-X-MAP:") {
            let entry = parse_map_tag(&self.base_url, attrs)?;
            if let Some(first) = &self.first_init_map {
                let first_key = canonical_init_map_key(&first.0, first.1);
                let next_key = canonical_init_map_key(&entry.0, entry.1);
                if first_key != next_key {
                    return Err(playlist_invalid(
                        "multiple distinct `#EXT-X-MAP` initialization segments are not supported",
                    ));
                }
            } else {
                self.first_init_map = Some(entry.clone());
            }
            self.current_init_map = Some(entry);
        } else if let Some(val) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            let span = parse_byte_range(val.trim(), self.last_byte_range_end)?;
            self.last_byte_range_end = span.end().checked_add(1);
            self.pending_byte_range = Some(span);
        } else if let Some(val) = line.strip_prefix("#EXTINF:") {
            let dur_str = val.split(',').next().unwrap_or("").trim();
            self.pending_duration = Some(parse_extinf_duration(dur_str)?);
        }
        Ok(())
    }

    fn push_segment(&mut self, uri_line: &str) -> Fallible {
        let Some(duration) = self.pending_duration.take() else {
            return Err(playlist_invalid(
                "segment URI encountered without preceding `#EXTINF`",
            ));
        };
        if self.segments.len() >= MAX_HLS_SEGMENTS {
            return Err(playlist_invalid("playlist exceeds maximum segment count"));
        }
        let resolved = self.base_url.resolve(uri_line)?;
        let (init_map_uri, init_map_byte_range) = match &self.current_init_map {
            Some((uri, span)) => (Some(uri.clone()), *span),
            None => (None, None),
        };
        self.total_duration = self.total_duration.saturating_add(duration);
        self.segments.push(HlsSegment {
            uri: resolved.to_url_string(),
            duration,
            byte_range: self.pending_byte_range.take(),
            init_map_uri,
            init_map_byte_range,
        });
        self.parsed_seg_urls.push(resolved);
        Ok(())
    }

    fn finish(self, options: HlsParseOptions) -> Fallible<HlsPlaylist> {
        if !self.saw_header {
            return Err(playlist_invalid("playlist is empty"));
        }
        if !self.has_endlist && !options.allow_live {
            return Err(FetchFailure::LivePlaylistUnsupported.boxed());
        }
        if self.segments.is_empty() {
            return Err(playlist_invalid("media playlist contains no segments"));
        }
        let (init_map_uri, init_map_byte_range) = match self.first_init_map {
            Some((uri, span)) => (Some(uri), span),
            None => (None, None),
        };
        let container = detect_container(&self.parsed_seg_urls, init_map_uri.is_some());
        Ok(HlsPlaylist {
            media_sequence: self.media_sequence,
            target_duration: self.target_duration,
            init_map_uri,
            init_map_byte_range,
            segments: self.segments,
            container,
            total_duration: self.total_duration,
            is_vod: self.has_endlist,
            origin: self.base_url.origin(),
        })
    }
}
