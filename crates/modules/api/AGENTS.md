# crates/modules/api

## Purpose

Thin, removable native HTTP/JSON API module serving `/api/v1/...`. Owns no
tables, migrations, or business logic: every route translates HTTP requests and
JSON payloads directly against kernel ports (`Catalog`, `Media`, `Artwork`,
`Folders`, `Playlists`, `Activity`, `Directory`, `DeviceControl`, `Radio`) using
`timbre-edge-api` and `timbre-edge-byteserve` (including shared RFC 9110
`If-None-Match` evaluation, multi-track `pl-<id>` artwork lookahead, strict
`SyncCursor` bootstrap/delta pagination, and conservative `/decision`
capabilities where omitted `direct_play_codecs` only direct-plays under
explicit `StreamFormat::Raw` and forced `StreamFormat::Transcode` overrides
`transcode_targets`).

## Ports

Consumes optional kernel ports `Catalog`, `Media`, `Artwork`, `Folders`,
`Playlists`, `Activity`, `Directory`, `DeviceControl`, `Entities` and `Radio`
(`/api/v1/radio/stations` CRUD, `/{id}/stream` serving live audio without
a length or ranges, and `/{id}/now-playing`). Every endpoint
tolerates absent ports by answering `501 api.unavailable` in the JSON error
envelope, and `GET /api/v1/capabilities` dynamically reports registered auth
modes and modules.

## Playback source

`GET`/`HEAD /api/v1/stream/{id}` and `POST /api/v1/stream/{id}/decision`
on a remote id served from a playback fallback carry
`X-Timbre-Playback-Source: library` or the fallback provider id.

## Provider setup routes

`GET /api/v1/providers` adds each plugin's setup fields (`enabled`,
`setup_state`, `config_fields`, `missing_required_config`,
`missing_playback_config`, `auth_hints`, `last_error`) when the
`ProviderSetup` port is present. `GET`/`PUT /api/v1/providers/{provider}/config`,
`DELETE /api/v1/providers/{provider}/config/{key}` and
`POST /api/v1/providers/{provider}/enabled` call that port, which checks
`providers.manage`. `/auth/start` and `/auth/complete` are the same handlers
as `/link` and `/link/complete`; a device flow still waiting answers `409`
`plugin.auth_pending` or `plugin.auth_slow_down` with
`error.retry_after_secs` and `Retry-After` (the plugin's
`poll_interval_secs`, plus five seconds for a slow down).

## Mix routes

- `GET /api/v1/mixes`: one section per provider with `state` and `mixes`; a
  failing provider never fails the request.
- `GET /api/v1/providers/{provider}/mixes`: one provider's entries.
- `POST /api/v1/providers/{provider}/station` starts an entry with
  `mix: "station"` by its id in `station`, which excludes `seed`.

## Entity source routes

- `PUT /api/v1/entities/{id}/links/{track}`: pin local track `track` onto the
  caller's entity (`user` link, survives rescans).
- `DELETE /api/v1/entities/{id}/links/{track}`: unlink and reject it, so no
  rescan links it again; remote delivery resumes.
- `DELETE /api/v1/entities/{id}/links/{track}/override`: forget the manual
  decision and let strong-key matching decide again.
- `POST /api/v1/entities/{id}/archive`: `Entities::archive`, needs
  `entities.archive`; answers `{id, track_id, bytes, reused}`.

The link routes answer the updated entity. `POST /api/v1/stream/{id}/decision`
decides a remote id with a linked local file as that file.

## Config (`[api]`)

- `max_cover_art_size`: default `2048`, range `1..=8192`; larger artwork `size`
  queries are clamped to this ceiling.
- `default_max_bitrate`: unset by default, range `6..=1411` kbps; fallback
  streaming bitrate ceiling after request parameters and device profile.
- `default_format`: unset by default, one of `opus`, `mp3`, `aac`, `raw`;
  fallback streaming format after request parameters and device profile.

## Signals

Subscribes to `Started` to log `api.started`.

## Log events

- `api.started` (`STARTED`, info): startup summary of `/api/v1` configuration;
  field `max_cover_art_size`.
- `api.request_failed` (`REQUEST_FAILED`, warn): a port or blocking handler
  returned a server failure (`status >= 500`); fields `code`, `status`.
- `api.device_profile_unreadable` (`DEVICE_PROFILE_UNREADABLE`, warn): looking
  up the caller's device stream profile failed and server defaults were used;
  fields `device`, `code`.

## Failures

- `api.not_configured`: startup configuration has not run yet.
- `api.invalid_config`: a `[api]` setting is out of range.
- `api.unavailable`: a required optional port is not registered on this server.
- `api.not_found`: the requested resource or artwork was not found.
- `api.media_io`: reading a cached artwork file failed or exceeded the size cap.
- `api.busy`: cover-art work runs 8 at a time with up to 64 more queued for
  at most 10 s each; a request that finds the queue full or times out
  answers `503`.
