//! `timbre plugin <list|sync|verify|enable|disable>`: discover installed
//! provider plugins, pin/verify their SHA-256 digests in `timbre.toml`, and
//! toggle them without manual TOML or `sha256sum` editing.

use crate::failures::TimbreFailure;
use crate::log_events::USAGE;
use crate::status::json_str;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use timbre_edge_config::{Config, ServerSection, serde};
use timbre_edge_release::{
    discover_plugin_binaries, plugin_binary, set_plugin_enabled_in_toml, sha256_file,
    sync_plugins_in_toml,
};
use timbre_kernel::{BoxFuture, Ctx, Failure, Fallible, log};

#[derive(Default, serde::Deserialize)]
#[serde(crate = "timbre_edge_config::serde", default)]
pub(crate) struct ProvidersFileSection {
    pub(crate) plugins: BTreeMap<String, PluginFileEntry>,
}

#[derive(Clone, Default, serde::Deserialize)]
#[serde(crate = "timbre_edge_config::serde", default)]
pub(crate) struct PluginFileEntry {
    pub(crate) enabled: Option<bool>,
    pub(crate) binary: String,
    pub(crate) sha256: String,
}

impl PluginFileEntry {
    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
}

/// Configured plugin snapshot inspected by `plugin`, `doctor`, and `status`.
pub(crate) struct ConfiguredPlugin {
    pub(crate) id: String,
    pub(crate) enabled: bool,
    pub(crate) binary: PathBuf,
    pub(crate) pinned_sha256: String,
    pub(crate) state: PinState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PinState {
    Ok,
    MissingBinary,
    Mismatch { actual: String },
    Error(String),
}

impl PinState {
    pub(crate) const fn as_str(&self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::MissingBinary => "missing",
            Self::Mismatch { .. } => "mismatch",
            Self::Error(_) => "error",
        }
    }
}

pub(crate) fn run(ctx: Ctx, rest: Vec<String>) -> BoxFuture<Fallible> {
    Box::pin(async move { execute(&ctx, &rest) })
}

fn execute(ctx: &Ctx, rest: &[String]) -> Fallible {
    let Some((verb, tail)) = rest.split_first() else {
        return print_help(ctx);
    };
    if matches!(verb.as_str(), "-h" | "--help" | "help") {
        return print_help(ctx);
    }
    if tail.iter().any(|arg| arg == "-h" || arg == "--help") {
        return print_sub_help(ctx, verb);
    }
    match verb.as_str() {
        "list" => cmd_list(ctx, tail),
        "sync" => cmd_sync(ctx, tail),
        "verify" => cmd_verify(ctx, tail),
        "enable" => cmd_toggle(ctx, tail, true),
        "disable" => cmd_toggle(ctx, tail, false),
        other => usage(
            ctx,
            &format!("unknown plugin command `{other}`; try list, sync, verify, enable or disable"),
        ),
    }
}

fn print_help(ctx: &Ctx) -> Fallible {
    ctx.say(format_args!(
        "usage: timbre plugin <list|sync|verify|enable|disable> [args]"
    ))?;
    ctx.say(format_args!(
        "  list [--json]                list configured and discovered plugins"
    ))?;
    ctx.say(format_args!(
        "  sync [--dir <path>] [--dry-run]  discover binaries and pin SHA-256 in timbre.toml"
    ))?;
    ctx.say(format_args!(
        "  verify                       verify every configured plugin binary SHA-256"
    ))?;
    ctx.say(format_args!(
        "  enable <id>                  enable a configured plugin in timbre.toml"
    ))?;
    ctx.say(format_args!(
        "  disable <id>                 disable a configured plugin in timbre.toml"
    ))?;
    Ok(())
}

fn print_sub_help(ctx: &Ctx, verb: &str) -> Fallible {
    match verb {
        "list" => ctx.say(format_args!("usage: timbre plugin list [--json]")),
        "sync" => ctx.say(format_args!(
            "usage: timbre plugin sync [--dir <path>] [--dry-run]"
        )),
        "verify" => ctx.say(format_args!("usage: timbre plugin verify")),
        "enable" => ctx.say(format_args!("usage: timbre plugin enable <id>")),
        "disable" => ctx.say(format_args!("usage: timbre plugin disable <id>")),
        _ => print_help(ctx),
    }
}

pub(crate) fn inspect_configured(ctx: &Ctx) -> Vec<ConfiguredPlugin> {
    let Some(cfg) = ctx.resource::<Config>() else {
        return Vec::new();
    };
    let section: ProvidersFileSection = cfg.section("providers").unwrap_or_default();
    let cfg_dir = cfg.path().and_then(Path::parent);
    let mut out = Vec::new();
    for (id, entry) in section.plugins {
        let resolved =
            plugin_binary(cfg_dir, &entry.binary).unwrap_or_else(|_| PathBuf::from(&entry.binary));
        let state = if resolved.is_file() {
            match sha256_file(&resolved) {
                Ok(actual) if actual.eq_ignore_ascii_case(entry.sha256.trim()) => PinState::Ok,
                Ok(actual) => PinState::Mismatch { actual },
                Err(err) => PinState::Error(err.public_message().to_owned()),
            }
        } else {
            PinState::MissingBinary
        };
        out.push(ConfiguredPlugin {
            id,
            enabled: entry.is_enabled(),
            binary: resolved,
            pinned_sha256: entry.sha256,
            state,
        });
    }
    out
}

pub(crate) fn default_plugin_dirs(ctx: &Ctx, extra_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push_unique = |path: PathBuf| {
        if !path.as_os_str().is_empty() && !dirs.contains(&path) {
            dirs.push(path);
        }
    };
    if let Some(dir) = extra_dir {
        push_unique(dir.to_path_buf());
    }
    for plugin in inspect_configured(ctx) {
        if let Some(parent) = plugin.binary.parent() {
            push_unique(parent.to_path_buf());
        }
    }
    if let Some(cfg) = ctx.resource::<Config>() {
        if let Ok(server) = cfg.section::<ServerSection>("server") {
            push_unique(PathBuf::from(&server.data_dir).join("plugins"));
            push_unique(PathBuf::from(&server.data_dir).join("providers"));
        }
        if let Some(parent) = cfg.path().and_then(Path::parent) {
            push_unique(parent.join("plugins"));
            push_unique(parent.join("providers"));
        }
    }
    push_unique(timbre_edge_config::default_data_dir().join("plugins"));
    push_unique(timbre_edge_config::default_data_dir().join("providers"));
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        push_unique(exe_dir.join("providers"));
        push_unique(exe_dir.to_path_buf());
    }
    dirs
}

fn cmd_list(ctx: &Ctx, args: &[String]) -> Fallible {
    let mut json = false;
    for arg in args {
        match arg.as_str() {
            "--json" => json = true,
            other => {
                return usage(
                    ctx,
                    &format!("unknown argument `{other}` for `plugin list`"),
                );
            }
        }
    }
    let configured = inspect_configured(ctx);
    let dirs = default_plugin_dirs(ctx, None);
    let discovered = discover_plugin_binaries(&dirs);
    let unconfigured: Vec<(String, PathBuf)> = discovered
        .into_iter()
        .filter(|(id, _)| !configured.iter().any(|c| c.id == *id))
        .collect();

    if json {
        let mut items = Vec::new();
        for p in &configured {
            items.push(format!(
                "{{\"id\":{},\"configured\":true,\"enabled\":{},\"status\":{},\"binary\":{}}}",
                json_str(&p.id),
                p.enabled,
                json_str(p.state.as_str()),
                json_str(&p.binary.display().to_string()),
            ));
        }
        for (id, path) in &unconfigured {
            items.push(format!(
                "{{\"id\":{},\"configured\":false,\"enabled\":false,\"status\":\"unconfigured\",\"binary\":{}}}",
                json_str(id),
                json_str(&path.display().to_string()),
            ));
        }
        ctx.say(format_args!("{{\"plugins\":[{}]}}", items.join(",")))?;
        return Ok(());
    }

    if configured.is_empty() && unconfigured.is_empty() {
        ctx.say(format_args!(
            "No provider plugins configured or found in plugin directories."
        ))?;
        return Ok(());
    }
    for p in &configured {
        let mode = if p.enabled { "enabled" } else { "disabled" };
        ctx.say(format_args!(
            "  {:12} {:8} {:10} {}",
            p.id,
            mode,
            p.state.as_str(),
            p.binary.display()
        ))?;
    }
    for (id, path) in &unconfigured {
        ctx.say(format_args!(
            "  {:12} {:8} {:10} {}  (run `timbre plugin sync`)",
            id,
            "new",
            "unpinned",
            path.display()
        ))?;
    }
    Ok(())
}

fn cmd_sync(ctx: &Ctx, args: &[String]) -> Fallible {
    let mut custom_dir: Option<PathBuf> = None;
    let mut dry_run = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--dry-run" => dry_run = true,
            "--dir" => {
                let Some(val) = iter.next() else {
                    return usage(ctx, "`--dir` requires a directory path");
                };
                custom_dir = Some(PathBuf::from(val));
            }
            other => {
                return usage(
                    ctx,
                    &format!("unknown argument `{other}` for `plugin sync`"),
                );
            }
        }
    }
    let Some(config_path) = ctx
        .resource::<Config>()
        .and_then(|c| c.path().map(Path::to_path_buf))
    else {
        ctx.say(format_args!(
            "No config file found; run `timbre init` first or pass `--config <path>`."
        ))?;
        return Err(Box::new(TimbreFailure::Reported));
    };
    let dirs = default_plugin_dirs(ctx, custom_dir.as_deref());
    let discovered = discover_plugin_binaries(&dirs);
    if discovered.is_empty() {
        ctx.say(format_args!(
            "No provider-* plugin binaries found (searched: {}).",
            dirs.iter()
                .map(|d| d.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        ))?;
        return Ok(());
    }
    let summary = sync_plugins_in_toml(&config_path, &discovered, dry_run)?;
    let prefix = if dry_run { "[dry-run] " } else { "" };
    for id in &summary.added {
        ctx.say(format_args!("{prefix}added    {id}"))?;
    }
    for id in &summary.updated {
        ctx.say(format_args!("{prefix}updated  {id}"))?;
    }
    for id in &summary.unchanged {
        ctx.say(format_args!("{prefix}ok       {id} (pin unchanged)"))?;
    }
    ctx.say(format_args!(
        "{prefix}Synced {} plugin(s) in {} ({} added, {} updated, {} unchanged).",
        discovered.len(),
        config_path.display(),
        summary.added.len(),
        summary.updated.len(),
        summary.unchanged.len(),
    ))?;
    Ok(())
}

fn cmd_verify(ctx: &Ctx, args: &[String]) -> Fallible {
    if let Some(arg) = args.first() {
        return usage(
            ctx,
            &format!("`plugin verify` takes no argument, not `{arg}`"),
        );
    }
    let configured = inspect_configured(ctx);
    if configured.is_empty() {
        ctx.say(format_args!("No provider plugins configured."))?;
        return Ok(());
    }
    let mut failures = 0_usize;
    for p in &configured {
        match &p.state {
            PinState::Ok => {
                ctx.say(format_args!("ok       {:12} {}", p.id, p.binary.display()))?;
            }
            PinState::MissingBinary => {
                failures += 1;
                ctx.say(format_args!(
                    "fail     {:12} binary not found at {}",
                    p.id,
                    p.binary.display()
                ))?;
            }
            PinState::Mismatch { actual } => {
                failures += 1;
                ctx.say(format_args!(
                    "fail     {:12} sha256 mismatch (expected={}, actual={})",
                    p.id, p.pinned_sha256, actual
                ))?;
            }
            PinState::Error(msg) => {
                failures += 1;
                ctx.say(format_args!("fail     {:12} {msg}", p.id))?;
            }
        }
    }
    if failures > 0 {
        ctx.say(format_args!(
            "fix: run `timbre plugin sync` to refresh SHA-256 pins in timbre.toml."
        ))?;
        return Err(Box::new(TimbreFailure::Reported));
    }
    Ok(())
}

fn cmd_toggle(ctx: &Ctx, args: &[String], enabled: bool) -> Fallible {
    let verb = if enabled { "enable" } else { "disable" };
    let [id] = args else {
        return usage(ctx, &format!("usage: timbre plugin {verb} <id>"));
    };
    let Some(config_path) = ctx
        .resource::<Config>()
        .and_then(|c| c.path().map(Path::to_path_buf))
    else {
        ctx.say(format_args!(
            "No config file found; run `timbre init` first or pass `--config <path>`."
        ))?;
        return Err(Box::new(TimbreFailure::Reported));
    };
    if !set_plugin_enabled_in_toml(&config_path, id, enabled)? {
        ctx.say(format_args!(
            "Plugin `{id}` is not configured in {}; run `timbre plugin list`.",
            config_path.display()
        ))?;
        return Err(Box::new(TimbreFailure::Reported));
    }
    let state = if enabled { "enabled" } else { "disabled" };
    ctx.say(format_args!(
        "Plugin `{id}` {state} in {}. Restart the server to apply.",
        config_path.display()
    ))?;
    Ok(())
}

fn usage(ctx: &Ctx, reason: &str) -> Fallible {
    log!(ctx, error, USAGE, reason = reason);
    Err(Box::new(TimbreFailure::Usage) as Box<dyn Failure>)
}
