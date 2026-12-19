//! `timbre status [--json]`: crisp one-screen summary of server reachability,
//! version, config, database, library, plugins, and log location.

use crate::failures::TimbreFailure;
use crate::health;
use crate::log_events::USAGE;
use crate::plugin_cli::{PinState, inspect_configured};
use std::path::Path;
use timbre_edge_config::{Config, ServerSection};
use timbre_kernel::{BoxFuture, Ctx, Failure, Fallible, log};

pub(crate) fn run(ctx: Ctx, rest: Vec<String>) -> BoxFuture<Fallible> {
    Box::pin(async move { execute(&ctx, &rest) })
}

fn execute(ctx: &Ctx, rest: &[String]) -> Fallible {
    let mut json = false;
    for arg in rest {
        match arg.as_str() {
            "-h" | "--help" => {
                ctx.say(format_args!("usage: timbre status [--json]"))?;
                ctx.say(format_args!(
                    "  Shows a one-screen summary of server health, version, plugins, and library."
                ))?;
                return Ok(());
            }
            "--json" => json = true,
            other => {
                log!(
                    ctx,
                    error,
                    USAGE,
                    reason =
                        format!("unknown flag `{other}`; usage: timbre status [--json]").as_str()
                );
                return Err(Box::new(TimbreFailure::Usage) as Box<dyn Failure>);
            }
        }
    }

    let cfg = ctx.resource::<Config>();
    let config_path = cfg
        .as_deref()
        .and_then(Config::path)
        .map(|p| p.display().to_string());
    let config_source = cfg.as_deref().map_or("none", Config::source);
    let server_sec: ServerSection = cfg
        .as_deref()
        .and_then(|c| c.section("server").ok())
        .unwrap_or_default();
    let data_dir = Path::new(&server_sec.data_dir);
    let db_path = data_dir.join("timbre.db");
    let db_exists = db_path.is_file();
    let db_bytes = std::fs::metadata(&db_path).map_or(0, |m| m.len());
    let log_path = data_dir.join("logs").join(crate::logging::SERVER_LOG_FILE);

    let probe = health::probe_configured(ctx);
    let (running, listen_url, latency_ms, remote_version) = match &probe {
        Ok(res) => {
            let remote = health::fetch_configured(ctx, "/api/v1/capabilities")
                .ok()
                .and_then(|r| {
                    extract_json_str(&r.body, "server_version")
                        .or_else(|| extract_json_str(&r.body, "serverVersion"))
                });
            (true, Some(res.url.clone()), Some(res.latency_ms), remote)
        }
        Err(_) => (false, None, None, None),
    };

    let plugins = inspect_configured(ctx);
    let enabled_count = plugins.iter().filter(|p| p.enabled).count();
    let verified_count = plugins
        .iter()
        .filter(|p| p.enabled && p.state == PinState::Ok)
        .count();

    let library_roots = read_library_roots(cfg.as_deref());

    if json {
        return print_json(
            ctx,
            running,
            listen_url.as_deref(),
            latency_ms,
            remote_version.as_deref(),
            config_path.as_deref(),
            config_source,
            db_exists,
            &db_path,
            db_bytes,
            library_roots.len(),
            &plugins,
            &log_path,
        );
    }

    print_human(
        ctx,
        running,
        listen_url.as_deref(),
        latency_ms,
        remote_version.as_deref(),
        config_path.as_deref(),
        config_source,
        db_exists,
        &db_path,
        db_bytes,
        library_roots.len(),
        verified_count,
        enabled_count,
        plugins.len(),
        &log_path,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "status snapshot fields rendered as a one-screen summary"
)]
fn print_human(
    ctx: &Ctx,
    running: bool,
    listen_url: Option<&str>,
    latency_ms: Option<u64>,
    remote_version: Option<&str>,
    config_path: Option<&str>,
    config_source: &str,
    db_exists: bool,
    db_path: &Path,
    db_bytes: u64,
    library_roots: usize,
    verified_count: usize,
    enabled_count: usize,
    total_plugins: usize,
    log_path: &Path,
) -> Fallible {
    ctx.say(format_args!("Timbre v{}", env!("CARGO_PKG_VERSION")))?;
    if running {
        let url = listen_url.unwrap_or("");
        let ms = latency_ms.unwrap_or(0);
        let ver = remote_version.unwrap_or(env!("CARGO_PKG_VERSION"));
        ctx.say(format_args!(
            "  Server:   running at {url} ({ms}ms, v{ver})"
        ))?;
    } else {
        ctx.say(format_args!("  Server:   stopped"))?;
    }
    ctx.say(format_args!(
        "  Config:   {} ({config_source})",
        config_path.unwrap_or("none")
    ))?;
    if db_exists {
        ctx.say(format_args!(
            "  Database: {} ({} KiB)",
            db_path.display(),
            db_bytes / 1024
        ))?;
    } else {
        ctx.say(format_args!(
            "  Database: not initialized ({})",
            db_path.display()
        ))?;
    }
    ctx.say(format_args!("  Library:  {library_roots} root(s)"))?;
    ctx.say(format_args!(
        "  Plugins:  {verified_count}/{enabled_count} enabled verified ({total_plugins} total)"
    ))?;
    ctx.say(format_args!("  Logs:     {}", log_path.display()))?;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "status snapshot fields rendered as one JSON object"
)]
fn print_json(
    ctx: &Ctx,
    running: bool,
    listen_url: Option<&str>,
    latency_ms: Option<u64>,
    remote_version: Option<&str>,
    config_path: Option<&str>,
    config_source: &str,
    db_exists: bool,
    db_path: &Path,
    db_bytes: u64,
    library_roots: usize,
    plugins: &[crate::plugin_cli::ConfiguredPlugin],
    log_path: &Path,
) -> Fallible {
    let plugin_items: Vec<String> = plugins
        .iter()
        .map(|p| {
            format!(
                "{{\"id\":{},\"enabled\":{},\"pin\":{}}}",
                json_str(&p.id),
                p.enabled,
                json_str(p.state.as_str())
            )
        })
        .collect();
    ctx.say(format_args!(
        "{{\"version\":{},\"server\":{{\"running\":{running},\"url\":{},\"latency_ms\":{},\"server_version\":{}}},\"config\":{{\"path\":{},\"source\":{}}},\"database\":{{\"exists\":{db_exists},\"path\":{},\"bytes\":{db_bytes}}},\"library\":{{\"roots\":{library_roots}}},\"plugins\":[{}],\"log_path\":{}}}",
        json_str(env!("CARGO_PKG_VERSION")),
        listen_url.map_or_else(|| "null".to_owned(), json_str),
        latency_ms.map_or_else(|| "null".to_owned(), |n| n.to_string()),
        remote_version.map_or_else(|| "null".to_owned(), json_str),
        config_path.map_or_else(|| "null".to_owned(), json_str),
        json_str(config_source),
        json_str(&db_path.display().to_string()),
        plugin_items.join(","),
        json_str(&log_path.display().to_string()),
    ))
}

#[derive(Default, timbre_edge_config::serde::Deserialize)]
#[serde(crate = "timbre_edge_config::serde", default)]
struct LibrarySection {
    roots: Vec<String>,
}

fn read_library_roots(cfg: Option<&Config>) -> Vec<String> {
    cfg.and_then(|c| c.section::<LibrarySection>("library").ok())
        .map_or_default(|s| s.roots)
}

fn extract_json_str(body: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let after_key = body.split_once(&needle)?.1;
    let after_colon = after_key.split_once(':')?.1.trim_start();
    let after_quote = after_colon.strip_prefix('"')?;
    let end = after_quote.find('"')?;
    Some(after_quote.get(..end)?.to_owned())
}

pub(crate) fn json_str(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ =
                    std::fmt::Write::write_fmt(&mut out, format_args!("\\u{:04x}", u32::from(c)));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
