# crates/modules/radio

## Purpose

In-process internet radio. Stores stations (`radio_stations`: id, name,
stream URL, optional homepage, creator, timestamps) and relays each playing
station from one shared upstream connection to every listener.

- Changing stations needs `radio.manage` (administrators hold every
  permission); listing, listening and reading the current title need only an
  authenticated caller of the protocol module in front (`api`, `subsonic`).
- The first listener of a station starts its upstream task; later listeners
  attach to it. Upstream requests go through `edge/fetch` with
  `any_public_host` (station URLs come from administrators) and keep every
  address, port and scheme check, on every redirect hop and every playlist
  entry. They send `Icy-MetaData: 1`.
- A station URL that answers with a PLS or M3U playlist (by content type, by
  `.pls`/`.m3u`/`.m3u8` path or as `text/*`) resolves to its first absolute
  `http(s)` entry, up to 3 nested playlists of at most 64 KiB each. HLS
  playlists (`#EXT-X-` tags) are refused with `radio.unsupported_stream`: the
  shared relay carries continuous streams only. The legacy `ICY 200 OK` status
  line is not HTTP and is refused by the HTTP client.
- With `icy-metaint: N` the byte-exact deinterleaver removes every metadata
  block, whatever the chunk boundaries, so listeners receive only audio, with
  the upstream content type, no `Content-Length` and no ranges. The last
  `StreamTitle` (UTF-8, else Latin-1; embedded `';` and missing quotes
  tolerated) is served by `Radio::now_playing`.
- Each listener has a bounded queue; a listener that falls more than
  `listener_buffer_kb` behind is dropped with `radio.listener_lagged` and the
  others are not held back. After the last listener leaves the upstream stays
  open for `linger_ms`, then closes. A stream that breaks after it was live
  reconnects with backoff (0.5 s doubling, at most 30 s, 5 attempts);
  a first connection that fails is reported to the waiting listeners.
- Changing a station's URL or deleting it ends its live stream.

```toml
[radio]
max_stations = 500              # 1..=10000 stored stations
max_active_stations = 16        # 1..=1024 stations playing at once
max_listeners_per_station = 64  # 1..=4096
max_total_listeners = 256       # 1..=16384
listener_buffer_kb = 512        # 16..=16384
linger_ms = 5000                # 0..=600000
allow_http = true
allowed_ports = [8000, 8080]    # upstream ports besides 443 (and 80 with allow_http)
```

The `fuzzing` feature exposes the deinterleaver, the title reader and the
playlist parser to `fuzz/` (`radio_playlist`, `icy_deinterleave`).

## Ports

- Provides `timbre_kernel::radio::Radio` and `timbre_kernel::radio::AutoRadio`
  (multi-source Auto-Radio sessions with deduplication, artist spacing,
  version hygiene, live taste drift, and upstream station feedback forwarding).
- Uses `timbre_edge_sqlite::SharedDatabase`, `timbre_edge_config::Config`,
  `timbre_edge_crypto` for station ids, `timbre_edge_fetch::Fetcher`, and
  optionally reads `Catalog`, `Entities`, `Providers`, `ProviderDiscovery`, and
  `PlaybackFallback` ports for Auto-Radio.
- `RadioFetchPolicyOverride` is a test-only resource replacing the upstream
  fetch policy.

## Signals

None.

## Log events

`radio.station_created`, `radio.station_updated`, `radio.station_deleted`,
`radio.listener_joined`, `radio.listener_left`, `radio.overloaded`,
`radio.upstream_started`, `radio.upstream_connected`, `radio.upstream_failed`,
`radio.upstream_reconnecting`, `radio.upstream_stopped`, `radio.title_changed`,
`radio.auto_started`, `radio.auto_batch`, `radio.auto_feedback`.

## Failures

- `radio.not_configured` (503): used before configuration ran or without a
  database.
- `radio.invalid_config` (500): a `[radio]` setting is out of range.
- `radio.invalid_input` (400): a malformed name or URL.
- `radio.not_found` (404): no station has the id.
- `radio.forbidden` (403): the caller lacks `radio.manage`.
- `radio.limit_reached` (422): `max_stations` is reached.
- `radio.too_many_stations` (503): `max_active_stations` stations are playing.
- `radio.too_many_listeners` (503): the station or the server is full.
- `radio.upstream_failed` (502): the upstream could not be reached or did not
  answer `200`.
- `radio.unsupported_stream` (502): the upstream is an HLS playlist.
- `radio.playlist_invalid` (502): a playlist had no usable entry, nested too
  deep or was too large.
- `radio.listener_lagged` (503): the listener fell too far behind; ends its
  stream.
- `radio.stored_invalid` (500): a stored row could not be read.
