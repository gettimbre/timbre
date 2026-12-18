# crates/modules/library

## Purpose

Index configured music roots into the catalog, library tree, lyrics and artwork.
The scanner never writes into a music root. Only the SQLite database and the
thumbnail cache (`<data_dir>/art/`) are written. Removing the module removes its
ports, jobs and commands; `timbre db prune` controls existing tables.

```toml
[library]
roots = ["/srv/music"]
scan_on_start = true
watch = true
scan_workers = 4 # omitted: available parallelism
art_cache_mb = 1024 # 0 disables caching, not thumbnails
append_version_to_title = false
require_permission = false # true: require `library.read` for non-CLI library access

import_dir = "/srv/music/Archive" # optional; must lie inside a root

[library.tags]
artist = [" feat. ", " ft. "]
```

`import_dir` is the only place the server writes into a music root: archived
originals land there and `Catalog::index_imported` runs an incremental scan
for them (waiting up to a minute for a running scan). Unset, archiving is
disabled. Every indexed track's ISRCs and recording MBID are kept normalized
in `library_track_keys` (migration `3`, backfilled from stored tags) for
`Catalog::tracks_by_key`.

`scan` reconciles folder hashes; `scan --full` rereads tags without changing
identity. A `scan` that shutdown interrupted leaves a consistent index and
says so ("Library scan stopped.") instead of claiming a complete pass.
`library explain <path>` traces the saved grouping key, credits, art,
lyrics and diagnostics. A user initiating a scan needs `library.scan`. When
`require_permission = true`, non-CLI reads of the local catalog, tree, artwork,
and audio files require `library.read` (admins inherit it automatically; callers
without it receive empty listings and `403 library.forbidden` on direct item or
media reads). Ignore
markers are reported on folders for consumers; they do not hide catalog tracks.
Artwork rows store hashes and source locators, never image bodies. Originals
are verified against the scanned hash; stale sources log `library.art_source_stale`.
Thumbnails are cached under the data directory and evicted least-recently used.
Every artist, album and track write stamps a strictly increasing `change_seq`,
and deletions (including albums replaced by regrouping) append deduplicated,
bounded entries to `library_tombstones` (tracked by `library_state.tombstone_count`
and `pruned_through_seq` without full-table counts) for keyset-paginated
`Catalog::sync_since`. `sync_since` accepts a `SyncCursor` (tombstone-free
multi-page `Bootstrap { after_seq, snapshot_seq }` anchored at `snapshot_seq`
before transitioning to `Delta(snapshot_seq)`) and `limit` in `1..=500` (`0`
or `after_seq > snapshot_seq` returns `400 library.invalid_input`), setting
`reset_required` when a `Delta` cursor or bootstrap anchor falls behind
`pruned_through_seq` or exceeds `latest_seq`. Each `Track` exposes canonical
`container` and `codec` identifiers alongside a deterministic lowercase hex
catalog cache `validator` derived from its scanned `(mtime, size)` (distinct
from live HTTP `ETag`) so clients detect in-place file replacements. Enhanced
LRC lines preserve any non-empty leading untagged text before the first inline
`<mm:ss.xx>` cue as the first `WordCue` inheriting the line start timestamp.

## Ports

Provides kernel `Catalog`, `Artwork`, `ArtworkEnricher`, `LyricsEnricher` and
`LibraryTree`. The binary supplies the loaded config and the shared lazy
database as runtime resources. The library uses edge crates for native audio
tags, SQLite, image processing, filesystem watching, cover art enrichment
(`timbre-edge-coverart`), lyrics enrichment (`timbre-edge-lyrics`), and text
normalization.

Missing cover art is resolved in priority order: embedded tag pictures and
folder sidecars first, then linked remote provider artwork (via `Entities` and
`RemoteArtwork`), then rate-limited public APIs (`iTunes` -> `Deezer` ->
MusicBrainz / Cover Art Archive) with persistent disk storage under
`<data_dir>/enriched_art/` and a SQLite lookup/negative cache (migration `4`).
`timbre backfill-artwork [--limit N] [--retry-missing] [--dry-run]` enriches
the existing library in batch.

Synced-first lyrics enrichment (`LyricsEnricher`) resolves lyrics in priority
order: local embedded tags (`SYLT`/`USLT`) and `.lrc` sidecars first (returning
immediately when synced, upgrading plain when possible), origin provider
(`ProviderDiscovery::lyrics`), ready non-open-circuit lyrics providers
(`apple` -> `yandex` -> `tidal` -> `ytm`), LRCLIB, and optional `NetEase` Cloud
Music, backed by `library_enriched_lyrics` (migration `5`), transient-safe
negative caching, and single-flight deduplication.

## Jobs

`library.scan_run` is the optional startup scan. `library.watch` queues the paths
a watcher reports, ingests each one once its size and modification time have
held still across two observations two seconds apart, and reconciles the
whole tree after an overflow. Paths that are not audio, image, lyric or
ignore files never enter the queue.

## Signals

Publishes `CatalogIndexed` after a pass that changed the tree; consumes none.

## Failures

Failure codes live in `src/failures.rs`. Query errors are mapped by `edge/sqlite`.
Scan lifecycle and progress, unreadable inputs, ambiguous relinks, watcher
overflow, explanations and `library.imported` (an archived file was indexed:
`path`, `indexed`, `track`) are declared in `src/log_events.rs`.
