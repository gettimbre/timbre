# crates/edge/byteserve

## Purpose

Std-only RFC 9110 byte-range, conditional-request (`if_none_match_etag` for
unquoted entity tags with 4096-byte cap and standalone-wildcard enforcement),
HTTP-date and RFC 5987 `Content-Disposition` helpers shared by protocol modules
serving `Media` assets, artwork and transcoded streams. Multi-range requests are
ignored (serving full 200) to avoid range amplification, date-form `If-Range`
serves full 200 to avoid 1-second-resolution version splicing, and responses
carry `X-Content-Type-Options: nosniff` plus `Cache-Control: private, no-cache`
(direct) or `no-store` (transcoded), and transcoded `GET`/`HEAD` responses emit
`X-Timbre-Start-Ms` carrying `Transcoded::actual_start` in whole milliseconds.
Remote `Timed` streams add `X-Timbre-Duration-Ms`, the length of the whole
track, because their first fragment only describes itself.

## Ports

Consumes `timbre_kernel::media::Asset` and `Transcoded` through `serve_asset`
and `serve_transcoded`. Provides no ports.

## Signals

None.

## Failures

None. Invalid or unsupported HTTP range and conditional headers are handled
per RFC 9110 directly in the returned `Response`.
