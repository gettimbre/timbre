# crates/edge/coverart

## Purpose

Resolve missing album and single cover art from legal public music metadata APIs
with strict rate limiting, match scoring, URL/host allowlisting, and image
validation.

Resolution tries upstreams in priority order:
1. iTunes Search API (`itunes.apple.com/search`, upgraded to `600x600bb`+)
2. Deezer Public API (`api.deezer.com/search`, preferring `cover_xl` 1000x1000)
3. MusicBrainz (`musicbrainz.org/ws/2`) + Cover Art Archive (`coverartarchive.org`)

Every outbound HTTP request and redirect hop runs through `timbre-edge-fetch`
with HTTPS-only, fail-closed host allowlists, DNS-pinned SSRF protection, and
byte/time caps. Downloaded images are validated for MIME type (header and magic
bytes), compressed size, pixel dimensions, and aspect ratio before re-encoding
to sanitized RGB8 JPEG via `timbre-edge-image`.

## Ports

Provides no kernel ports. Exposes `CoverArtResolver`, `CoverQuery`,
`ResolveOutcome`, `ResolvedCover`, `CoverSource`, `ResolverConfig`, lookup key
normalization, and a current-thread Tokio bridge for CLI commands.

## Signals

Publishes and consumes none.

## Failures

All failure codes live in `src/failures.rs` with the `coverart.` prefix:
`coverart.invalid_url`, `coverart.image_rejected`, `coverart.upstream_failed`,
`coverart.rate_limited`, and `coverart.runtime_failed`. Log events live in
`src/log_events.rs` with the `coverart.` prefix.
