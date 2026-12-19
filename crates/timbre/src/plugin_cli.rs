//! `timbre plugin <list|sync|verify|enable|disable>`: discover installed
//! provider plugins, pin/verify their SHA-256 digests in `timbre.toml`, and
//! toggle them without manual TOML or `sha256sum` editing.

use crate::failures::TimbreFailure;
use crate::log_events::USAGE;
pub(crate) use crate::plugin_inspect::{ConfiguredPlugin, PinState, inspect_configured};
use crate::status::json_str;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use timbre_edge_config::{Config, ServerSection};
use timbre_edge_release::{
    discover_plugin_binaries, discover_plugin_binaries_detailed, render_synced_plugins_toml,
    set_plugin_enabled_in_toml, write_atomic,
};
use timbre_kernel::{BoxFuture, Ctx, Failure, Fallible, LogFilter, Logger, ThreadRuntime, log};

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
    for line in [
        "usage: timbre plugin <list|sync|verify|enable|disable> [args]",
        "  list [--json]                     list configured and discovered plugins",
        "  sync [--dir <path>] [--dry-run]   discover binaries and pin SHA-256 in timbre.toml",
        "  verify                            verify every configured plugin binary SHA-256",
        "  enable <id>                       enable a configured plugin in timbre.toml",
        "  disable <id>                      disable a configured plugin in timbre.toml",
    ] {
        ctx.say(format_args!("{line}"))?;
    }
    Ok(())
}

fn print_sub_help(ctx: &Ctx, verb: &str) -> Fallible {
    let line = match verb {
        "list" => "usage: timbre plugin list [--json]",
        "sync" => "usage: timbre plugin sync [--dir <path>] [--dry-run]",
        "verify" => "usage: timbre plugin verify",
        "enable" => "usage: timbre plugin enable <id>",
        "disable" => "usage: timbre plugin disable <id>",
        _ => return print_help(ctx),
    };
    ctx.say(format_args!("{line}"))
}

pub(crate) fn default_plugin_dirs(ctx: &Ctx, extra_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !dirs.contains(&p) {
            dirs.push(p);
        }
    };
    if let Some(dir) = extra_dir {
        push(std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()));
    }
    for p in inspect_configured(ctx) {
        if let Some(parent) = p.binary.parent() {
            push(parent.to_path_buf());
        }
    }
    if let Some(cfg) = ctx.resource::<Config>() {
        if let Ok(server) = cfg.section::<ServerSection>("server") {
            let d = PathBuf::from(&server.data_dir);
            push(d.join("plugins"));
            push(d.join("providers"));
        }
        if let Some(parent) = cfg.path().and_then(Path::parent) {
            push(parent.join("plugins"));
            push(parent.join("providers"));
        }
    }
    let def = timbre_edge_config::default_data_dir();
    push(def.join("plugins"));
    push(def.join("providers"));
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
    {
        push(exe_dir.join("providers"));
        push(exe_dir.to_path_buf());
    }
    dirs
}

fn cmd_list(ctx: &Ctx, args: &[String]) -> Fallible {
    let json = match args {
        [] => false,
        [flag] if flag == "--json" => true,
        [other, ..] => {
            return usage(
                ctx,
                &format!("unknown argument `{other}` for `plugin list`"),
            );
        }
    };
    let configured = inspect_configured(ctx);
    let unconfigured: Vec<(String, PathBuf)> =
        discover_plugin_binaries(&default_plugin_dirs(ctx, None))
            .into_iter()
            .filter(|(id, _)| !configured.iter().any(|c| c.id == *id))
            .collect();
    if json {
        let mut items: Vec<String> = configured
            .iter()
            .map(|p| {
                format!(
                    "{{\"id\":{},\"configured\":true,\"enabled\":{},\"status\":{},\"binary\":{}}}",
                    json_str(&p.id),
                    p.enabled,
                    json_str(p.state.as_str()),
                    json_str(&p.binary.display().to_string()),
                )
            })
            .collect();
        items.extend(unconfigured.iter().map(|(id, path)| {
            format!(
                "{{\"id\":{},\"configured\":false,\"enabled\":false,\"status\":\"unconfigured\",\"binary\":{}}}",
                json_str(id),
                json_str(&path.display().to_string()),
            )
        }));
        return ctx.say(format_args!("{{\"plugins\":[{}]}}", items.join(",")));
    }
    if configured.is_empty() && unconfigured.is_empty() {
        return ctx.say(format_args!(
            "No provider plugins configured or found in plugin directories."
        ));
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

fn require_config_path(ctx: &Ctx) -> Fallible<PathBuf> {
    if let Some(p) = ctx
        .resource::<Config>()
        .and_then(|c| c.path().map(Path::to_path_buf))
    {
        return Ok(p);
    }
    ctx.say(format_args!(
        "No config file found; run `timbre init` first or pass `--config <path>`."
    ))?;
    Err(Box::new(TimbreFailure::Reported))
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
    let config_path = require_config_path(ctx)?;
    let dirs = default_plugin_dirs(ctx, custom_dir.as_deref());
    let report = discover_plugin_binaries_detailed(&dirs);
    for (name, _) in &report.skipped {
        ctx.say(format_args!(
            "skipped  {name} (invalid or backup plugin filename)"
        ))?;
    }
    if report.found.is_empty() {
        let searched = dirs
            .iter()
            .map(|d| d.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return ctx.say(format_args!(
            "No valid provider-* plugin binaries found (searched: {searched})."
        ));
    }
    let current = std::fs::read_to_string(&config_path).map_err(|err| {
        Box::new(TimbreFailure::DataDir {
            reason: format!("{}: {err}", config_path.display()),
        }) as Box<dyn Failure>
    })?;
    let (rendered, summary) = render_synced_plugins_toml(&current, &report.found)?;
    validate_synced_config(&config_path, &rendered)?;
    if !dry_run && (!summary.added.is_empty() || !summary.updated.is_empty()) {
        write_atomic(&config_path, rendered.as_bytes())?;
    }
    let prefix = if dry_run { "[dry-run] " } else { "" };
    for (tag, ids) in [
        ("added   ", &summary.added),
        ("updated ", &summary.updated),
        ("ok      ", &summary.unchanged),
    ] {
        for id in ids {
            ctx.say(format_args!("{prefix}{tag} {id}"))?;
        }
    }
    ctx.say(format_args!(
        "{prefix}Synced {} plugin(s) in {} ({} added, {} updated, {} unchanged).",
        report.found.len(),
        config_path.display(),
        summary.added.len(),
        summary.updated.len(),
        summary.unchanged.len(),
    ))
}

fn validate_synced_config(config_path: &Path, rendered: &str) -> Fallible {
    let candidate = Config::parse_str_without_env(&config_path.display().to_string(), rendered)?;
    let mut registry = crate::modules::registry()?;
    crate::commands::register(&mut registry)?;
    let resources = crate::runtime_resources(candidate)?;
    let kernel = registry.finish_with_resources(
        Logger::stdout(LogFilter::parse("error").unwrap_or_default()),
        Arc::new(ThreadRuntime::new()),
        resources,
    );
    kernel.check_config()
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
        return ctx.say(format_args!("No provider plugins configured."));
    }
    let mut failures = 0_usize;
    for p in &configured {
        let line = match &p.state {
            PinState::Ok => format!("ok       {:12} {}", p.id, p.binary.display()),
            PinState::MissingBinary => {
                failures += 1;
                format!(
                    "fail     {:12} binary not found at {}",
                    p.id,
                    p.binary.display()
                )
            }
            PinState::Mismatch { actual } => {
                failures += 1;
                format!(
                    "fail     {:12} sha256 mismatch (expected={}, actual={actual})",
                    p.id, p.pinned_sha256
                )
            }
            PinState::Error(msg) => {
                failures += 1;
                format!("fail     {:12} {msg}", p.id)
            }
        };
        ctx.say(format_args!("{line}"))?;
    }
    if failures > 0 {
        ctx.say(format_args!(
            "fix: reinstall the plugin or run `timbre plugin sync` to refresh SHA-256 pins in timbre.toml."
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
    let config_path = require_config_path(ctx)?;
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
    ))
}

fn usage(ctx: &Ctx, reason: &str) -> Fallible {
    log!(ctx, error, USAGE, reason = reason);
    Err(Box::new(TimbreFailure::Usage) as Box<dyn Failure>)
}
