//! [`ProviderSetup`]: operator settings and on/off switches, each change
//! restarting only the plugin it concerns.

use crate::failures::ProvidersFailure;
use crate::log_events;
use crate::service::{ProvidersCore, ProvidersService};
use crate::supervisor::SetupView;
use crate::vault::Vault;
use std::sync::Arc;
use timbre_edge_plugin::PluginHello;
use timbre_kernel::entity::ProviderId;
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::{
    ConfigChange, ConfigFieldState, ConfigRequirement, ProviderHealth, ProviderSetup,
    ProviderSetupStatus, SetupState, is_valid_config_key, is_valid_config_value,
};
use timbre_kernel::{BoxFuture, Ctx, Fallible, Permission, log};

/// Change plugin settings and turn plugins on or off.
pub const MANAGE: Permission = Permission::new("providers.manage");

const MAX_CHANGES: usize = 32;

fn require_manager(ctx: &Ctx) -> Fallible {
    match ctx.principal() {
        Some(principal) if principal.has(MANAGE) => Ok(()),
        _ => {
            ctx.deny_permission(MANAGE);
            Err(ProvidersFailure::Forbidden.boxed())
        }
    }
}

fn unknown(provider: &ProviderId) -> Box<dyn timbre_kernel::Failure> {
    ProvidersFailure::UnknownProvider(provider.as_str().to_owned()).boxed()
}

/// The setup view of one provider for `user`; `manager` also sees the
/// values of non-secret settings.
fn build(
    core: &ProvidersCore,
    provider: &ProviderId,
    view: SetupView,
    user: Option<&UserName>,
    manager: bool,
) -> ProviderSetupStatus {
    let declared = view
        .hello
        .as_ref()
        .map_or_else(Vec::new, PluginHello::config_fields);
    let mut missing_required = Vec::new();
    let mut missing_playback = Vec::new();
    let fields: Vec<ConfigFieldState> = declared
        .into_iter()
        .map(|field| {
            let stored = view
                .overrides
                .iter()
                .find(|(key, _)| key == &field.key)
                .map(|(_, value)| value.expose().clone());
            let toml = view
                .toml_env
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(&field.key))
                .map(|(_, value)| value.clone());
            let current = stored.or(toml);
            let is_set = current.is_some();
            if !is_set && field.default_value.is_none() {
                match field.requirement {
                    ConfigRequirement::Required => missing_required.push(field.key.clone()),
                    ConfigRequirement::Playback => missing_playback.push(field.key.clone()),
                    ConfigRequirement::Optional => {}
                }
            }
            let value = (manager && !field.secret).then_some(current).flatten();
            ConfigFieldState {
                field,
                is_set,
                value,
            }
        })
        .collect();
    let linked = user.is_some_and(|user| core.accounts.get(user, provider).is_some());
    let state = if !view.enabled {
        SetupState::Disabled
    } else if view.health == ProviderHealth::Failed || view.last_error.is_some() {
        SetupState::Error
    } else if matches!(
        view.health,
        ProviderHealth::Starting | ProviderHealth::Degraded
    ) {
        SetupState::Starting
    } else if !missing_required.is_empty() {
        SetupState::NeedsConfig
    } else if linked {
        SetupState::Linked
    } else {
        SetupState::Ready
    };
    ProviderSetupStatus {
        provider: provider.clone(),
        enabled: view.enabled,
        state,
        fields,
        missing_required,
        missing_playback,
        auth_hints: view
            .hello
            .as_ref()
            .map_or_else(Vec::new, PluginHello::auth_hints),
        last_error: view.last_error,
    }
}

fn status_for(
    core: &ProvidersCore,
    ctx: &Ctx,
    provider: &ProviderId,
) -> Fallible<ProviderSetupStatus> {
    let view = core
        .supervisor
        .setup_view(provider)
        .ok_or_else(|| unknown(provider))?;
    let principal = ctx.principal();
    let user = principal.as_ref().map(|p| p.user().clone());
    let manager = principal.as_ref().is_some_and(|p| p.has(MANAGE));
    Ok(build(core, provider, view, user.as_ref(), manager))
}

/// Check `changes` against what the plugin declared in its last `HELLO`.
fn validate(
    core: &ProvidersCore,
    provider: &ProviderId,
    changes: Vec<ConfigChange>,
) -> Fallible<Vec<ConfigChange>> {
    let view = core
        .supervisor
        .setup_view(provider)
        .ok_or_else(|| unknown(provider))?;
    let declared: Option<Vec<String>> = view.hello.as_ref().map(|hello| {
        hello
            .config_fields()
            .into_iter()
            .map(|field| field.key)
            .collect()
    });
    check_changes(declared.as_deref(), changes)
}

/// Normalize and check `changes`: `""` becomes a removal, keys must follow
/// the `TIMBRE_*` rule and be among the settings the plugin declares. A
/// plugin that has not answered `HELLO` declares nothing yet, so only
/// removals pass.
fn check_changes(
    declared: Option<&[String]>,
    changes: Vec<ConfigChange>,
) -> Fallible<Vec<ConfigChange>> {
    if changes.is_empty() || changes.len() > MAX_CHANGES {
        return Err(ProvidersFailure::BadRequest("Send between 1 and 32 settings.").boxed());
    }
    let mut out: Vec<ConfigChange> = Vec::with_capacity(changes.len());
    for mut change in changes {
        if !is_valid_config_key(&change.key) {
            return Err(ProvidersFailure::BadRequest(
                "A setting name must be TIMBRE_ followed by A-Z, 0-9 or _.",
            )
            .boxed());
        }
        if change.value.as_ref().is_some_and(|v| v.expose().is_empty()) {
            change.value = None;
        }
        match declared {
            Some(keys) if !keys.contains(&change.key) => {
                return Err(ProvidersFailure::BadRequest(
                    "The plugin does not declare this setting.",
                )
                .boxed());
            }
            None if change.value.is_some() => {
                return Err(ProvidersFailure::BadRequest(
                    "The plugin has not started yet; settings can only be cleared.",
                )
                .boxed());
            }
            _ => {}
        }
        if change
            .value
            .as_ref()
            .is_some_and(|v| !is_valid_config_value(v.expose()))
        {
            return Err(ProvidersFailure::BadRequest(
                "A setting value must be at most 4096 bytes without control characters.",
            )
            .boxed());
        }
        out.retain(|c| c.key != change.key);
        out.push(change);
    }
    Ok(out)
}

async fn restart_and_report(
    core: &Arc<ProvidersCore>,
    ctx: &Ctx,
    provider: &ProviderId,
) -> Fallible<ProviderSetupStatus> {
    core.supervisor.restart(core, ctx, provider).await;
    core.locators.invalidate_provider(provider);
    let status = status_for(core, ctx, provider)?;
    log!(
        ctx,
        info,
        log_events::RELOADED,
        provider = provider.as_str(),
        state = status.state.as_str()
    );
    Ok(status)
}

impl ProviderSetup for ProvidersService {
    fn setup_all(&self, ctx: &Ctx) -> BoxFuture<Fallible<Vec<ProviderSetupStatus>>> {
        let core = Arc::clone(&self.core);
        let ctx = ctx.clone();
        Box::pin(async move {
            core.supervisor
                .ids()
                .iter()
                .map(|id| status_for(&core, &ctx, id))
                .collect()
        })
    }

    fn setup(&self, ctx: &Ctx, provider: &ProviderId) -> BoxFuture<Fallible<ProviderSetupStatus>> {
        let core = Arc::clone(&self.core);
        let ctx = ctx.clone();
        let provider = provider.clone();
        Box::pin(async move {
            require_manager(&ctx)?;
            status_for(&core, &ctx, &provider)
        })
    }

    fn configure(
        &self,
        ctx: &Ctx,
        provider: &ProviderId,
        changes: Vec<ConfigChange>,
    ) -> BoxFuture<Fallible<ProviderSetupStatus>> {
        let core = Arc::clone(&self.core);
        let ctx = ctx.clone();
        let provider = provider.clone();
        Box::pin(async move {
            require_manager(&ctx)?;
            let changes = validate(&core, &provider, changes)?;
            let key_path = core.settings()?.key_file.clone();
            let (core_w, ctx_w, prov_w, changes_w) = (
                Arc::clone(&core),
                ctx.clone(),
                provider.clone(),
                changes.clone(),
            );
            ctx.blocking(move || {
                core_w
                    .vault
                    .store_settings(&ctx_w, &key_path, &prov_w, &changes_w)
            })
            .await??;
            core.supervisor.apply_changes(&provider, &changes);
            let keys: Vec<&str> = changes.iter().map(|c| c.key.as_str()).collect();
            log!(
                ctx,
                info,
                log_events::CONFIG_CHANGED,
                provider = provider.as_str(),
                keys = keys.join(",")
            );
            restart_and_report(&core, &ctx, &provider).await
        })
    }

    fn set_enabled(
        &self,
        ctx: &Ctx,
        provider: &ProviderId,
        enabled: bool,
    ) -> BoxFuture<Fallible<ProviderSetupStatus>> {
        let core = Arc::clone(&self.core);
        let ctx = ctx.clone();
        let provider = provider.clone();
        Box::pin(async move {
            require_manager(&ctx)?;
            if core.supervisor.setup_view(&provider).is_none() {
                return Err(unknown(&provider));
            }
            let (ctx_w, prov_w) = (ctx.clone(), provider.clone());
            ctx.blocking(move || Vault::store_enabled(&ctx_w, &prov_w, enabled))
                .await??;
            core.supervisor.set_enabled(&provider, enabled);
            core.fallbacks.clear_all();
            log!(
                ctx,
                info,
                log_events::ENABLED_CHANGED,
                provider = provider.as_str(),
                enabled = enabled
            );
            restart_and_report(&core, &ctx, &provider).await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use timbre_kernel::Secret;

    fn set(key: &str, value: &str) -> ConfigChange {
        ConfigChange {
            key: key.to_owned(),
            value: Some(Secret::new(value.to_owned())),
        }
    }

    fn keys(changes: &[ConfigChange]) -> Vec<(&str, bool)> {
        changes
            .iter()
            .map(|c| (c.key.as_str(), c.value.is_some()))
            .collect()
    }

    #[test]
    fn before_hello_only_removals_are_accepted() {
        assert!(check_changes(None, vec![set("TIMBRE_REGION", "kz")]).is_err());
        let cleared = check_changes(None, vec![set("TIMBRE_REGION", "")]).expect("clear");
        assert_eq!(keys(&cleared), [("TIMBRE_REGION", false)]);
    }

    #[test]
    fn after_hello_only_declared_safe_keys_are_accepted() {
        let declared = ["TIMBRE_REGION".to_owned(), "TIMBRE_TOOL_BIN".to_owned()];
        let ok = check_changes(Some(&declared), vec![set("TIMBRE_REGION", "kz")]).expect("set");
        assert_eq!(keys(&ok), [("TIMBRE_REGION", true)]);
        assert!(check_changes(Some(&declared), vec![set("TIMBRE_OTHER", "x")]).is_err());
        assert!(check_changes(Some(&declared), vec![set("TIMBRE_TOOL_BIN", "x")]).is_err());
    }
}
