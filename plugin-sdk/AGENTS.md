# plugin-sdk

## Purpose

Standalone child-process SDK (`timbre-provider-sdk`) and runnable test fixture
(`provider-fixture`) for out-of-process `timbre-provider-v1` music provider
plugins.

The SDK is MIT-licensed ([LICENSE](LICENSE)) so plugins built on it can use
any license; the host workspace is AGPL-3.0-only.

This directory is its own Cargo workspace (own `[workspace]`, own `Cargo.lock`,
own `rust-toolchain.toml`) excluded from the root `timbre` workspace. The host
workspace enforces `#![forbid(unsafe_code)]`, while child plugins require a
small audited OS FFI shim (`src/sys.rs`) to:

- duplicate inherited `stdin` and `stdout` into private non-inheritable IPC
  handles and redirect process `stdout` (POSIX fd 1, Windows `STD_OUTPUT_HANDLE`,
  and CRT fd 1) onto `stderr` so rogue library writes cannot corrupt the framed
  binary IPC stream;
- attach a Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), Linux
  `PR_SET_PDEATHSIG(SIGKILL)`, or Unix process group so grandchildren such as
  `yt-dlp` or `ffmpeg` terminate when the plugin exits.

The runtime implements the 12-byte little-endian `timbre-provider-v1` framing
protocol over pure standard-library threads: a two-queue priority writer
(control frames always ahead of `Data` frames capped at 16 KiB), a dedicated
`stdin` reader thread that answers `Ping` directly and exits immediately on
`stdin` EOF, and a credit-aware `DataWriter` driven by `Window` and `Cancel`
frames.

`lyrics::parse_lrc` turns LRC text into the `lines` of a `lyrics` response.
`provider-fixture` answers every optional operation (`lyrics`, `album`,
`artist`, `related`, `station`, `mixes`, `library.write`, typed `collections`) and
sends the extended item metadata; Its `arc1` track is the one item marked `archivable`; it reads as the real
FLAC from `crates/edge/tags/tests/fixtures/tone.flac` so an archived copy
indexes. `TIMBRE_FIXTURE_LEGACY` limits it to the
original six capabilities and `TIMBRE_FIXTURE_ACCOUNT_OPTIONAL` sets
`account_optional` in its `HELLO`.

`mixes` holds the `mixes` response: entries are `playlist` items, a station
is started with `station` `start` and its id in `station`. Without an
account a plugin answers what works anonymously or an empty list; an auth
error would count against the host's circuit breaker for every user.

`setup` holds what a plugin declares for operator setup: `config_fields`
(settings read from `TIMBRE_*` environment variables, which the host stores
encrypted and passes at spawn) and `auth_hints` (interactive link flows,
preferred first). A plugin must answer `HELLO` without any of its settings;
operations that need a missing one answer `PluginError::config_missing`.
Device flows answer `PluginError::auth_pending` and
`PluginError::auth_slow_down` from `account.complete_link`, and
`account.begin_link` receives the client's loopback `redirect_uri` in its
params. The fixture declares `TIMBRE_FIXTURE_TOKEN` (required, and checked
by `search`, under `TIMBRE_FIXTURE_REQUIRE_TOKEN`) and
`TIMBRE_FIXTURE_REGION`, echoes `redirect_uri` into its authorization URL,
and answers the device poll tokens `fixture-poll-pending` and
`fixture-poll-slow` with the two waits. The conformance tool checks the
declarations as `setup.config_fields` and `setup.auth_hints`.

## Ports

None. Plugins are external child processes communicating solely over the
`timbre-provider-v1` framed stdio wire protocol hosted by `crates/edge/plugin`.

## Signals

None.

## Failures

Protocol framing and I/O errors surface as `FrameError` and `std::io::Error`
on the wire layer. Application-level request failures serialize into `Err`
frames (`PluginError` with stable `code`, user-safe `message`, and `retryable`
boolean) without crashing the plugin process.
