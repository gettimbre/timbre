# Changelog

## v0.1.14

### Highlights
- **Bugreport & Diagnostics Privacy Scrub:** Parsed structured JSON log lines field by field so multi-word, `%20`, and `+` search queries (plus trailing Subsonic `u=` parameters) are stripped completely after `?` -> `?[redacted]`, added `"owner"` to redacted identity keys, and redacted entire paths beneath music roots (including non-HOME and non-`/mnt` roots) as `[music-root]/[redacted-path]`.
- **Direct Explicit Provider Switching:** `?prefer_provider=<p>` now opens the requested provider directly via `open_stream_direct`/`head_stream_direct` without `with_fallback`, `open_linked`, disk stream cache reads, or writing the Smart Source Fallback cache, setting `x-timbre-playback-source` strictly from the actual opened source.
- **Local Library Matching Without ISRC:** Fixed `from_library` lookup under SQLite single-column FTS so `?prefer_provider=library` queries normalized title/artist fields instead of a single combined `"artist title"` phrase.

## v0.1.13

### Highlights
- **Manual Mid-Track Provider Switching:** Added `?prefer_provider=<id>` support to `/api/v1/stream/{id}` so clients can hot-swap playback between healthy providers (`ytm`, `soundcloud`, `spotify`, `tidal`, `yandex`, `local`, etc.) mid-track at the active playhead position.
- **Comment-Preserving Plugin Sync & Upgrade Safety:** Switched `timbre plugin sync|enable|disable` to `toml_edit` so operator comments and section order stay intact, skipped invalid/backup filenames such as `provider-ytm-old`, validated configs before writing, and updated `install-full.sh`/`install-full.ps1` to reconcile plugin SHA-256 pins automatically on upgrades.
- **Fail-Loud Config & Broken-Config Diagnostics:** Explicit `--config <missing>` now fails loudly instead of silently creating an empty database in CWD, and `timbre doctor` / `timbre bugreport` now run even on broken TOML to report the exact file, line, column, and parse error.
- **Bugreport Privacy Scrub:** Redacted search queries, usernames, IPv4/IPv6 addresses, `$HOME`, `/mnt/...` paths, plugin `args`, and `library.roots` from `timbre bugreport` and tightened output files to mode `0600`.
- **CI & Release Hardening:** Fixed `release_flow` integration tests, gated GitHub Releases on `just ci`, published release notes from `CHANGELOG.md`, and upgraded the cold-start + upgrade E2E harness.

## v0.1.12

### Highlights
- **Everyday Zero-Guesswork CLI:** Added `timbre doctor`, `timbre status`, `timbre plugin list|sync|verify|enable|disable`, `timbre logs`, and `timbre bugreport` so users never have to hand-compute SHA-256 hashes or edit raw TOML files.
- **Predictable Config Discovery:** `timbre` now searches `--config`, `TIMBRE_CONFIG`, `./timbre.toml`, `$XDG_CONFIG_HOME/timbre/timbre.toml`, `~/.config/timbre/timbre.toml`, and `$XDG_DATA_HOME/timbre/timbre.toml`, and `timbre db check` refuses to silently create an empty database in CWD.
- **CLI & Health Probe Fixes:** `--help` / `-h` (global and per-subcommand) and `--version` exit `0`; `timbre health` supports HTTP, HTTPS/TLS (including self-signed loopback certs), human output, and `--json`.
- **Diagnostics & Logging Polish:** Admin-gated `GET /api/v1/diagnostics/bundle` (`api.diagnostics`), disabled sample `hello` module by default, standardized rolling log file `<data_dir>/logs/server.log`, and preserved real OS errors, child exit codes/signals, SHA-256 mismatch digests, and post-start plugin crash errors in logs and `/api/v1/providers`.
- **Release Notes & Installer Resilience:** `/api/v1/updates` now caches and exposes release notes; `install.sh`, `install.ps1`, `install-full.sh`, and `install-full.ps1` support `GITHUB_TOKEN`/`GH_TOKEN`, `/releases/latest` redirect fallback, and atomic Windows binary swaps.
