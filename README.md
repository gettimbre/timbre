<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/readme/header-dark.svg">
  <img alt="Timbre is your own music server." src="docs/readme/header-light.svg" width="100%">
</picture>

Timbre is a personal music platform written in Rust: one server for your local library and for remote catalogs, served
over post-quantum TLS 1.3 through the OpenSubsonic API and its own JSON API at `/api/v1`.

- **Local library.** Lossless and lossy files on disk or a NAS: tags, search, browsing, byte-range streaming and
  pure-Rust transcoding to Opus, MP3 and AAC.
- **Source plugins.** Remote catalogs run as separate processes over a framed stdio protocol, each pinned by the
  SHA-256 of its binary. The [plugin SDK](plugin-sdk) is MIT.
- **Cross-source fallback.** A remote track its source refuses plays from the local library or another source under
  the same id.
- **Networking.** Outbound HTTP/2 and keep-alive pooling with connect and TLS failover; artwork bursts wait in a
  bounded queue.
- **Post-quantum TLS 1.3.** `X25519MLKEM768` hybrid key exchange first, 256-bit suites first.
- **Removable modules.** Every feature is a module; the server builds and runs without any one of them.

A native GPU desktop client built on gpui is developed in a separate repository.

The first release is [v0.1.0](https://github.com/gettimbre/timbre/releases/tag/v0.1.0). Interfaces may still change
before 1.0.

## Architecture

```text
                 crates/timbre  (binary: CLI, wiring, config)
                /       |       \
   crates/modules/*     |     crates/edge/*
   (features, std only) |     (HTTP, TLS, SQLite, codecs, fetch, plugins, ...)
                \       |       /
                 crates/kernel  (registry, ports, signals, Ctx, logs, failures)
```

- **Kernel** (`crates/kernel`). Std only. Defines the registry, the ports and signals modules talk through, the
  explicit `Ctx` that carries the request id, and the primitives shared by everything else (`Fallible`, `Secret`,
  `Permits`).
- **Edge crates** (`crates/edge/<name>`). The only place external crates are allowed, and each one is listed with a
  reason in [`deps.allow`](deps.allow): HTTP serving, TLS, SQLite, tag reading, codecs, the outbound fetcher, the
  plugin protocol, config parsing, crypto.
- **Modules** (`crates/modules/<id>`). Features. A module depends on the kernel and edge crates, never on another
  module, and registers itself with `registry.module("<id>", register)`.
- **Binary** (`crates/timbre`). Loads the config, registers the modules and runs a command.

The dependency graph is a star around the kernel. A module can be removed with one command, and `just ci` builds the
server with each module left out (`cargo xtask removability`).

```sh
cargo xtask module new radio      # creates crates/modules/radio and wires it in
cargo xtask module remove radio   # takes it out again
```

Everything observable is a typed log event (`<module>.<name>`, typed fields, secrets wrapped in `Secret<T>`), and
every error is a hand-written enum with a stable code (`<module>.<name>`), an HTTP status and a user-safe message.
`cargo xtask check` fails the build when a code, event, permission or scheme name is declared twice or carries the
wrong module prefix.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/readme/bank-dark.svg">
  <img alt="Timbre's modules as a bank of keys; lit keys are built." src="docs/readme/bank-light.svg" width="100%">
</picture>

| Module | What it does |
| :--- | :--- |
| `library` | Scans music roots, reads tags (including ISRC and recording ids), search and browsing |
| `folders` | Folder browsing over the scanned roots |
| `stream` | Byte-range streaming, Opus/MP3/AAC transcoding in pure Rust, playback decisions and fallback |
| `auth` | Users and per-device keys (stored as SHA-256 digests) |
| `auth_guard` | Login throttling per address and per user |
| `audit` | The security journal |
| `activity` | Stars, ratings, play counts, now playing, saved play queues and bookmarks |
| `playlists` | Playlists mixing local and remote tracks |
| `api` | The native `/api/v1` JSON API |
| `subsonic` | The OpenSubsonic API, including the bridge for remote tracks |
| `subsonic_legacy` | Legacy XML responses and password/MD5-token logins |
| `providers` | Supervises source plugins, the encrypted account vault, remote artwork and playback fallback |
| `entities` | Remote tracks a user keeps, delta sync, links from remote tracks to local files |
| `mirror` | Opt-in mirror of each linked account's liked tracks and saved playlists |
| `radio` | Internet radio stations with one shared upstream per station |
| `hello` | A minimal example module |

## Quickstart

Rust 1.100 (pinned in `rust-toolchain.toml`) and a C compiler for the bundled SQLite.

```sh
cargo build --release
./target/release/timbre init --music /srv/music --tls self-signed --admin admin --device phone
./target/release/timbre --config timbre.toml scan
./target/release/timbre --config timbre.toml serve
```

`timbre init` writes a starter `timbre.toml` (`--tls none|self-signed|acme|manual`), creates an owner-only data
directory and, with `--admin` and `--device`, the first admin user and device key. Other commands: `library explain
<file>`, `audit --since <date>`, `device update <id> --max-bitrate 96 --format opus`, `db check`, `help`. A hardened
systemd unit is in [docs/timbre.service](docs/timbre.service).

## Configuration

One TOML file, found as `--config <path>`, then `TIMBRE_CONFIG`, then `./timbre.toml`. Any key can be overridden
from the environment as `TIMBRE_<SECTION>__<KEY>`; `TIMBRE_LOG` overrides `[log] filter`. Unknown keys are rejected.

```toml
[server]
data_dir = "/var/lib/timbre"

[http]
listen = ["0.0.0.0:4533"]

[library]
roots = ["/srv/music"]

[tls]
enabled = true
mode = "acme"
domains = ["music.example.com"]
contact = "you@example.com"

[providers]
fallback_order = ["alpha", "beta"]

[providers.plugins.alpha]
binary = "/opt/timbre/plugins/provider-alpha"
sha256 = "<sha-256 of the binary>"
```

| Section | Main keys (default) |
| :--- | :--- |
| `[server]` | `data_dir` (`data`) |
| `[log]` | `filter` |
| `[http]` | `listen` (`127.0.0.1:4533`), `trusted_proxies`, `max_body_bytes`, `max_connections_per_client` (64), `header_read_timeout_ms`, `body_read_timeout_ms`, `handler_timeout_ms`, `guard_timeout_ms`, `send_stall_timeout_ms`, `max_param_pairs` |
| `[tls]` | `enabled` (false), `mode` (`manual`, `acme`, `self_signed`), `provider` (`auto`), `pq_kx` (`prefer`), `min_version` (`1.3`), `cert_file`, `key_file`, `reload_interval_secs` (60), `hsts`, `self_signed_hosts`, `domains`, `contact`, `challenge` (`tls-alpn-01`, `http-01`), `http_challenge_listen`, `http_redirect` (true), `state_dir`, `renew_before_days` (30) |
| `[library]` | `roots`, `scan_on_start` (true), `watch` (true), `scan_workers`, `art_cache_mb` (1024), `append_version_to_title`, `tags`, `import_dir` |
| `[stream]` | `max_concurrent_transcodes`, `max_transcodes_per_user` (4), `max_concurrent_direct` (256), `max_direct_per_user` (16), `default_opus_kbps`, `default_mp3_kbps`, `default_aac_kbps` (128) |
| `[providers]` | `key_file` (`<data_dir>/providers.key`), `art_cache_mb` (512), `snapshot_cache_mb` (64), `snapshot_cache_entries`, `max_streams_per_user` (4), `fallback_enabled` (true), `fallback_order` |
| `[providers.plugins.<id>]` | `binary`, `sha256`, `args`, `env`, `allowed_hosts`, `extra_hosts`, `proxy_url`, `requires_account`, `enabled` |
| `[subsonic]` | `federated` (false), `live_search` (false), `share_now_playing`, `append_album_version`, `max_cover_art_size` (2048), `default_max_bitrate`, `default_format` |
| `[api]` | `max_cover_art_size` (2048), `default_max_bitrate`, `default_format` |
| `[auth]` | `device_default_expiry_days` |
| `[auth_guard]` | `address_failures` (10), `user_failures` (20), `window_minutes` (15), `max_tracked` |
| `[audit]` | `keep_days` (365), `queue_capacity`, `drain_seconds` |
| `[activity]`, `[playlists]`, `[entities]`, `[radio]`, `[mirror]` | Per-user caps, retention and intervals; `[mirror] enabled` is false by default |

## Sources

A source is a separate program that speaks the framed `timbre-provider-v1` protocol over stdio, pinned by the SHA-256
of its binary. A crashed or outdated plugin never takes the server down, and it is updated without rebuilding
`timbre`. The SDK, a fixture plugin and the `timbre-plugin-conformance` checker are in [plugin-sdk](plugin-sdk).

Plugins declare their capabilities (search, collections, lyrics, album, artist and related pages, stations, library
writes); the server offers only what a plugin declares and answers `501` otherwise. Remote tracks a user stars,
queues or adds to a playlist are kept with their last known metadata, so a source going away never empties a
playlist. When a local file with the same ISRC or recording id is scanned, it takes over playback of the remote track
under the same id.

**Setup API.** A plugin declares its settings in its handshake. Admins with `providers.manage` manage them at runtime:

```text
GET    /api/v1/providers                      setup state, declared fields, missing settings, last error
GET    /api/v1/providers/{id}/config          current settings (secret values are never returned)
PUT    /api/v1/providers/{id}/config          store settings
DELETE /api/v1/providers/{id}/config/{key}    remove one setting
POST   /api/v1/providers/{id}/enabled         turn the plugin on or off
```

Each change restarts only that plugin and drops its cached locators; the server and the other plugins keep serving.
Stored values win over `[providers.plugins.<id>.env]`, and the stored switch wins over `enabled` in `timbre.toml`.

**Vault.** Linked accounts and plugin settings are sealed in SQLite with XChaCha20-Poly1305 (256-bit key, 192-bit
random nonce per seal) under a key file written atomically with mode `0600`. Every ciphertext is bound by
length-prefixed associated data to its kind, owner, provider, account and version, so a blob cannot be moved to
another row. Settings leave the process only as the plugin's environment. A lost key file never stops the server:
the affected accounts report that they need relinking.

A source account that needs linking again answers `409` (`providers.relink_required`, `plugin.relink_required`);
`401` is kept for Timbre's own authentication, so clients never mistake a signed-out source for a signed-out session.

## Playback fallback

When a remote track's own source refuses it before any audio is sent (preview only, region, rights, DRM, source down,
a failed connect or stream open), the server plays the same recording from somewhere else under the original id:

1. **The local library first:** an equal ISRC, else a strict title, primary artist and duration match.
2. **Then other ready sources,** searched concurrently, each within its own 4 s timeout. The first source in
   `fallback_order` with a playable copy wins even when a later one answers sooner; the remaining sources follow by
   id. Sources that need an account the user has not linked are skipped, and every candidate is probed before it is
   chosen.

Matching folds case, diacritics and punctuation, drops featured artists and edition notes, rejects variant titles
(remix, live, karaoke, sped up, ...) and clips of 35 s or less for a full-length source, and requires durations
within `max(5 s, 8 %)`. An equal ISRC wins over metadata.

A found fallback is kept per user and track for 30 minutes and a miss for 60 seconds, so the decision, `HEAD` and
every range request of one playback read the same bytes after one search. After two different tracks of one account
are refused as preview only, that account's next tracks go straight to the fallback for 10 minutes.

Responses served from a fallback carry `X-Timbre-Playback-Source: library` or the fallback source id. Each resolution
is logged as `stream.fallback_resolved`; a search that found nothing logs one `providers.fallback_unresolved` line
with every source asked and its reason. `[providers] fallback_enabled = false` turns it off.

## Networking

**Inbound.** One listener serves HTTP/1.1 and HTTP/2 (selected by ALPN under TLS), with per-client connection
limits, header, body, handler and send-stall timeouts, and TCP keep-alive probes on every accepted socket so dead
peers are dropped.

**Outbound.** Plugins, artwork and radio go through one DNS-pinned, SSRF-guarded fetcher: HTTPS only by default,
port and host allowlists, every non-global address range refused, and all checks repeated on each of at most 5
redirects. Connections are pooled process-wide by scheme, host, port and peer address. TLS offers `h2` before
`http/1.1`; an HTTP/2 connection carries concurrent requests, an HTTP/1.1 one returns to the pool once its body is
read, and idle connections close after 60 s. A request reuses only a connection to an address it just verified, and
a request that fails on a pooled connection before its response head is retried on a fresh one. Each TCP connect and
TLS handshake gets a 4 s attempt; a stalled attempt fails over to a fresh socket on the next pinned address, and the
last attempt gets the rest of the deadline.

**Artwork bursts.** Both artwork endpoints run at most 8 operations at once through a kernel `Permits` pool. Up to 64
more requests wait in arrival order for at most 10 s each; only a request that finds the queue full or runs out of
time gets `503`, and a client that disconnects while queued gives up its place.

## TLS

Built-in HTTPS is TLS 1.3 with hybrid post-quantum key exchange. `X25519MLKEM768` is always first, followed by
`secp256r1MLKEM768` where the provider has it.

- `pq_kx = "prefer"` (default) keeps classical groups after the hybrid ones, and a client that offers a hybrid
  group anywhere in its list negotiates it even when it lists a classical group first. `pq_kx = "require"` offers
  hybrid groups only and needs `min_version = "1.3"`.
- 256-bit suites come first: `TLS13_AES_256_GCM_SHA384`, then `TLS13_CHACHA20_POLY1305_SHA256`, then
  `TLS13_AES_128_GCM_SHA256`. On CPUs without hardware AES, ChaCha20-Poly1305 moves to the front.
  `min_version = "1.2"` adds ECDHE AEAD suites in the same order.
- The crypto provider is `graviola` on CPUs with AVX2/ADX/BMI2/AES/PCLMUL (x86_64)
  or NEON/AES/PMULL/SHA2 (aarch64). With `provider = "auto"` (default), older CPUs get a portable fallback provider
  with the same hybrid group and suite policy. The selection is logged as `tls.provider_selected`.
- Certificates: `manual` PEM files reloaded every `reload_interval_secs`, `acme` issuance and renewal (RFC 8555,
  `tls-alpn-01` on the HTTPS port or `http-01`), or a persisted `self_signed` ECDSA P-256 certificate. ACME traffic
  uses its own provider with `prefer` and TLS 1.2+, so a strict inbound policy never blocks validation.

## Development

`just setup` once per clone (hooks and pinned tools), then `just ci` runs every check CI runs: format, clippy, the
workspace invariants, dependency and license policy, tests, the fuzz corpus replay, removability and docs.
Dev and test builds keep line tables for workspace crates and no debug info for dependencies, which keeps `target/`
small; backtraces still name workspace lines. Contributors and coding agents start at [AGENTS.md](AGENTS.md).

## License

The server is [AGPL-3.0-only](LICENSE). The plugin SDK in `plugin-sdk/` is [MIT](plugin-sdk/LICENSE), so provider
plugins built on it can use any license. Questions or ideas: me@lunateque.com.
