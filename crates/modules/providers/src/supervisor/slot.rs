//! One configured provider: its settings, its running client and what the
//! last `HELLO` declared.

use crate::config::PluginEntry;
use crate::log_events;
use crate::vault::CachedPluginMeta;
use timbre_edge_fetch::{host_allowed, is_valid_host_pattern};
use timbre_edge_plugin::{PluginClient, PluginHello};
use timbre_kernel::providers::{ProviderAuthKind, ProviderDescriptor, ProviderHealth};
use timbre_kernel::{Ctx, Secret, log};

pub(super) struct ProviderSlot {
    pub(super) entry: PluginEntry,
    pub(super) client: Option<PluginClient>,
    pub(super) fallback_health: ProviderHealth,
    pub(super) enabled: bool,
    /// Operator-stored settings, applied over `entry.env` at spawn.
    pub(super) overrides: Vec<(String, Secret<String>)>,
    /// The last `HELLO`, kept after the process stops so a stopped or
    /// failing plugin still shows its settings.
    pub(super) last_hello: Option<PluginHello>,
    /// Persisted `display_name` and `version` from a previous `HELLO` for the
    /// same pinned binary digest, so disabled or starting plugins still report
    /// their real version across restarts.
    pub(super) cached_meta: Option<CachedPluginMeta>,
    pub(super) last_error: Option<String>,
    /// Bumped by every start or stop; a spawn that finishes after a newer
    /// one began is discarded.
    pub(super) generation: u64,
}

impl ProviderSlot {
    pub(super) fn new(entry: &PluginEntry) -> Self {
        Self {
            entry: entry.clone(),
            client: None,
            fallback_health: if entry.enabled {
                ProviderHealth::Starting
            } else {
                ProviderHealth::Disabled
            },
            enabled: entry.enabled,
            overrides: Vec::new(),
            last_hello: None,
            cached_meta: None,
            last_error: None,
            generation: 0,
        }
    }

    fn live_descriptor(&self) -> Option<ProviderDescriptor> {
        self.client
            .as_ref()
            .and_then(PluginClient::descriptor)
            .or_else(|| self.last_hello.as_ref()?.to_descriptor().ok())
    }

    pub(super) fn hello(&self) -> Option<PluginHello> {
        self.client
            .as_ref()
            .and_then(PluginClient::hello)
            .or_else(|| self.last_hello.clone())
    }

    pub(super) fn requires_account(&self) -> bool {
        if let Some(admin) = self.entry.requires_account {
            return admin;
        }
        self.live_descriptor()
            .is_none_or(|desc| !desc.account_optional)
    }

    pub(super) fn health(&self) -> ProviderHealth {
        if !self.enabled {
            return ProviderHealth::Disabled;
        }
        self.client
            .as_ref()
            .map_or(self.fallback_health, PluginClient::health)
    }

    pub(super) fn current_last_error(&self) -> Option<String> {
        self.client
            .as_ref()
            .and_then(PluginClient::last_error)
            .or_else(|| self.last_error.clone())
    }

    pub(super) fn descriptor(&self) -> ProviderDescriptor {
        if let Some(mut desc) = self.live_descriptor() {
            desc.account_optional = !self.requires_account();
            return desc;
        }
        let matching_cache = self
            .cached_meta
            .as_ref()
            .filter(|m| m.sha256.eq_ignore_ascii_case(&self.entry.sha256));
        let display_name = matching_cache.map_or_else(
            || self.entry.id.as_str().to_owned(),
            |m| m.display_name.clone(),
        );
        let version = matching_cache
            .map(|m| m.version.clone())
            .or_else(|| self.entry.version.clone())
            .unwrap_or_default();
        ProviderDescriptor {
            id: self.entry.id.clone(),
            display_name,
            version,
            auth_kind: if self.requires_account() {
                ProviderAuthKind::TokenPaste
            } else {
                ProviderAuthKind::None
            },
            deliveries: Vec::new(),
            supports_search: false,
            supports_collections: false,
            capabilities: Vec::new(),
            account_optional: !self.requires_account(),
        }
    }

    pub(super) fn allowed_hosts(&self) -> Vec<String> {
        // Admin-configured `allowed_hosts` is authoritative when non-empty (and
        // mandatory whenever `proxy_url` is set); never union untrusted plugin
        // `hello.fetch_hosts` on top of an explicit admin allowlist.
        let mut hosts = if !self.entry.allowed_hosts.is_empty() || self.entry.proxy_url.is_some() {
            self.entry.allowed_hosts.clone()
        } else if let Some(hello) = self.client.as_ref().and_then(PluginClient::hello) {
            hello
                .fetch_hosts
                .into_iter()
                .filter(|h| is_valid_host_pattern(h))
                .collect()
        } else {
            Vec::new()
        };
        for extra in &self.entry.extra_hosts {
            if !hosts.iter().any(|e| e.eq_ignore_ascii_case(extra)) {
                hosts.push(extra.clone());
            }
        }
        hosts
    }
}

pub(super) fn audit_hello_hosts(ctx: &Ctx, entry: &PluginEntry, hello: &PluginHello) {
    let admin_override = !entry.allowed_hosts.is_empty();
    for host in &hello.fetch_hosts {
        if !is_valid_host_pattern(host) {
            log!(
                ctx,
                warn,
                log_events::HOST_OUTSIDE_ALLOWLIST,
                provider = entry.id.as_str(),
                host = host.as_str(),
                reason = "invalid_or_broad_pattern"
            );
            continue;
        }
        if admin_override {
            let probe = host
                .strip_prefix("*.")
                .map_or_else(|| host.clone(), |suffix| format!("sub.{suffix}"));
            if !host_allowed(&probe, &entry.allowed_hosts)
                && !host_allowed(&probe, &entry.extra_hosts)
            {
                log!(
                    ctx,
                    warn,
                    log_events::HOST_OUTSIDE_ALLOWLIST,
                    provider = entry.id.as_str(),
                    host = host.as_str(),
                    reason = "outside_admin_allowlist"
                );
            }
        }
    }
}
