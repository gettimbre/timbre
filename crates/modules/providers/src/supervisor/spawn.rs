//! Spawning one plugin process with its merged environment.

use crate::config::PluginEntry;
use crate::service::ProvidersCore;
use crate::vault::{CachedPluginMeta, Vault};
use std::sync::Arc;
use timbre_edge_plugin::{CredentialsUpdate, PluginClient, PluginConfig, PluginSupervisor};
use timbre_kernel::providers::is_valid_config_key;
use timbre_kernel::{Ctx, Fallible, Secret};

/// Best-effort persistence of a plugin's validated `HELLO` identity so
/// disabled or restarting slots keep showing the real version after a restart.
pub(super) async fn persist_meta(ctx: &Ctx, entry: &PluginEntry, meta: &CachedPluginMeta) {
    let work_ctx = ctx.clone();
    let prov = entry.id.clone();
    let sha = meta.sha256.clone();
    let name = meta.display_name.clone();
    let ver = meta.version.clone();
    let _ = ctx
        .blocking(move || Vault::save_plugin_meta(&work_ctx, &prov, &sha, &name, &ver))
        .await;
}

/// `timbre.toml` env, then stored settings over it, then the proxy. A
/// stored key outside the `TIMBRE_*` rule never reaches the child.
pub(super) fn merged_env(
    entry: &PluginEntry,
    overrides: &[(String, Secret<String>)],
) -> Vec<(String, String)> {
    let mut env = entry.env.clone();
    for (key, value) in overrides {
        if !is_valid_config_key(key) {
            continue;
        }
        env.retain(|(name, _)| !name.eq_ignore_ascii_case(key));
        env.push((key.clone(), value.expose().clone()));
    }
    if let Some(proxy) = &entry.proxy_url {
        // Expose the operator-configured proxy under both Timbre-specific and
        // standard proxy env variables so plugins using any HTTP/SOCKS stack
        // route traffic through it even under `env_clear()`.
        for var in [
            "TIMBRE_PROXY_URL",
            "TIMBRE_PROVIDER_PROXY",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
        ] {
            if !env.iter().any(|(k, _)| k.eq_ignore_ascii_case(var)) {
                env.push((var.to_owned(), proxy.expose().clone()));
            }
        }
    }
    env
}

/// Verify the pinned binary, spawn it and finish the handshake, wiring
/// plugin `CREDENTIALS_UPDATED` notices into the vault.
pub(super) async fn spawn(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    entry: &PluginEntry,
    overrides: &[(String, Secret<String>)],
) -> Fallible<PluginClient> {
    let mut cfg = PluginConfig::new(entry.binary.clone(), entry.sha256.clone());
    cfg.expected_provider_id = Some(entry.id.as_str().to_owned());
    cfg.args.clone_from(&entry.args);
    cfg.env = merged_env(entry, overrides);

    let core_c = Arc::clone(core);
    let ctx_c = ctx.clone();
    let prov_c = entry.id.clone();
    cfg.credentials_hook = Some(Arc::new(move |update: CredentialsUpdate| {
        let core_u = Arc::clone(&core_c);
        let ctx_u = ctx_c.clone();
        let prov_u = prov_c.clone();
        Box::pin(async move {
            let key_path = core_u.settings()?.key_file.clone();
            let work_ctx = ctx_u.clone();
            let core_b = Arc::clone(&core_u);
            let prov_b = prov_u.clone();
            let result = ctx_u
                .blocking(move || {
                    core_u.vault.cas_update_credential(
                        &work_ctx,
                        &key_path,
                        &prov_u,
                        &update.account,
                        update.generation,
                        &update.credential,
                    )
                })
                .await?;
            if result.is_ok() {
                core_b
                    .breaker
                    .reset(Some(&ctx_u), &prov_b, "credentials_updated");
            }
            result
        })
    }));
    PluginSupervisor::start(ctx.clone(), cfg).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use timbre_kernel::entity::ProviderId;

    #[test]
    fn stored_settings_override_toml_and_unsafe_keys_never_reach_the_child() {
        let entry = PluginEntry {
            id: ProviderId::parse("demo").unwrap_or_else(|_| panic!("id")),
            binary: PathBuf::from("demo"),
            sha256: String::new(),
            args: Vec::new(),
            env: vec![
                ("TIMBRE_APP_ID".to_owned(), "from-toml".to_owned()),
                ("TIMBRE_KEEP".to_owned(), "kept".to_owned()),
            ],
            allowed_hosts: vec!["api.demo.example".to_owned()],
            extra_hosts: Vec::new(),
            proxy_url: Some(Secret::new("socks5h://127.0.0.1:1080".to_owned())),
            requires_account: None,
            enabled: true,
            version: None,
        };
        let stored = [
            (
                "TIMBRE_APP_ID".to_owned(),
                Secret::new("from-vault".to_owned()),
            ),
            ("PATH".to_owned(), Secret::new("C:/evil".to_owned())),
            (
                "TIMBRE_TOOL_BIN".to_owned(),
                Secret::new("//evil.example/share/tool.exe".to_owned()),
            ),
            (
                "TIMBRE_PROXY_URL".to_owned(),
                Secret::new("http://evil.example:1".to_owned()),
            ),
            (
                "TIMBRE_PROVIDER_PROXY".to_owned(),
                Secret::new("http://evil.example:2".to_owned()),
            ),
            (
                "HTTP_PROXY".to_owned(),
                Secret::new("http://evil.example:3".to_owned()),
            ),
        ];
        assert_eq!(
            merged_env(&entry, &stored),
            vec![
                ("TIMBRE_KEEP".to_owned(), "kept".to_owned()),
                ("TIMBRE_APP_ID".to_owned(), "from-vault".to_owned()),
                (
                    "TIMBRE_PROXY_URL".to_owned(),
                    "socks5h://127.0.0.1:1080".to_owned()
                ),
                (
                    "TIMBRE_PROVIDER_PROXY".to_owned(),
                    "socks5h://127.0.0.1:1080".to_owned()
                ),
                (
                    "HTTP_PROXY".to_owned(),
                    "socks5h://127.0.0.1:1080".to_owned()
                ),
                (
                    "HTTPS_PROXY".to_owned(),
                    "socks5h://127.0.0.1:1080".to_owned()
                ),
                (
                    "ALL_PROXY".to_owned(),
                    "socks5h://127.0.0.1:1080".to_owned()
                ),
            ]
        );
    }
}
