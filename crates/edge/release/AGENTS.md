# timbre-edge-release

## Purpose

Verified releases for the `updates` module: the latest release of a fixed
repository, its assets, their checksums, their archives and the swap of the
files they replace.

- `Repo` holds the only repository slugs (`gettimbre/timbre`,
  `gettimbre/timbre-providers`); every URL is built from one of them and a
  `Version` that parsed as `vX.Y.Z[-pre]`, whose text is digits, letters,
  `.` and `-` only. Nothing from config or a response chooses a host, a
  repository or a download URL.
- `ReleaseClient` fetches through `timbre-edge-fetch` with an HTTPS-only
  policy allowing `api.github.com`, `github.com`,
  `objects.githubusercontent.com` and `release-assets.githubusercontent.com`,
  checked again on each of at most five redirect hops. Requests carry a fixed
  `timbre/<version>` user agent, an `Accept` header and the cached `ETag`;
  a `304` costs nothing against the anonymous rate limit. A refused or
  unusable API answer falls back to the redirect of
  `github.com/<slug>/releases/latest`. It owns a current-thread tokio
  runtime: call it from a CLI thread or a blocking worker.
- `Sums` parses `SHA256SUMS.txt` strictly (one `<hex>  <name>` per line, no
  duplicates, plain file names) and compares digests in constant time.
  `fetch_verified` checks the archive before unpacking a single entry.
- `unpack` reads `.zip` (stored and deflated, CRC-32 checked; no zip64,
  encryption or multi-disk) and `.tar.gz` into memory, capped at 512 MiB and
  4096 entries. An absolute path, `..`, a drive or stream name, a link, a
  device or a duplicate name refuses the whole archive.
- `replace_file` stages `<name>.new`, renames the current file to
  `<name>.old` (`<name>.<n>.old` while an older one is still running) and the
  staged one into place, which Windows allows for a running executable;
  `cleanup_stale` removes the leftovers at a later start.
- `rewrite_pins` changes only the characters inside each plugin's
  `sha256 = "..."` and proves, by parsing both texts, that nothing else
  changed; `write_atomic` replaces the file in one rename and refuses a
  symlink. `install_plugins` prepares the new text before swapping any
  binary and puts every binary back when a later step fails.
- `InstallKind` tells standalone installs from Docker, Scoop, Homebrew and
  `WinGet` ones, which are never replaced, and names each one's command.
- `UpdateCache` is the `updates.json` record; `UpdatesStatus` the
  `GET /api/v1/updates` body, whose release pages are rebuilt from the slugs.

The `testing` feature adds `Source::loopback` for the crate's own tests; no
shipped build enables it.

## Ports

None.

## Signals

None.

## Failures

- `release.lookup_failed`: the release or an asset could not be fetched or
  read (GitHub unreachable, a non-200 asset, no tag on the release page).
- `release.sums_invalid`: `SHA256SUMS.txt` is malformed or does not list the
  asset.
- `release.checksum_mismatch`: the asset does not hash to its listed value.
- `release.archive_refused`: a malformed archive or an unsafe entry.
- `release.install_failed`: a file could not be staged, swapped or written.
- `release.pins_failed`: the config cannot be repinned without changing
  anything else, or cannot be written.
- `release.unsupported_platform`: no release archive for this platform.
