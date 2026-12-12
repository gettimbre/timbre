//! Contract fuzz target for the `edge/fetch` HLS M3U8 media-playlist parser
//! and URL normalizer.

use std::time::Duration;
use timbre_edge_fetch::fuzzing::{hls_parse, hls_parse_allow_live, parse_url, resolve_url};
use timbre_edge_fetch::seek_segment;

const BASE_MANIFEST: &str = "https://media.example.com/hls/track/playlist.m3u8";

/// Exercise the shipped HLS media-playlist parser and URL resolver on untrusted
/// input bytes, checking playlist duration, seek monotonicity, and URI safety.
///
/// # Panics
/// Panics if a parsed playlist violates non-empty segment, monotonic seek, or
/// URL normalization invariants.
pub fn hls_m3u8(data: &[u8]) {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };

    if let Ok(playlist) = hls_parse(BASE_MANIFEST, text) {
        assert!(
            !playlist.segments.is_empty(),
            "accepted VOD playlist must have at least one segment"
        );
        assert!(
            playlist.is_vod,
            "strict VOD parser must only accept playlists with #EXT-X-ENDLIST"
        );
        let sum: Duration = playlist.segments.iter().map(|s| s.duration).sum();
        assert_eq!(
            playlist.total_duration, sum,
            "total_duration must equal sum of segment durations"
        );

        let (idx0, start0) = seek_segment(&playlist, Duration::ZERO);
        assert_eq!(idx0, 0);
        assert_eq!(start0, Duration::ZERO);

        let half = playlist.total_duration / 2;
        let (idx_half, start_half) = seek_segment(&playlist, half);
        assert!(idx_half < playlist.segments.len());
        assert!(
            start_half <= half,
            "seek actual_start {start_half:?} exceeded target {half:?}"
        );

        // A segment may last a full day, so no fixed offset is past the end.
        let last = playlist.segments.len() - 1;
        let past_end = playlist
            .total_duration
            .saturating_add(Duration::from_secs(1));
        let mut ends = vec![past_end];
        // Offset zero means the first segment even when every segment is empty.
        if !playlist.total_duration.is_zero() {
            ends.push(playlist.total_duration);
        }
        for end in ends {
            let (idx_end, start_end) = seek_segment(&playlist, end);
            assert_eq!(
                idx_end, last,
                "seek to {end:?} must clamp to the last segment"
            );
            assert!(start_end <= playlist.total_duration);
        }
    }

    let _ = hls_parse_allow_live(BASE_MANIFEST, text);

    if let Some(first_line) = text.lines().next() {
        if let Ok(canon) = parse_url(first_line) {
            let reparsed = parse_url(&canon).expect("canonical URL must re-parse");
            assert_eq!(canon, reparsed, "URL canonicalization must be idempotent");
        }
        let _ = resolve_url(BASE_MANIFEST, first_line);
    }
}
