# crates/edge/lyrics

## Purpose

Resolve synced-first lyrics from public lyrics APIs with strict duration and
metadata matching, LRC parsing, boilerplate cleaning, and validation.

Resolution tries upstreams in synced-first order:
1. LRCLIB (`lrclib.net/api/get` with `/api/search` fallback), strictly
   preferring `syncedLyrics` over `plainLyrics`
2. NetEase Cloud Music (`music.163.com/api/search/get/web` +
   `/api/song/lyric`, optional via config) for synced LRC, stripping service
   metadata headers and JSON credit lines

Every outbound HTTP request runs through `timbre-edge-fetch` with HTTPS-only,
fail-closed host allowlists, DNS-pinned SSRF protection, polite per-upstream
rate limiting, and byte/time caps. Parsed LRC outputs are validated to reject
empty, short (< 3 non-empty lines), or out-of-range (> duration + 15 s) files.

## Ports

Provides no kernel ports. Exposes `LyricsResolver`, `LyricsQuery`,
`ResolveOutcome`, `ResolvedLyrics`, `LyricsSource`, `ResolverConfig`,
`RateLimitConfig`, LRC parsing/cleaning/validation, strict track candidate
matching, canonical lookup key normalization, and a Tokio runtime bridge.

## Signals

Publishes and consumes none.

## Failures

All failure codes live in `src/failures.rs` with the `lyrics.` prefix:
`lyrics.upstream_failed`, `lyrics.rate_limited`, `lyrics.invalid_lrc`, and
`lyrics.runtime_failed`. Log events live in `src/log_events.rs` with the
`lyrics.` prefix.
