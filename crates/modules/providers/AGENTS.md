# crates/modules/providers

## Purpose

External music provider coordinator: supervises out-of-process
`timbre-provider-v1` plugins, stores per-user encrypted credentials in the
SQLite vault (`providers_account`, `providers_secret`) with atomic `0o600`
`providers.key` and length-prefixed AAD, maintains synchronous memory-only
`AccountView` and per-user weighed snapshot LRU caches, serves remote audio
(`Bytes`, `Timed`, `ClientDrm`) with per-`(user, provider)` read permits, and
caches server-hashed remote artwork (`pa~<32-hex>`, salted per user for
account-scoped items) in a 512 MiB disk LRU.

## Ports

- Provides: `Providers`, `RemoteArtwork`, `ProviderDiscovery` (lyrics, album,
  artist, related, station, mixes and library writes, each gated by the plugin's
  advertised capability), `ProviderSetup` (operator settings and on/off
  switches), `PlaybackFallback` (see below), `UnifiedSearch` (federated
  deduplicated search across library, favorites, and ready providers with
  best-quality source selection)
- Reads optionally: `Catalog`, `Activity`, and `Entities` for fallback and
  unified search matching

## Playback fallback and Smart Source Resolver

`[providers] fallback_enabled` (default `true`), `smart_resolver_enabled`
(default `true`), `fallback_order` (reactive fallback order), and
`source_priority` (explicit proactive upgrade ladder). By default, Smart
Source Resolver prefers `Local (FLAC/ALAC > lossy)` -> `Lossless providers
(tidal, qobuz)` -> `yandex` -> other connected providers, with instant
transparent fallback to the track's own source if an upgraded source fails
or misses. Resolved matches are cached in memory and persisted in SQLite
(`providers_resolver_cache`) with TTL and automatic config-hash invalidation.
When a remote track's own source refuses it before audio is sent (`providers.track_unavailable`,
`providers.unavailable`, `providers.upstream_error`, `plugin.unavailable`,
`plugin.failed`, `plugin.timeout`, `plugin.io_error`, a `502`
`plugin.rpc_error`, or a direct `fetch.*` connect, TLS, timeout, upstream,
DRM or container failure), `PlaybackFallback::resolve` looks for the same
recording:

1. Track facts come from the snapshot cache, then stored entities, then the
   provider's `fetch`; a preview snapshot contributes its full length.
   Neither title nor ISRC known means no fallback.
2. The library: an equal normalized ISRC, else a strict title, primary
   artist and duration match among the first 10 `Catalog::search` hits.
3. Ready providers other than the source that search and stream (`bytes`
   or `timed`), skipping account-only ones the user has not linked and
   skipping `bandcamp` unless explicitly named in `fallback_order`, all at
   once: one track search of 10 within 4 s each, then up to 3 best
   candidates are probed with `probe_head`; a candidate that is refused
   (for example as preview only) or needs client DRM is skipped. The first
   provider in the configured order with a playable candidate wins, even
   when a later one answers sooner.

Matching folds case, diacritics and punctuation, drops featured artists and
edition notes (`remaster`, `explicit`, `radio edit`, ...), rejects variant
words the source title lacks (`remix`, `karaoke`, `instrumental`, `sped`,
`slowed`, `nightcore`, `cover`, `live`, `8d`, `acapella`, `tribute`,
`lofi`), rejects previews and any candidate of 35 s or less for a source of
60 s or more, rejects metadata-only candidates missing a duration when the
source track has one, and requires durations within `max(5 s, 8 %)`. An
equal ISRC wins over metadata.

Answers are kept per `(user, track)`: a found fallback for 30 minutes, a
miss for 60 seconds, concurrent resolutions share one search, and
`PlaybackFallback::forget` drops a fallback that failed to play.

Preview-only refusals are kept per `(user, provider)` for 10 minutes. Once
two different tracks were refused, `PlaybackFallback::skips_own` answers
`true` and callers resolve the fallback before asking the own source. Any
locate of that account that returns audio, a new link and removing the user
clear the memory.

## Mixes

`ProviderDiscovery::mixes` lists one provider's personal stations and
generated playlists, `mix_feed` one section per provider, asked at once with
8 s each. A station entry starts with `StationRequest::station`, a playlist
entry opens with `collection_items`. Station items get artwork but no
snapshot, so a station id is never saved as a playlist.

## Setup

A plugin declares `config_fields` and `auth_hints` in its `HELLO`. Operators
with `providers.manage` store values through `ProviderSetup::configure`:
every value is sealed in `providers_secret` with the vault key under the
`admin` AAD kind bound to `(provider, key, version)` and only ever leaves
the process as the plugin's environment. Stored values win over
`[providers.plugins.<id>.env]`; keys outside `TIMBRE_[A-Z0-9_]+` or equal
to `TIMBRE_PROXY_URL` / `TIMBRE_PROVIDER_PROXY` are refused and never passed.
When `[providers.plugins.<id>] proxy_url` (`http://` or `socks5h://`) is set,
the host injects `TIMBRE_PROXY_URL`, `TIMBRE_PROVIDER_PROXY`, `HTTP_PROXY`,
`HTTPS_PROXY`, and `ALL_PROXY` into the plugin environment and routes
server-side `edge/fetch` HTTP/HLS/artwork traffic (including redirects) through
the same proxy while redacting proxy credentials from logs and stderr.
`providers_plugin_state`
keeps the on/off switch, which wins over `enabled` in `timbre.toml`.
Every change restarts only that plugin (`SupervisorPool::restart`, guarded
by a per-slot generation so a slower earlier spawn is discarded) and drops
its cached locators. The setup view never carries a secret value; values of
non-secret settings are shown to managers only.

## Permissions

- `providers.manage`: read the setup of one plugin, change its settings,
  turn it on or off.

## Signals

- Publishes: `ProviderUnlinked` (strictly after vault commit)
- Subscribes: `UserRemoved`

## Log events

- `providers.fallback_source_failed` (debug): a fallback source could not
  be searched or a candidate could not play (`source`, `code`).
- `providers.fallback_unresolved` (info): one per fallback search that found
  nothing (`track`, `sources` as `source=reason` pairs: `no_match`,
  `client_drm` or the failure code).
- `providers.unified_search` (info): one per unified federated search (`user`,
  `scope`, `sources`, `items`, `degraded`, `elapsed_ms`).
- `providers.unified_search_source_failed` (debug/warn): one per source that
  timed out or errored during unified federated search (`source`, `code`,
  `elapsed_ms`).
- `providers.mixes_source_failed` (warn): one provider timed out or failed
  while the mix feed was collected (`provider`, `state`, `code`,
  `elapsed_ms`).
- `providers.circuit_opened` (warn): per-provider circuit breaker opened after
  consecutive `auth_expired` (3), `ip_blocked` (3), or `transient` (5)
  failures (`provider`, `health_state`, `reason`, `retry_after_secs`,
  `failures`).
- `providers.circuit_half_open` (info): cooldown elapsed; one probe request
  admitted (`provider`).
- `providers.circuit_closed` (info): circuit closed on successful probe,
  re-login, credential update, or plugin restart (`provider`, `reason`).
- `providers.circuit_skipped` (debug): call skipped in 0 ms while circuit is
  open (`provider`, `health_state`, `retry_after_secs`).

## Failures

`providers.not_configured`, `providers.invalid_config`,
`providers.unknown_provider`, `providers.unavailable`,
`providers.relink_required`, `providers.vault_unavailable`,
`providers.vault_io`, `providers.not_found`, `providers.not_supported`,
`providers.busy`, `providers.bad_request`, `providers.forbidden` (403,
missing `providers.manage`), `providers.art_fetch_failed`,
`providers.internal`.
