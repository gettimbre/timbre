# timbre-stream

## Purpose

Protocol-independent audio delivery and on-the-fly transcoding. Serves stored
library tracks directly over verified open file descriptors or transcodes them
on the fly to Ogg Opus, MP3, or ADTS AAC-LC through `timbre-edge-codec`,
propagating post-seek `actual_start` on both full and `head_only` responses.

All byte streams are step-driven pull `Chunks` with 1-step blocking prefetch and
zero parked threads when paused. Global and per-user concurrency permits bound
active direct streams (including lightweight zero-offset `head_only` probes
without exact-length MP3/Opus scanning) and transcodes (including seeking
`head_only` probes with `time_offset > 0` and exact-length MP3/Opus `head_only`
probes with `estimate_content_length = true`) independently, staying held
across in-flight blocking steps until file handles and encoders drop. An RAII
`Ledger` emits `stream.audio_served` once per request on completion, error, or
early drop.

## Config (`[stream]`)

All keys reject unknown fields (`deny_unknown_fields`) and are validated during
`Registry::config_check` (`TIMBRE_STREAM__<KEY>` env overrides apply):

- `max_concurrent_transcodes`: default `min(available_parallelism, 4)`, range `1..=64`
- `max_transcodes_per_user`: default `4` (lower on multi-user servers to reserve slots across users), range `1..=32`
- `max_concurrent_direct`: default `256`, range `1..=4096`
- `max_direct_per_user`: default `16`, range `1..=256`
- `default_opus_kbps`: default `128`, range `6..=510`
- `default_mp3_kbps`: default `128`, range `32..=320`
- `default_aac_kbps`: default `128`, range `32..=320`

## Config (`[stream_cache]`)

Bounded LRU disk cache for fully streamed remote audio tracks (`deny_unknown_fields`, `TIMBRE_STREAM_CACHE__<KEY>` overrides apply):

- `enabled`: default `true`
- `dir`: optional directory path; default `<server.data_dir>/stream_cache`
- `max_bytes`: default `10_737_418_240` (10 GiB); must be `> 0` when `enabled = true`

Cached remote tracks are served straight from disk with full RFC 9110 `Range` support even when the originating provider is offline or degraded. Only complete non-preview transfers are persisted atomically via temp file + rename.

## Ports

- Provides `timbre_kernel::media::Media`.
- Optionally reads `timbre_kernel::catalog::Catalog`; returns `503 stream.catalog_unavailable` when absent.
- Optionally reads `timbre_kernel::entities::Entities`: a remote track id whose
  canonical entity has a local source for the caller (`Entities::local_source`)
  is opened, probed, decided and transcoded as that local file under the same
  id, with full range support. A linked file that has vanished (`404`) falls
  back to the remote source.
- Optionally reads `timbre_kernel::providers::PlaybackFallback`: a remote id
  whose own source refuses it before audio is sent (a failure the port
  `applies_to`) is opened, probed and decided from the fallback the port
  resolves, a library file or the same recording on another provider. A
  fallback already known for `(user, track)` is used before the own source
  is asked again, so `decision`, `HEAD` and every range request of one
  playback read the same bytes; a fallback that fails to open is forgotten
  and the original failure is returned. When the port `skips_own` the
  track, the fallback is resolved first and the own source is asked only
  if none is found or it fails to open. A remote decision on a library
  fallback reports the file as direct play, and `transcode` of a remote id
  works through its library fallback.

## Signals

None.

## Log events

- `stream.audio_served` (`AUDIO_SERVED`, info): emitted once per request on drop with `track`, `client` (clipped to 120 bytes), `mode` (`direct` | `transcode`), `codec`, `bitrate_kbps`, `outcome`, `range`, `bytes_handed`, `ttfb_ms`, `total_ms`, `end` (`done` | `aborted` | `error`), and optional `user` when authenticated.
- `stream.length_mismatch` (`LENGTH_MISMATCH`, warn): emitted when a container header disagreed with decoded audio length and the exact-length transcode backstop padded or closed cleanly at the predicted budget (`track`, `codec`).
- `stream.overloaded` (`OVERLOADED`, warn): emitted when a concurrency permit cap refused a request (`pool`, `scope`, `limit`, optional `user`).

- `stream.source_substituted` (`SOURCE_SUBSTITUTED`, info): a remote id is served from its linked local file (`track`, `local`).
- `stream.fallback_resolved` (`FALLBACK_RESOLVED`, info): a remote track is served from a fallback (`source_provider`, `resolved_source`, `match_method`, `elapsed_ms`).
- `stream.local_link_failed` (`LOCAL_LINK_FAILED`, warn): the local link lookup failed and the remote source was used (`track`, `code`).
- `stream.cache_hit` (`CACHE_HIT`, debug): remote track served directly from the bounded disk cache (`track`, `resolved_source`, `bytes`).
- `stream.cache_stored` (`CACHE_STORED`, info): completed remote track committed atomically to disk cache (`track`, `resolved_source`, `codec`, `bytes`).
- `stream.cache_evicted` (`CACHE_EVICTED`, debug): least-recently-used cached entries evicted to stay under `max_bytes` (`count`).
- `stream.cache_write_failed` (`CACHE_WRITE_FAILED`, warn): non-fatal disk cache write failure (`track`, `reason`).

## Failures

- `stream.not_configured` (`503`): module invoked before configuration ran.
- `stream.invalid_config` (`500`): `[stream]` config key out of range.
- `stream.catalog_unavailable` (`503`): no `Catalog` port is registered.
- `stream.overloaded` (`503`): global or per-user permit cap reached.
- `stream.io` (`500`): I/O error reading a media file.
- `stream.truncated` (`500`): direct-served file shrank mid-stream.
- Forwards `codec.*` and `library.*` failures from underlying operations.
