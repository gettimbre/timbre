//! `timbre doctor [--json]`: diagnostic check of config, data/log directories,
//! SQLite integrity, TLS certs, plugins & SHA-256 pins, optional external
//! tools, and server reachability with concrete `fix:` hints.

use crate::ConfigDiagnosticError;
use crate::failures::TimbreFailure;
use crate::health;
use crate::log_events::USAGE;
use crate::plugin_cli::{PinState, default_plugin_dirs, inspect_configured};
use crate::status::json_str;
use std::path::Path;
use timbre_edge_config::{Config, ServerSection};
use timbre_edge_release::discover_plugin_binaries;
use timbre_edge_sqlite::Database;
use timbre_edge_tls::TlsConfig;
use timbre_kernel::{BoxFuture, Ctx, Failure, Fallible, log};

/// Severity of one diagnostic check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Severity {
    Ok,
    Warn,
    Fail,
}

impl Severity {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }
}

/// One diagnostic check result.
#[derive(Clone, Debug)]
pub(crate) struct CheckItem {
    pub(crate) id: &'static str,
    pub(crate) status: Severity,
    pub(crate) summary: String,
    pub(crate) fix: Option<String>,
}

fn item(
    id: &'static str,
    status: Severity,
    summary: impl Into<String>,
    fix: Option<&str>,
) -> CheckItem {
    CheckItem {
        id,
        status,
        summary: summary.into(),
        fix: fix.map(str::to_owned),
    }
}

pub(crate) fn run(ctx: Ctx, rest: Vec<String>) -> BoxFuture<Fallible> {
    Box::pin(async move { execute(&ctx, &rest) })
}

fn execute(ctx: &Ctx, rest: &[String]) -> Fallible {
    let mut json = false;
    for arg in rest {
        match arg.as_str() {
            "-h" | "--help" => {
                ctx.say(format_args!("usage: timbre doctor [--json]"))?;
                ctx.say(format_args!(
                    "  Checks config, directories, database, TLS, plugins, tools, and server health."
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
                        format!("unknown flag `{other}`; usage: timbre doctor [--json]").as_str()
                );
                return Err(Box::new(TimbreFailure::Usage) as Box<dyn Failure>);
            }
        }
    }

    let checks = collect_checks(ctx);
    let failed = checks.iter().any(|c| c.status == Severity::Fail);
    if json {
        ctx.say(format_args!("{}", render_json(&checks)))?;
    } else {
        ctx.say(format_args!(
            "Timbre Doctor (v{})",
            env!("CARGO_PKG_VERSION")
        ))?;
        for c in &checks {
            let tag = match c.status {
                Severity::Ok => "[ok]  ",
                Severity::Warn => "[warn]",
                Severity::Fail => "[fail]",
            };
            ctx.say(format_args!("  {tag} {:10} {}", c.id, c.summary))?;
            if let Some(fix) = &c.fix {
                ctx.say(format_args!("         fix: {fix}"))?;
            }
        }
    }
    if failed {
        Err(Box::new(TimbreFailure::Reported))
    } else {
        Ok(())
    }
}

/// Collect all doctor checks (also reused by `timbre bugreport`).
pub(crate) fn collect_checks(ctx: &Ctx) -> Vec<CheckItem> {
    let cfg = ctx.resource::<Config>();
    let server_sec: ServerSection = cfg
        .as_ref()
        .and_then(|c| c.section("server").ok())
        .unwrap_or_default();
    let data_dir = Path::new(&server_sec.data_dir);
    vec![
        check_config(ctx, cfg.as_deref()),
        check_data_dir(data_dir),
        check_database(data_dir),
        check_logs_dir(data_dir),
        check_tls(ctx, data_dir),
        check_plugins(ctx),
        check_tools(),
        check_server(ctx),
    ]
}

pub(crate) fn render_json(checks: &[CheckItem]) -> String {
    let ok = !checks.iter().any(|c| c.status == Severity::Fail);
    let items: Vec<String> = checks
        .iter()
        .map(|c| {
            let fix_json = c.fix.as_deref().map_or_else(|| "null".to_owned(), json_str);
            format!(
                "{{\"id\":{},\"status\":{},\"summary\":{},\"fix\":{fix_json}}}",
                json_str(c.id),
                json_str(c.status.as_str()),
                json_str(&c.summary),
            )
        })
        .collect();
    format!(
        "{{\"ok\":{ok},\"version\":{},\"checks\":[{}]}}",
        json_str(env!("CARGO_PKG_VERSION")),
        items.join(",")
    )
}

fn check_config(ctx: &Ctx, cfg: Option<&Config>) -> CheckItem {
    if let Some(err) = ctx.resource::<ConfigDiagnosticError>() {
        return item(
            "config",
            Severity::Fail,
            err.0.clone(),
            Some("fix the syntax or invalid section in timbre.toml and re-run `timbre doctor`"),
        );
    }
    if let Some(c) = cfg
        && let Some(path) = c.path()
    {
        if c.is_world_writable() {
            let fix = format!("chmod 600 {}", path.display());
            return item(
                "config",
                Severity::Warn,
                format!("{} (source={}, world-writable)", path.display(), c.source()),
                Some(&fix),
            );
        }
        return item(
            "config",
            Severity::Ok,
            format!("{} (source={})", path.display(), c.source()),
            None,
        );
    }
    item(
        "config",
        Severity::Warn,
        "no timbre.toml found (using defaults)",
        Some("run `timbre init` to create a starter config"),
    )
}

fn check_data_dir(data_dir: &Path) -> CheckItem {
    if !data_dir.exists() {
        return item(
            "data_dir",
            Severity::Warn,
            format!("{} does not exist yet", data_dir.display()),
            Some("run `timbre init` or `timbre serve`"),
        );
    }
    if !data_dir.is_dir() {
        return item(
            "data_dir",
            Severity::Fail,
            format!("{} is not a directory", data_dir.display()),
            Some("point [server].data_dir to a writable directory"),
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Ok(meta) = std::fs::metadata(data_dir) {
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                let fix = format!("chmod 700 {}", data_dir.display());
                return item(
                    "data_dir",
                    Severity::Warn,
                    format!(
                        "{} is accessible to other users (mode {:04o})",
                        data_dir.display(),
                        mode
                    ),
                    Some(&fix),
                );
            }
        }
    }
    item(
        "data_dir",
        Severity::Ok,
        data_dir.display().to_string(),
        None,
    )
}

fn check_database(data_dir: &Path) -> CheckItem {
    let db_path = data_dir.join("timbre.db");
    if !db_path.is_file() {
        return item(
            "database",
            Severity::Warn,
            format!("not initialized yet ({})", db_path.display()),
            Some("run `timbre serve` or `timbre init --admin <user>`"),
        );
    }
    match Database::open(&db_path).and_then(|db| db.check()) {
        Ok(()) => item(
            "database",
            Severity::Ok,
            format!("integrity ok ({})", db_path.display()),
            None,
        ),
        Err(err) => item(
            "database",
            Severity::Fail,
            format!("integrity failed: {}", err.public_message()),
            Some("restore from a backup or run `timbre db check`"),
        ),
    }
}

fn check_logs_dir(data_dir: &Path) -> CheckItem {
    let server_log = data_dir.join("logs").join(crate::logging::SERVER_LOG_FILE);
    let summary = if server_log.is_file() {
        let size = std::fs::metadata(&server_log).map_or(0, |m| m.len());
        format!("{} ({size} bytes)", server_log.display())
    } else {
        format!("will write to {}", server_log.display())
    };
    item("logs", Severity::Ok, summary, None)
}

fn check_tls(ctx: &Ctx, data_dir: &Path) -> CheckItem {
    let Some(tls) = ctx.resource::<TlsConfig>() else {
        return item("tls", Severity::Warn, "TLS configuration unavailable", None);
    };
    if !tls.enabled {
        return item("tls", Severity::Ok, "disabled (plain HTTP)", None);
    }
    let cert_path = tls.cert_file.as_deref().map_or_else(
        || data_dir.join("tls/self-signed-cert.pem"),
        Path::to_path_buf,
    );
    let msg = if cert_path.is_file() {
        format!("enabled (cert: {})", cert_path.display())
    } else {
        "enabled (certificate will be generated on first start)".to_owned()
    };
    item("tls", Severity::Ok, msg, None)
}

fn check_plugins(ctx: &Ctx) -> CheckItem {
    let configured = inspect_configured(ctx);
    let dirs = default_plugin_dirs(ctx, None);
    let unpinned: Vec<String> = discover_plugin_binaries(&dirs)
        .into_iter()
        .filter(|(id, _)| !configured.iter().any(|c| c.id == *id))
        .map(|(id, _)| id)
        .collect();
    let bad: Vec<String> = configured
        .iter()
        .filter(|p| p.enabled)
        .filter_map(|p| match &p.state {
            PinState::Ok => None,
            PinState::MissingBinary => Some(format!("{}: missing binary", p.id)),
            PinState::Mismatch { .. } => Some(format!("{}: sha256 mismatch", p.id)),
            PinState::Error(e) => Some(format!("{}: {e}", p.id)),
        })
        .collect();
    if !bad.is_empty() {
        return item(
            "plugins",
            Severity::Fail,
            bad.join("; "),
            Some(
                "reinstall the plugin or run `timbre plugin sync` to refresh binary paths and SHA-256 pins",
            ),
        );
    }
    if !unpinned.is_empty() {
        let msg = format!(
            "{} configured, {} unpinned on disk ({})",
            configured.len(),
            unpinned.len(),
            unpinned.join(", ")
        );
        return item(
            "plugins",
            Severity::Warn,
            msg,
            Some("run `timbre plugin sync` to register and pin discovered plugins"),
        );
    }
    item(
        "plugins",
        Severity::Ok,
        format!("{} plugin(s) configured and verified", configured.len()),
        None,
    )
}

fn check_tools() -> CheckItem {
    let (ytdlp, ffmpeg) = (find_on_path("yt-dlp"), find_on_path("ffmpeg"));
    if ytdlp {
        let msg = if ffmpeg {
            "yt-dlp and ffmpeg found on PATH"
        } else {
            "yt-dlp found on PATH (ffmpeg not needed; Timbre decodes natively)"
        };
        return item("tools", Severity::Ok, msg, None);
    }
    item(
        "tools",
        Severity::Warn,
        format!(
            "yt-dlp not found on PATH (ffmpeg: {}); optional for YouTube Music",
            if ffmpeg { "found" } else { "not found" }
        ),
        Some("install yt-dlp if you use the YouTube Music provider"),
    )
}

fn find_on_path(binary: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    let candidate = if cfg!(windows) {
        format!("{binary}.exe")
    } else {
        binary.to_owned()
    };
    std::env::split_paths(&path_var).any(|dir| dir.join(&candidate).is_file())
}

fn check_server(ctx: &Ctx) -> CheckItem {
    match health::probe_configured(ctx) {
        Ok(res) => item(
            "server",
            Severity::Ok,
            format!("reachable at {} ({}ms)", res.url, res.latency_ms),
            None,
        ),
        Err(reason) => item(
            "server",
            Severity::Warn,
            format!("not listening ({reason})"),
            Some("start the server with `timbre serve`"),
        ),
    }
}
