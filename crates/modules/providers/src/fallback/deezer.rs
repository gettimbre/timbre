//! Fast free ISRC fallback lookup via the public Deezer API when MusicBrainz
//! rate-limits (`503`) or returns no recordings.

use super::json::{JsonVal, field_str, parse};
use super::musicbrainz::MbCredit;
use crate::log_events::FALLBACK_DEEZER_LOOKUP;
use std::time::Duration;
use timbre_edge_fetch::{FetchPolicy, FetchRequest, Fetcher};
use timbre_kernel::{Ctx, log};

const DEEZER_HOST: &str = "api.deezer.com";
const DEEZER_TIMEOUT: Duration = Duration::from_millis(2_500);
const DEEZER_MAX_BYTES: u64 = 64 * 1024;

/// Look up `(artist, title)` for a normalized ISRC via Deezer's public track
/// endpoint. Returns `(credits, http_status)`.
pub(super) async fn fetch_isrc(ctx: &Ctx, isrc: &str) -> (Vec<MbCredit>, u16) {
    let policy = FetchPolicy {
        fetch_hosts: vec![DEEZER_HOST.to_owned()],
        max_redirects: 2,
        max_bytes: DEEZER_MAX_BYTES,
        timeout: DEEZER_TIMEOUT,
        idle_timeout: DEEZER_TIMEOUT,
        ..FetchPolicy::default()
    };
    let Ok(fetcher) = Fetcher::new(policy) else {
        return (Vec::new(), 0);
    };
    let url = format!("https://{DEEZER_HOST}/2.0/track/isrc:{isrc}");
    let req = FetchRequest::get(url).with_header("Accept", "application/json");
    let Ok(resp) = fetcher.fetch_bytes(ctx, req).await else {
        log!(
            ctx,
            debug,
            FALLBACK_DEEZER_LOOKUP,
            isrc = isrc,
            found = false,
            status = 0_u16
        );
        return (Vec::new(), 0);
    };
    let credits = if resp.status == 200 {
        parse_isrc_track(&resp.bytes)
    } else {
        Vec::new()
    };
    log!(
        ctx,
        info,
        FALLBACK_DEEZER_LOOKUP,
        isrc = isrc,
        found = !credits.is_empty(),
        status = resp.status
    );
    (credits, resp.status)
}

/// Parse a Deezer `/2.0/track/isrc:{isrc}` JSON body into `(artist, title)`.
pub(super) fn parse_isrc_track(bytes: &[u8]) -> Vec<MbCredit> {
    let Some(JsonVal::Object(root)) = parse(bytes) else {
        return Vec::new();
    };
    if root.iter().any(|(k, _)| k == "error") {
        return Vec::new();
    }
    let Some(title) = field_str(&root, "title")
        .map(str::trim)
        .filter(|t| !t.is_empty())
    else {
        return Vec::new();
    };
    let artist = root
        .iter()
        .find(|(k, _)| k == "artist")
        .and_then(|(_, v)| match v {
            JsonVal::Object(fields) => field_str(fields, "name"),
            _ => None,
        })
        .map_or_default(str::trim);
    if artist.is_empty() {
        return Vec::new();
    }
    vec![MbCredit {
        artist: artist.to_owned(),
        title: title.to_owned(),
    }]
}
