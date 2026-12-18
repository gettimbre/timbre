//! Configuration for the `[providers]` section and test fetch-policy hooks.

use crate::failures::ProvidersFailure;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use timbre_edge_config::{Config, ServerSection, serde};
use timbre_edge_fetch::{FetchPolicy, is_valid_host_pattern, validate_proxy_url};
use timbre_edge_plugin::Sha256Pin;
use timbre_edge_sqlite::SharedDatabase;
use timbre_kernel::entity::ProviderId;
use timbre_kernel::{Ctx, Fallible, Secret};

/// Default key file name inside `[server].data_dir`.
pub(crate) const DEFAULT_KEY_FILENAME: &str = "providers.key";
/// Default disk cache cap for remote artwork (512 MiB).
const DEFAULT_ART_CACHE_MB: u64 = 512;
/// Default in-memory per-user snapshot cache byte cap (64 MiB).
const DEFAULT_SNAPSHOT_CACHE_MB: usize = 64;
/// Default in-memory per-user snapshot cache entry cap.
const DEFAULT_SNAPSHOT_CACHE_ENTRIES: usize = 50_000;
/// Default concurrent remote audio streams per `(user, provider)`.
const DEFAULT_MAX_STREAMS_PER_USER: usize = 4;

/// Test-only kernel resource overriding the outbound [`FetchPolicy`] used by
/// [`RemoteArtwork`](timbre_kernel::providers::RemoteArtwork) (for example to
/// permit a local loopback HTTP fixture server without adding a production
/// config footgun).
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct ArtFetchPolicyOverride(pub FetchPolicy);

/// Test-only kernel resource overriding the outbound [`FetchPolicy`] used by
/// direct HTTP/HLS remote audio streaming (for example to permit a local
/// loopback HTTP/HLS fixture server in integration tests).
#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct StreamFetchPolicyOverride(pub FetchPolicy);

#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(crate = "timbre_edge_config::serde", default, deny_unknown_fields)]
struct RawSection {
    key_file: Option<String>,
    art_cache_mb: Option<u64>,
    snapshot_cache_mb: Option<usize>,
    snapshot_cache_entries: Option<usize>,
    max_streams_per_user: Option<usize>,
    fallback_enabled: Option<bool>,
    smart_resolver_enabled: Option<bool>,
    fallback_order: Vec<String>,
    source_priority: Vec<String>,
    plugins: BTreeMap<String, RawPluginSection>,
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(crate = "timbre_edge_config::serde", default, deny_unknown_fields)]
struct RawPluginSection {
    binary: String,
    sha256: String,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    allowed_hosts: Vec<String>,
    extra_hosts: Vec<String>,
    proxy_url: Option<String>,
    requires_account: Option<bool>,
    enabled: Option<bool>,
    version: Option<String>,
}

/// Validated configuration for one external provider plugin.
#[derive(Clone, Debug)]
pub(crate) struct PluginEntry {
    pub(crate) id: ProviderId,
    pub(crate) binary: PathBuf,
    pub(crate) sha256: String,
    pub(crate) args: Vec<String>,
    pub(crate) env: Vec<(String, String)>,
    pub(crate) allowed_hosts: Vec<String>,
    pub(crate) extra_hosts: Vec<String>,
    pub(crate) proxy_url: Option<Secret<String>>,
    /// Admin override; `None` follows the plugin's `HELLO` (fail-safe `true`
    /// until the plugin has said otherwise).
    pub(crate) requires_account: Option<bool>,
    /// `enabled` from `timbre.toml`; a value an operator stored wins.
    pub(crate) enabled: bool,
    /// Optional configured version hint reported before the first `HELLO`.
    pub(crate) version: Option<String>,
}

/// Resolved runtime settings for the `providers` module.
#[derive(Clone, Debug)]
pub(crate) struct Settings {
    pub(crate) key_file: PathBuf,
    pub(crate) art_cache_dir: PathBuf,
    pub(crate) art_cache_bytes: u64,
    pub(crate) snapshot_cache_bytes: usize,
    pub(crate) snapshot_cache_entries: usize,
    pub(crate) max_streams_per_user: usize,
    /// Play a remote track from the library or another provider when its
    /// own source cannot deliver full audio.
    pub(crate) fallback_enabled: bool,
    /// Proactively upgrade playback to a strictly higher-priority source
    /// (`Local (FLAC/ALAC > lossy) -> Lossless providers -> others`).
    pub(crate) smart_resolver_enabled: bool,
    /// Providers tried first for a fallback, in this order.
    pub(crate) fallback_order: Vec<ProviderId>,
    /// Optional explicit Smart Source Resolver upgrade ladder; when empty,
    /// the default lossless-first ladder (`tidal`, `qobuz` > `yandex` > others)
    /// applies.
    pub(crate) source_priority: Vec<ProviderId>,
    pub(crate) plugins: Vec<PluginEntry>,
}

impl Settings {
    /// Load and validate `[providers]` from `ctx`.
    ///
    /// # Errors
    /// Returns `providers.invalid_config` if any configured provider id,
    /// binary path, SHA-256 pin, or cache limit is invalid.
    pub(crate) fn load(ctx: &Ctx) -> Fallible<Self> {
        let Some(config) = ctx.resource::<Config>() else {
            let base = default_data_dir(ctx);
            return Ok(Self {
                key_file: base.join(DEFAULT_KEY_FILENAME),
                art_cache_dir: base.join("remote_art"),
                art_cache_bytes: DEFAULT_ART_CACHE_MB.saturating_mul(1024 * 1024),
                snapshot_cache_bytes: DEFAULT_SNAPSHOT_CACHE_MB.saturating_mul(1024 * 1024),
                snapshot_cache_entries: DEFAULT_SNAPSHOT_CACHE_ENTRIES,
                max_streams_per_user: DEFAULT_MAX_STREAMS_PER_USER,
                fallback_enabled: true,
                smart_resolver_enabled: true,
                fallback_order: Vec::new(),
                source_priority: Vec::new(),
                plugins: Vec::new(),
            });
        };

        let raw: RawSection = config.section("providers")?;
        let server: ServerSection = config.section("server")?;
        let base = PathBuf::from(&server.data_dir);

        let key_file = if let Some(path) = raw.key_file {
            if path.trim().is_empty() {
                return Err(ProvidersFailure::InvalidConfig(
                    "[providers].key_file must not be empty".to_owned(),
                )
                .boxed());
            }
            PathBuf::from(path)
        } else {
            base.join(DEFAULT_KEY_FILENAME)
        };

        let art_cache_mb = raw.art_cache_mb.unwrap_or(DEFAULT_ART_CACHE_MB);
        let snapshot_cache_mb = raw.snapshot_cache_mb.unwrap_or(DEFAULT_SNAPSHOT_CACHE_MB);
        let snapshot_cache_entries = raw
            .snapshot_cache_entries
            .unwrap_or(DEFAULT_SNAPSHOT_CACHE_ENTRIES);
        let max_streams_per_user = raw
            .max_streams_per_user
            .unwrap_or(DEFAULT_MAX_STREAMS_PER_USER);

        if snapshot_cache_entries == 0 || max_streams_per_user == 0 {
            return Err(ProvidersFailure::InvalidConfig(
                "[providers] cache and stream limits must be positive".to_owned(),
            )
            .boxed());
        }

        let fallback_order = parse_provider_list(&raw.fallback_order, "fallback_order")?;
        let source_priority = parse_provider_list(&raw.source_priority, "source_priority")?;

        let config_dir = config.path().and_then(Path::parent);
        let mut plugins = Vec::with_capacity(raw.plugins.len());
        for (raw_id, entry) in raw.plugins {
            plugins.push(parse_plugin_entry(&raw_id, entry, config_dir)?);
        }

        Ok(Self {
            key_file,
            art_cache_dir: base.join("remote_art"),
            art_cache_bytes: art_cache_mb.saturating_mul(1024 * 1024),
            snapshot_cache_bytes: snapshot_cache_mb.saturating_mul(1024 * 1024),
            snapshot_cache_entries,
            max_streams_per_user,
            fallback_enabled: raw.fallback_enabled.unwrap_or(true),
            smart_resolver_enabled: raw.smart_resolver_enabled.unwrap_or(true),
            fallback_order,
            source_priority,
            plugins,
        })
    }
}

fn parse_provider_list(raw: &[String], key: &str) -> Fallible<Vec<ProviderId>> {
    let mut out = Vec::with_capacity(raw.len());
    for raw_id in raw {
        let id = ProviderId::parse(raw_id).map_err(|_| {
            ProvidersFailure::InvalidConfig(format!(
                "[providers].{key} has invalid provider id `{raw_id}`"
            ))
            .boxed()
        })?;
        if !out.contains(&id) {
            out.push(id);
        }
    }
    Ok(out)
}

/// A relative `binary` is read from the config file's directory, so the
/// service and `timbre providers update` find the same file whatever their
/// working directories.
fn parse_plugin_entry(
    raw_id: &str,
    entry: RawPluginSection,
    config_dir: Option<&Path>,
) -> Fallible<PluginEntry> {
    let id = ProviderId::parse(raw_id).map_err(|_| {
        ProvidersFailure::InvalidConfig(format!("invalid provider id `{raw_id}`")).boxed()
    })?;
    if entry.binary.trim().is_empty() {
        return Err(ProvidersFailure::InvalidConfig(format!(
            "provider `{raw_id}` requires a non-empty binary path"
        ))
        .boxed());
    }
    Sha256Pin::parse_hex(&entry.sha256).map_err(|_| {
        ProvidersFailure::InvalidConfig(format!(
            "provider `{raw_id}` requires a valid 64-hex sha256 pin"
        ))
        .boxed()
    })?;
    for host in entry.allowed_hosts.iter().chain(&entry.extra_hosts) {
        if !is_valid_host_pattern(host) {
            return Err(ProvidersFailure::InvalidConfig(format!(
                "provider `{raw_id}` has invalid host allowlist pattern `{host}`"
            ))
            .boxed());
        }
    }
    let proxy_url = match entry.proxy_url {
        Some(raw_proxy) => {
            validate_proxy_url(&raw_proxy).map_err(|_| {
                ProvidersFailure::InvalidConfig(format!(
                    "provider `{raw_id}` has invalid `proxy_url` (must be `http://` or `socks5h://`)"
                ))
                .boxed()
            })?;
            if entry.allowed_hosts.is_empty() {
                return Err(ProvidersFailure::InvalidConfig(format!(
                    "provider `{raw_id}` sets `proxy_url` and must configure explicit `allowed_hosts`"
                ))
                .boxed());
            }
            Some(Secret::new(raw_proxy))
        }
        None => None,
    };
    let version = entry
        .version
        .map(|raw| raw.trim().to_owned())
        .filter(|v| !v.is_empty() && v.len() <= 64 && !v.chars().any(char::is_control));
    Ok(PluginEntry {
        id,
        binary: config_dir.map_or_else(
            || PathBuf::from(&entry.binary),
            |dir| dir.join(&entry.binary),
        ),
        sha256: entry.sha256,
        args: entry.args,
        env: entry.env.into_iter().collect(),
        allowed_hosts: entry.allowed_hosts,
        extra_hosts: entry.extra_hosts,
        proxy_url,
        requires_account: entry.requires_account,
        enabled: entry.enabled.unwrap_or(true),
        version,
    })
}

fn default_data_dir(ctx: &Ctx) -> PathBuf {
    ctx.resource::<SharedDatabase>()
        .and_then(|shared| {
            shared
                .path()
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| PathBuf::from(ServerSection::default().data_dir))
}

pub(crate) fn shared_db(ctx: &Ctx) -> Fallible<Arc<SharedDatabase>> {
    SharedDatabase::require(ctx, ProvidersFailure::NotConfigured)
}

#[cfg(test)]
mod tests {
    use super::{RawPluginSection, parse_plugin_entry};
    use std::path::{Path, PathBuf};

    #[test]
    fn a_relative_plugin_binary_is_found_next_to_the_config_file() {
        let entry = |binary: &str| RawPluginSection {
            binary: binary.to_owned(),
            sha256: "0".repeat(64),
            ..RawPluginSection::default()
        };
        let dir = Path::new("/etc/timbre");
        let resolved = |binary: &str, dir: Option<&Path>| {
            parse_plugin_entry("alpha", entry(binary), dir)
                .map(|plugin| plugin.binary)
                .ok()
        };
        assert_eq!(
            resolved("provider-alpha", Some(dir)),
            Some(dir.join("provider-alpha"))
        );
        let absolute = if cfg!(windows) {
            "C:\\timbre\\provider-alpha.exe"
        } else {
            "/opt/timbre/provider-alpha"
        };
        assert_eq!(resolved(absolute, Some(dir)), Some(PathBuf::from(absolute)));
        assert_eq!(
            resolved("provider-alpha", None),
            Some(PathBuf::from("provider-alpha"))
        );
    }
}
