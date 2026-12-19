//! Structured log events emitted by the `providers` module.

use timbre_kernel::LogEvent;

/// Background plugin supervision job lifecycle event.
pub const SUPERVISE: LogEvent = LogEvent::new("providers.supervise");
/// Module started with configured plugin count.
pub const STARTED: LogEvent = LogEvent::new("providers.started");
/// One configured provider failed to spawn or complete initial handshake.
pub const PROVIDER_FAILED: LogEvent = LogEvent::new("providers.provider_failed");
/// User linked an external provider account.
pub const LINKED: LogEvent = LogEvent::new("providers.linked");
/// User unlinked an external provider account.
pub const UNLINKED: LogEvent = LogEvent::new("providers.unlinked");
/// Plugin-initiated credential rotation persisted via CAS.
pub const CREDENTIALS_UPDATED: LogEvent = LogEvent::new("providers.credentials_updated");
/// Plugin-initiated credential rotation ignored (stale generation or unlinked account).
pub const CREDENTIALS_UPDATE_IGNORED: LogEvent =
    LogEvent::new("providers.credentials_update_ignored");
/// New vault AEAD key file created on disk.
pub const VAULT_KEY_CREATED: LogEvent = LogEvent::new("providers.vault_key_created");
/// Vault key file missing or corrupt while encrypted accounts exist in SQLite.
pub const VAULT_KEY_LOST: LogEvent = LogEvent::new("providers.vault_key_lost");
/// Vault key file or parent directory has overly permissive Unix permissions.
pub const VAULT_KEY_PERMISSIVE: LogEvent = LogEvent::new("providers.vault_key_permissive");
/// Remote artwork fetched, decoded, and stored in the disk LRU cache.
pub const ART_CACHED: LogEvent = LogEvent::new("providers.art_cached");
/// Remote artwork entries evicted from disk LRU cache to enforce size cap.
pub const ART_EVICTED: LogEvent = LogEvent::new("providers.art_evicted");
/// User credentials and in-memory caches purged on `UserRemoved`.
pub const USER_PURGED: LogEvent = LogEvent::new("providers.user_purged");
/// Plugin declared a `fetch_hosts` entry rejected or outside the admin allowlist.
pub const HOST_OUTSIDE_ALLOWLIST: LogEvent = LogEvent::new("providers.host_outside_allowlist");
/// Cached remote stream locator was re-resolved after an upstream expiry status.
pub const LOCATOR_REFRESHED: LogEvent = LogEvent::new("providers.locator_refreshed");
/// A transient locate or stream-open failure is being retried once before failing over.
pub const LOCATE_RETRIED: LogEvent = LogEvent::new("providers.locate_retried");
/// A plugin item carried keys outside the protocol; they were kept in `ext`.
pub const ITEM_EXTRA_FIELDS: LogEvent = LogEvent::new("providers.item_extra_fields");
/// An operator stored or removed plugin settings (key names only).
pub const CONFIG_CHANGED: LogEvent = LogEvent::new("providers.config_changed");
/// An operator turned a plugin on or off.
pub const ENABLED_CHANGED: LogEvent = LogEvent::new("providers.enabled_changed");
/// One plugin was restarted with new settings.
pub const RELOADED: LogEvent = LogEvent::new("providers.reloaded");
/// A stored plugin setting could not be decrypted and was skipped.
pub const CONFIG_UNREADABLE: LogEvent = LogEvent::new("providers.config_unreadable");
/// A fallback source could not be searched or a candidate could not play.
pub const FALLBACK_SOURCE_FAILED: LogEvent = LogEvent::new("providers.fallback_source_failed");
/// A search for a fallback found no playable copy: `sources` lists every
/// source asked as `source=reason` (`no_match`, `client_drm` or a failure
/// code).
pub const FALLBACK_UNRESOLVED: LogEvent = LogEvent::new("providers.fallback_unresolved");
/// A MusicBrainz ISRC lookup ran during cross-script fallback resolution.
pub const FALLBACK_MUSICBRAINZ_LOOKUP: LogEvent =
    LogEvent::new("providers.fallback_musicbrainz_lookup");
/// A Deezer ISRC fallback lookup ran after MusicBrainz returned 503 or no recordings.
pub const FALLBACK_DEEZER_LOOKUP: LogEvent = LogEvent::new("providers.fallback_deezer_lookup");
/// A unified federated search completed across library and ready providers.
pub const UNIFIED_SEARCH: LogEvent = LogEvent::new("providers.unified_search");
/// One source timed out or failed during unified federated search.
pub const UNIFIED_SEARCH_SOURCE_FAILED: LogEvent =
    LogEvent::new("providers.unified_search_source_failed");
/// One provider timed out or failed while the mix feed was collected.
pub const MIXES_SOURCE_FAILED: LogEvent = LogEvent::new("providers.mixes_source_failed");
/// Per-provider circuit breaker opened after consecutive errors or a failed probe.
pub const CIRCUIT_OPENED: LogEvent = LogEvent::new("providers.circuit_opened");
/// Per-provider circuit breaker admitted a single half-open recovery probe.
pub const CIRCUIT_HALF_OPEN: LogEvent = LogEvent::new("providers.circuit_half_open");
/// Per-provider circuit breaker closed after a successful probe, re-login, or reload.
pub const CIRCUIT_CLOSED: LogEvent = LogEvent::new("providers.circuit_closed");
/// A request was fast-failed in 0ms because the provider's circuit breaker is open.
pub const CIRCUIT_SKIPPED: LogEvent = LogEvent::new("providers.circuit_skipped");
