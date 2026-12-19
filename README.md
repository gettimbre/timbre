# Timbre

Timbre is a unified, post-quantum-encrypted personal music platform written in Rust. One server streams a local
lossless library and remote catalogs from out-of-process source plugins, falls back across sources when one refuses
a track, and serves a native GPU desktop client over TLS 1.3 with `X25519MLKEM768`.

<img alt="Timbre desktop client: album grid" src="docs/assets/timbre_01_albums_framed.png" width="100%">

<p>
  <img alt="Timbre desktop client: album page" src="docs/assets/timbre_03_album_detail_framed.png" width="49%">
  <img alt="Timbre desktop client: settings" src="docs/assets/timbre_05_settings_framed.png" width="49%">
</p>

Website: [timbre.page](https://timbre.page). The current release is
[v0.1.12](https://github.com/gettimbre/timbre/releases/tag/v0.1.12), also available as the container image
`ghcr.io/gettimbre/timbre`, from the [Homebrew tap](https://github.com/gettimbre/homebrew-tap) and from the
[Scoop bucket](https://github.com/gettimbre/scoop-bucket). Interfaces may still change before 1.0.

| Repository | What it is | License |
| :--- | :--- | :--- |
| [gettimbre/timbre](https://github.com/gettimbre/timbre) | The server: library, streaming, sources, OpenSubsonic and `/api/v1` | AGPL-3.0-only |
| [plugin-sdk](plugin-sdk) (this repository) | SDK, fixture plugin and conformance checker for source plugins | MIT |
| [gettimbre/timbre-client](https://github.com/gettimbre/timbre-client) | Native GPU desktop client built on GPUI | MIT |
| [gettimbre/timbre-providers](https://github.com/gettimbre/timbre-providers) | Prebuilt source plugins built on the plugin SDK | MIT |

## Architecture

```text
                 crates/timbre  (binary: CLI, wiring, config)
                /       |       \
   crates/modules/*     |     crates/edge/*
   (features, std only) |     (HTTP, TLS, SQLite, codecs, fetch, plugins, ...)
                \       |       /
                 crates/kernel  (registry, ports, signals, Ctx, logs, failures)
```

The dependency graph is a star around the kernel. The kernel and the modules build on std alone; external crates live
only in edge crates, each listed with a reason in [`deps.allow`](deps.allow). A module depends on the kernel and edge
crates, never on another module, and talks to the rest through kernel ports and signals.

Every feature is a removable module. `just ci` builds the server with each module left out
(`cargo xtask removability`), and adding or removing one is a single command:

```sh
cargo xtask module new radio      # creates crates/modules/radio and wires it in
cargo xtask module remove radio   # takes it out again
```

Everything observable is a typed log event (`<module>.<name>`, typed fields, secrets wrapped in `Secret<T>`), and
every error is a hand-written enum with a stable code, an HTTP status and a user-safe message. `cargo xtask check`
fails the build when a code, event, permission or scheme name is declared twice or carries the wrong module prefix.

<details>
<summary>Modules</summary>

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

</details>

## Post-quantum security and networking

Built-in HTTPS is TLS 1.3 by default, with hybrid post-quantum key exchange: `X25519MLKEM768` is always offered first, followed
by `secp256r1MLKEM768` where the crypto provider has it. 256-bit suites come first (`TLS13_AES_256_GCM_SHA384`, then
`TLS13_CHACHA20_POLY1305_SHA256`); on CPUs without hardware AES, ChaCha20-Poly1305 moves to the front.

- `pq_kx = "prefer"` (default) keeps classical groups after the hybrid ones, and a client that offers a hybrid group
  anywhere in its list negotiates it even when it lists a classical group first.
- `pq_kx = "require"` offers hybrid groups only and needs `min_version = "1.3"`.
- Certificates come from PEM files reloaded on an interval, ACME (RFC 8555, `tls-alpn-01` or `http-01`), or a
  persisted self-signed ECDSA P-256 certificate.

The desktop client accepts only TLS 1.3 with `X25519MLKEM768`, so a client-server session never falls back to a
classical key exchange.

**Inbound.** One listener serves HTTP/1.1 and HTTP/2 (selected by ALPN), with per-client connection limits, header,
body, handler and send-stall timeouts, and TCP keep-alive probes on every accepted socket.

**Outbound.** Plugins, artwork and radio go through one DNS-pinned, SSRF-guarded fetcher: HTTPS only by default, host
and port allowlists, every non-global address refused, all checks repeated on each of at most 5 redirects.
Connections are pooled process-wide; TLS offers `h2` first, so one HTTP/2 connection carries concurrent requests, and
idle connections close after 60 s. Each connect and handshake gets a 4 s attempt before failing over to the next
pinned address.

**Artwork queue.** Artwork endpoints run at most 8 operations at once. Up to 64 more requests wait in arrival order
for at most 10 s each; only a request that finds the queue full or times out gets `503`.

## Out-of-process sources and playback fallback

A source is a separate program that speaks the framed `timbre-provider-v1` protocol over stdio, pinned by the SHA-256
of its binary. A crashed plugin never takes the server down, and a plugin is updated without rebuilding `timbre`.
Plugins declare their capabilities and settings in the handshake; the server offers only what a plugin declares, and
admins change settings at runtime through `/api/v1/providers`, which restarts only that plugin. Linked accounts and
plugin settings are sealed in SQLite with XChaCha20-Poly1305, each ciphertext bound to its row.

When a remote track's own source refuses it before any audio is sent, the server plays the same recording from
somewhere else under the original id:

1. The local library: an equal ISRC, else a strict title, primary artist and duration match.
2. Other ready sources, searched concurrently with a 4 s timeout each. The first source in `fallback_order` with a
   playable copy wins; every candidate is probed before it is chosen.

A found fallback is kept per user and track for 30 minutes, so the decision, `HEAD` and every range request of one
playback read the same bytes. Responses carry `X-Timbre-Playback-Source`. `[providers] fallback_enabled = false`
turns it off.

## Quickstart

Prebuilt binaries for Linux x86_64 and arm64, macOS arm64 and Windows x64:

```sh
curl -fsSL https://raw.githubusercontent.com/gettimbre/timbre/main/install.sh | sh
```

```powershell
irm https://raw.githubusercontent.com/gettimbre/timbre/main/install.ps1 | iex
```

Both installers check the archive against the release's `SHA256SUMS.txt` and stop on a mismatch. The shell script
installs to `~/.local/bin` (`TIMBRE_INSTALL_DIR` overrides it), the PowerShell one to `%LOCALAPPDATA%\timbre\bin`,
added to the user `PATH`; `TIMBRE_VERSION=vX.Y.Z` pins a release. Archives are also on the
[releases page](https://github.com/gettimbre/timbre/releases).

Package managers:

```sh
brew install gettimbre/tap/timbre
scoop bucket add gettimbre https://github.com/gettimbre/scoop-bucket && scoop install timbre
```

Then:

```sh
timbre init --music /srv/music --tls self-signed --admin admin --device phone
timbre --config timbre.toml scan
timbre --config timbre.toml serve
```

`timbre init` writes a starter `timbre.toml`, creates an owner-only data directory and, with `--admin` and
`--device`, the first admin user and device key. A hardened systemd unit is in
[docs/timbre.service](docs/timbre.service). Contributors start at [AGENTS.md](AGENTS.md); `just ci` runs every check
CI runs.

### Full stack in one command

The server, the desktop client and every prebuilt source plugin, each checked against its release's
`SHA256SUMS.txt`, plus a ready config:

```sh
curl -fsSL https://raw.githubusercontent.com/gettimbre/timbre/main/install-full.sh | sh
```

```powershell
irm https://raw.githubusercontent.com/gettimbre/timbre/main/install-full.ps1 | iex
```

Binaries go where the plain installers put them, the plugins to `~/.local/share/timbre/plugins`
(`%LOCALAPPDATA%\timbre\plugins` on Windows). When `timbre.toml` is not there yet (`TIMBRE_DATA_DIR`, by default
`~/.local/share/timbre` or `%LOCALAPPDATA%\timbre`), the script runs `timbre init` with self-signed TLS, an admin
user and a device key, and adds one `[providers.plugins.<id>]` block with the binary's SHA-256 per plugin. An existing
`timbre.toml` is left as it is; the blocks are printed instead. The last two lines say how to start the server and
what to enter in the desktop client.

`--no-client`, `--no-plugins`, `--no-init`, `--music <dir>` and `--listen <addr>` (`sh -s -- --no-client` when
piped) have `TIMBRE_NO_CLIENT=1`-style variables for `irm | iex`; the script's header lists them all. On Linux
without a display the client is skipped.

### Docker

Images for `linux/amd64` and `linux/arm64` run as UID 10001 with no shell inside. The music is mounted read-only at
`/srv/music`; the database and keys live in the `/var/lib/timbre` volume. Each release is also tagged by its
version, `:0.1.12` and `:v0.1.12`.

```sh
docker run -d --name timbre -p 4533:4533 \
  -v /srv/music:/srv/music:ro -v timbre-data:/var/lib/timbre \
  ghcr.io/gettimbre/timbre:latest
docker exec timbre timbre user add admin --admin
docker exec timbre timbre device issue admin phone
```

Or with [compose.yml](compose.yml), which adds a read-only root filesystem and drops all capabilities:

```sh
curl -fsSLO https://raw.githubusercontent.com/gettimbre/timbre/main/compose.yml
MUSIC_DIR=/srv/music docker compose up -d
```

No config file is needed: the image sets `[server]`, `[http]` and `[library]` through `TIMBRE_*` variables, and the
library is scanned on start. It serves plain HTTP for a reverse proxy; for the server's own TLS 1.3 add
`-e TIMBRE_TLS__ENABLED=true -e TIMBRE_TLS__MODE=self_signed` (or `acme` with `TIMBRE_TLS__DOMAINS`). A
`timbre.toml` placed in the volume is read too; the image's variables still win over it. `timbre health` is the
image's health check.

### Build from source

Rust 1.100 (pinned in `rust-toolchain.toml`) and a C compiler for the bundled SQLite.

```sh
cargo build --release --locked
./target/release/timbre --version
```

### Updates

```sh
timbre update --check            # is there a newer server release?
timbre update                    # download, verify and swap in the new binary
timbre providers update --check  # which configured plugins differ from the latest plugin release?
timbre providers update          # swap them in and rewrite their sha256 pins in timbre.toml
```

Both commands talk to `api.github.com` and `github.com` (plus the two `githubusercontent.com` asset hosts they
redirect to) over HTTPS only, checking every redirect against that list. An archive is checked against its release's
`SHA256SUMS.txt` before anything in it is read; an entry with an absolute path, a `..`, a link or a device refuses the
whole archive. The running binary is kept as `<name>.old` and the new one takes its place with the old one's mode (and
owner on Unix), so this works on Windows while the server runs; the `.old` file is removed at the next start, and a
`<name>.lock` file next to the binary keeps two updates from running at once. Restart the server afterwards. A plugin
update changes only the characters of each `sha256` value, writes `timbre.toml` with one rename, and leaves the binaries
alone when the file cannot be rewritten that way. It skips a plugin whose binary is missing or on a network share and
refuses a plugin release older than the one it installed last. A Docker, Scoop, Homebrew or WinGet install is never replaced:
`timbre update` prints `docker compose pull && docker compose up -d`, `scoop update timbre`, `brew upgrade timbre` or
`winget upgrade timbre` instead.

A running server checks for new server and plugin releases once a day, sending a plain request with a
`timbre/<version>` user agent and the last `ETag`, and keeps the answer in `<data_dir>/updates.json`. Admins see it at
`GET /api/v1/updates`, which reads that file and never updates anything. `[updates] check = false` or
`TIMBRE_NO_UPDATE_CHECK=1` turns the check off; `timbre update --dismiss` stops the log reminder for the current
latest release.

## Configuration

One TOML file, found as `--config <path>`, then `TIMBRE_CONFIG`, then `./timbre.toml`. Any key can be overridden as
`TIMBRE_<SECTION>__<KEY>`, and unknown keys are rejected.

```toml
[http]
listen = ["0.0.0.0:4533"]

[library]
roots = ["/srv/music"]

[tls]
enabled = true
mode = "acme"
domains = ["music.example.com"]
contact = "you@example.com"

[providers.plugins.alpha]
binary = "/opt/timbre/plugins/provider-alpha"  # a relative path is read from this file's directory
sha256 = "<sha-256 of the binary>"
```

<details>
<summary>All sections and main keys</summary>

| Section | Main keys (default) |
| :--- | :--- |
| `[server]` | `data_dir` (`data`), `workers` (`0`: one per core, at most 4) |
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
| `[updates]` | `check` (true) |
| `[auth_guard]` | `address_failures` (10), `user_failures` (20), `window_minutes` (15), `max_tracked` |
| `[audit]` | `keep_days` (365), `queue_capacity`, `drain_seconds` |
| `[activity]`, `[playlists]`, `[entities]`, `[radio]`, `[mirror]` | Per-user caps, retention and intervals; `[mirror] enabled` is false by default |

</details>

## License

The server is [AGPL-3.0-only](LICENSE). The plugin SDK in `plugin-sdk/` is [MIT](plugin-sdk/LICENSE), so source
plugins built on it can use any license. The desktop client is MIT.
