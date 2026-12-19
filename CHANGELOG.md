# Changelog

## v0.1.12

### Highlights
- **Everyday Zero-Guesswork CLI:** Added `timbre doctor`, `timbre status`, `timbre plugin list|sync|verify|enable|disable`, `timbre logs`, and `timbre bugreport` so users never have to hand-compute SHA-256 hashes or edit raw TOML files.
- **Predictable Config Discovery:** `timbre` now searches `--config`, `TIMBRE_CONFIG`, `./timbre.toml`, `$XDG_CONFIG_HOME/timbre/timbre.toml`, `~/.config/timbre/timbre.toml`, and `$XDG_DATA_HOME/timbre/timbre.toml`, and `timbre db check` refuses to silently create an empty database in CWD.
- **CLI & Health Probe Fixes:** `--help` / `-h` (global and per-subcommand) and `--version` exit `0`; `timbre health` supports HTTP, HTTPS/TLS (including self-signed loopback certs), human output, and `--json`.
- **Diagnostics & Logging Polish:** Admin-gated `GET /api/v1/diagnostics/bundle` (`api.diagnostics`), disabled sample `hello` module by default, standardized rolling log file `<data_dir>/logs/server.log`, and preserved real OS errors, child exit codes/signals, SHA-256 mismatch digests, and post-start plugin crash errors in logs and `/api/v1/providers`.
- **Release Notes & Installer Resilience:** `/api/v1/updates` now caches and exposes release notes; `install.sh`, `install.ps1`, `install-full.sh`, and `install-full.ps1` support `GITHUB_TOKEN`/`GH_TOKEN`, `/releases/latest` redirect fallback, and atomic Windows binary swaps.
