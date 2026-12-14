//! `timbre update` and `timbre providers update`.

use crate::check::{CURRENT, modify, now, record, refresh};
use crate::config::Settings;
use crate::failures::UpdatesFailure;
use crate::log_events::{PLUGINS_UPDATED, SERVER_UPDATED};
use std::collections::BTreeMap;
use std::path::PathBuf;
use timbre_edge_config::{Config, serde};
use timbre_edge_release::{
    InstallKind, PluginPin, ReleaseClient, Repo, Source, UpdateCache, Version, binary_name,
    cleanup_stale, fetch_verified, install_plugins, install_server, plan_plugins, plugin_binary,
    refuse_downgrade,
};
use timbre_kernel::failures::KernelFailure;
use timbre_kernel::{BoxFuture, Ctx, Fallible, log};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Install,
    Check,
    Dismiss,
}

fn mode(rest: &[String], allow_dismiss: bool) -> Fallible<Mode> {
    match rest {
        [] => Ok(Mode::Install),
        [flag] if flag == "--check" => Ok(Mode::Check),
        [flag] if flag == "--dismiss" && allow_dismiss => Ok(Mode::Dismiss),
        _ => Err(Box::new(KernelFailure::Usage(if allow_dismiss {
            "usage: timbre update [--check | --dismiss]"
        } else {
            "usage: timbre providers update [--check]"
        }))),
    }
}

/// The latest release of `repo`, recorded in the cache as a check.
fn latest(
    ctx: &Ctx,
    client: &ReleaseClient,
    repo: Repo,
) -> Fallible<(Version, UpdateCache, Settings)> {
    let settings = Settings::load(ctx)?;
    let mut cache = UpdateCache::load(&settings.cache);
    // An explicit command always asks: no `ETag`, no interval.
    let state = cache.repo_mut(repo);
    state.etag = None;
    let found = refresh(ctx, client, state, repo, now())?;
    let version = found.ok_or_else(|| {
        timbre_edge_release::failures::ReleaseFailure::Lookup(format!(
            "no release of {} was found",
            repo.slug()
        ))
        .boxed()
    })?;
    let cache = record(ctx, &settings, &cache, &[repo]);
    Ok((version, cache, settings))
}

pub(crate) fn update(ctx: Ctx, rest: Vec<String>) -> BoxFuture<Fallible> {
    Box::pin(async move {
        let mode = mode(&rest, true)?;
        let current = Version::parse(CURRENT).ok_or_else(|| {
            Box::new(KernelFailure::Usage("this build has no release version")) as Box<_>
        })?;
        let client = ReleaseClient::new(Source::github())?;
        let (latest, cache, settings) = latest(&ctx, &client, Repo::Server)?;
        let url = Repo::Server.release_url(&latest);
        if latest <= current {
            ctx.say(format_args!(
                "timbre {current} is up to date (latest release {latest})."
            ))?;
            return Ok(());
        }
        let kind = InstallKind::detect();
        ctx.say(format_args!(
            "timbre {latest} is available (running {current}): {url}"
        ))?;
        match mode {
            Mode::Check => {
                ctx.say(format_args!("Update with: {}", kind.server_command()))?;
                return Ok(());
            }
            Mode::Dismiss => {
                modify(&ctx, &settings, &cache, |fresh| {
                    fresh.server.dismissed_version = Some(latest.to_string());
                });
                ctx.say(format_args!(
                    "The server will not remind you of {latest} again."
                ))?;
                return Ok(());
            }
            Mode::Install => {}
        }
        if !kind.self_updates() {
            ctx.say(format_args!(
                "This install is managed by {}; it is not replaced from here. Update with: {}",
                kind.as_str(),
                kind.server_command()
            ))?;
            return Ok(());
        }
        let exe = timbre_edge_release::running_exe().map_err(|error| {
            timbre_edge_release::failures::ReleaseFailure::Install(format!(
                "the running executable: {error}"
            ))
            .boxed()
        })?;
        cleanup_stale(&ctx, &exe);
        let entries = fetch_verified(&ctx, &client, Repo::Server, &latest)?;
        let replaced = install_server(&ctx, &entries, &exe)?;
        log!(
            ctx,
            info,
            SERVER_UPDATED,
            from = current.to_string(),
            to = latest.to_string(),
            path = exe.display().to_string(),
        );
        ctx.say(format_args!(
            "Updated {} to {latest}; SHA-256 verified against the release's SHA256SUMS.txt.",
            exe.display()
        ))?;
        if let Some(old) = replaced.old() {
            ctx.say(format_args!(
                "The previous binary is kept as {} until the next start.",
                old.display()
            ))?;
        }
        ctx.say(format_args!("Restart the server to run the new version."))?;
        Ok(())
    })
}

#[derive(Default, serde::Deserialize)]
#[serde(crate = "timbre_edge_config::serde", default)]
struct ProvidersSection {
    plugins: BTreeMap<String, PluginSection>,
}

#[derive(Default, serde::Deserialize)]
#[serde(crate = "timbre_edge_config::serde", default)]
struct PluginSection {
    binary: String,
    sha256: String,
}

/// The configured plugins, with their binary paths resolved as the server
/// resolves them.
pub(crate) struct Configured {
    pub(crate) pins: Vec<PluginPin>,
    /// `(id, reason)` of plugins whose binary path is refused.
    pub(crate) refused: Vec<(String, String)>,
    /// The file that pins them.
    pub(crate) file: Option<PathBuf>,
}

pub(crate) fn configured(ctx: &Ctx) -> Fallible<Configured> {
    let mut found = Configured {
        pins: Vec::new(),
        refused: Vec::new(),
        file: None,
    };
    let Some(config) = ctx.resource::<Config>() else {
        return Ok(found);
    };
    let section: ProvidersSection = config.section("providers")?;
    found.file = config.path().map(PathBuf::from);
    let dir = config.path().and_then(std::path::Path::parent);
    for (id, plugin) in section.plugins {
        if plugin.binary.trim().is_empty() {
            continue;
        }
        match plugin_binary(dir, &plugin.binary) {
            Ok(binary) => found.pins.push(PluginPin {
                id,
                binary,
                sha256: plugin.sha256,
            }),
            Err(reason) => found.refused.push((id, reason)),
        }
    }
    Ok(found)
}

/// `provider-<id>` file names in the release that no configured plugin uses.
fn unconfigured(entries: &[timbre_edge_release::Entry], pins: &[PluginPin]) -> Vec<String> {
    entries
        .iter()
        .filter_map(|entry| {
            let stem = entry.path.strip_suffix(std::env::consts::EXE_SUFFIX)?;
            let id = stem.strip_prefix("provider-")?;
            let used = pins.iter().any(|pin| {
                pin.binary.file_name().and_then(|name| name.to_str()) == Some(entry.path.as_str())
            });
            (!used && !id.is_empty() && !id.contains('/')).then(|| id.to_owned())
        })
        .collect()
}

pub(crate) fn providers_update(ctx: Ctx, rest: Vec<String>) -> BoxFuture<Fallible> {
    Box::pin(async move {
        let mode = mode(&rest, false)?;
        let Configured {
            pins,
            refused,
            file: config_path,
        } = configured(&ctx)?;
        for (id, reason) in &refused {
            ctx.say(format_args!("{id}: {reason}, left as it is"))?;
        }
        if pins.is_empty() {
            ctx.say(format_args!(
                "No plugins are configured under [providers.plugins]."
            ))?;
            return Ok(());
        }
        let client = ReleaseClient::new(Source::github())?;
        let (latest, cache, settings) = latest(&ctx, &client, Repo::Providers)?;
        let tag = latest.tag();
        refuse_downgrade(cache.providers.installed().as_ref(), &latest)?;
        let entries = fetch_verified(&ctx, &client, Repo::Providers, &latest)?;
        let plan = plan_plugins(&entries, &pins);
        for (id, binary, ..) in &plan.changes {
            ctx.say(format_args!(
                "{id}: {} differs from {tag}",
                binary.display()
            ))?;
        }
        for id in &plan.current {
            ctx.say(format_args!("{id}: up to date with {tag}"))?;
        }
        for id in &plan.missing {
            ctx.say(format_args!(
                "{id}: the configured binary is not a file, left as it is"
            ))?;
        }
        for id in &plan.absent {
            ctx.say(format_args!("{id}: not in {tag}, left as it is"))?;
        }
        for id in unconfigured(&entries, &pins) {
            ctx.say(format_args!(
                "{id}: new in {tag}, not installed ({} is not configured)",
                binary_name(&format!("provider-{id}"))
            ))?;
        }
        let installed = |ctx: &Ctx| {
            modify(ctx, &settings, &cache, |fresh| {
                fresh.providers.installed_version = Some(latest.to_string());
            });
        };
        if plan.changes.is_empty() {
            if plan.missing.is_empty() && plan.absent.is_empty() && !plan.current.is_empty() {
                installed(&ctx);
            }
            ctx.say(format_args!(
                "Every plugin that can be updated is up to date."
            ))?;
            return Ok(());
        }
        if mode == Mode::Check {
            ctx.say(format_args!(
                "{} plugin(s) can be updated with: timbre providers update",
                plan.changes.len()
            ))?;
            return Ok(());
        }
        let config_path = config_path.ok_or_else(|| UpdatesFailure::NoConfigFile.boxed())?;
        for (_, binary, ..) in &plan.changes {
            cleanup_stale(&ctx, binary);
        }
        install_plugins(&ctx, &config_path, &plan)?;
        installed(&ctx);
        let updated = plan.changes.len();
        log!(
            ctx,
            info,
            PLUGINS_UPDATED,
            to = latest.to_string(),
            plugins = u64::try_from(updated).unwrap_or(u64::MAX),
            config = config_path.display().to_string(),
        );
        ctx.say(format_args!(
            "Updated {updated} plugin(s) to {tag}, SHA-256 verified, and pinned them in {}.",
            config_path.display()
        ))?;
        ctx.say(format_args!("Restart the server to load them."))?;
        Ok(())
    })
}
