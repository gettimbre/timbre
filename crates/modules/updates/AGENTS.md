# crates/modules/updates

## Purpose

Update checks and verified updates of the server and the plugins. The `check`
job wakes hourly and, at most once per 24 h per repository, asks for the
latest server and plugin releases with the cached `ETag`, recording
`checked_at`, `etag`, `latest_version` and `release_url` in
`<data_dir>/updates.json`, next to the `dismissed_version` of
`update --dismiss` and the `installed_version` of `providers update`; every
writer merges into a fresh read under the file's lock. `[updates] check = false` or
`TIMBRE_NO_UPDATE_CHECK=1` ends the job at start.

`timbre update [--check | --dismiss]` and `timbre providers update [--check]`
are the only ways to install anything; the release lookup, download,
SHA-256 verification, archive checks, `.old` swap and pin rewrite live in
`timbre-edge-release`. A Docker, Scoop, Homebrew or WinGet install prints its
own update command and is never replaced. `providers update` reads relative
plugin paths from the config file's directory, as the providers module does,
skips a plugin whose binary is not a file or sits on a network or device
path, and refuses a release older than the one it installed last.

`GET /api/v1/updates` (guarded by `updates.view`, which only admins hold
unless granted) answers from the cache file and never starts a check.

## Ports

- Reads optionally: `Providers`, for the versions the running plugins report

## Signals

- Handles `Started`: puts back a binary an interrupted swap left missing,
  then removes `.old` and `.new` files an earlier update left next to the
  running binary and the configured plugin binaries.

## Failures

- `updates.no_config_file`: `providers update` found plugins but no config
  file to pin them in (they came from environment overrides only).
