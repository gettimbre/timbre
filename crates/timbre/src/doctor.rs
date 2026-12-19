//! `timbre doctor [--json]`: zero-guesswork diagnostic check of config,
//! data/log directories, SQLite integrity, TLS certs, plugins & SHA-256 pins,
//! optional external tools, and server reachability with concrete `fix:` hints.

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
        for item in &checks {
            let tag = match item.status {
                Severity::Ok => "[ok]  ",
                Severity::Warn => "[warn]",
                Severity::Fail => "[fail]",
            };
            ctx.say(format_args!("  {tag} {:10} {}", item.id, item.summary))?;
            if let Some(fix) = &item.fix {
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
    let mut checks = Vec::with_capacity(8);
    let cfg = ctx.resource::<Config>();
    let server_sec: ServerSection = cfg
        .as_ref()
        .and_then(|c| c.section("server").ok())
        .unwrap_or_default();
    let data_dir = Path::new(&server_sec.data_dir);

    checks.push(check_config(cfg.as_deref()));
    checks.push(check_data_dir(data_dir));
    checks.push(check_database(data_dir));
    checks.push(check_logs_dir(data_dir));
    checks.push(check_tls(ctx, data_dir));
    checks.push(check_plugins(ctx));
    checks.push(check_tools());
    checks.push(check_server(ctx));
    checks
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

fn check_config(cfg: Option<&Config>) -> CheckItem {
    if let Some(c) = cfg
        && let Some(path) = c.path()
    {
        if c.is_world_writable() {
            return CheckItem {
                id: "config",
                status: Severity::Warn,
                summary: format!("{} (source={}, world-writable)", path.display(), c.source()),
                fix: Some(format!("chmod 600 {}", path.display())),
            };
        }
        return CheckItem {
            id: "config",
            status: Severity::Ok,
            summary: format!("{} (source={})", path.display(), c.source()),
            fix: None,
        };
    }
    CheckItem {
        id: "config",
        status: Severity::Warn,
        summary: "no timbre.toml found (using defaults)".to_owned(),
        fix: Some("run `timbre init` to create a starter config".to_owned()),
    }
}

fn check_data_dir(data_dir: &Path) -> CheckItem {
    if !data_dir.exists() {
        return CheckItem {
            id: "data_dir",
            status: Severity::Warn,
            summary: format!("{} does not exist yet", data_dir.display()),
            fix: Some("run `timbre init` or `timbre serve`".to_owned()),
        };
    }
    if !data_dir.is_dir() {
        return CheckItem {
            id: "data_dir",
            status: Severity::Fail,
            summary: format!("{} is not a directory", data_dir.display()),
            fix: Some("point [server].data_dir to a writable directory".to_owned()),
        };
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if let Ok(meta) = std::fs::metadata(data_dir) {
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                return CheckItem {
                    id: "data_dir",
                    status: Severity::Warn,
                    summary: format!(
                        "{} is accessible to other users (mode {:04o})",
                        data_dir.display(),
                        mode
                    ),
                    fix: Some(format!("chmod 700 {}", data_dir.display())),
                };
            }
        }
    }
    CheckItem {
        id: "data_dir",
        status: Severity::Ok,
        summary: data_dir.display().to_string(),
        fix: None,
    }
}

fn check_database(data_dir: &Path) -> CheckItem {
    let db_path = data_dir.join("timbre.db");
    if !db_path.is_file() {
        return CheckItem {
            id: "database",
            status: Severity::Warn,
            summary: format!("not initialized yet ({})", db_path.display()),
            fix: Some("run `timbre serve` or `timbre init --admin <user>`".to_owned()),
        };
    }
    match Database::open(&db_path).and_then(|db| db.check()) {
        Ok(()) => CheckItem {
            id: "database",
            status: Severity::Ok,
            summary: format!("integrity ok ({})", db_path.display()),
            fix: None,
        },
        Err(err) => CheckItem {
            id: "database",
            status: Severity::Fail,
            summary: format!("integrity failed: {}", err.public_message()),
            fix: Some("restore from a backup or run `timbre db check`".to_owned()),
        },
    }
}

fn check_logs_dir(data_dir: &Path) -> CheckItem {
    let logs = data_dir.join("logs");
    let server_log = logs.join(crate::logging::SERVER_LOG_FILE);
    if server_log.is_file() {
        let size = std::fs::metadata(&server_log).map_or(0, |m| m.len());
        return CheckItem {
            id: "logs",
            status: Severity::Ok,
            summary: format!("{} ({size} bytes)", server_log.display()),
            fix: None,
        };
    }
    CheckItem {
        id: "logs",
        status: Severity::Ok,
        summary: format!("will write to {}", server_log.display()),
        fix: None,
    }
}

fn check_tls(ctx: &Ctx, data_dir: &Path) -> CheckItem {
    let Some(tls) = ctx.resource::<TlsConfig>() else {
        return CheckItem {
            id: "tls",
            status: Severity::Warn,
            summary: "TLS configuration unavailable".to_owned(),
            fix: None,
        };
    };
    if !tls.enabled {
        return CheckItem {
            id: "tls",
            status: Severity::Ok,
            summary: "disabled (plain HTTP)".to_owned(),
            fix: None,
        };
    }
    let cert_path = tls.cert_file.as_deref().map_or_else(
        || data_dir.join("tls").join("self-signed-cert.pem"),
        Path::to_path_buf,
    );
    if cert_path.is_file() {
        CheckItem {
            id: "tls",
            status: Severity::Ok,
            summary: format!("enabled (cert: {})", cert_path.display()),
            fix: None,
        }
    } else {
        CheckItem {
            id: "tls",
            status: Severity::Ok,
            summary: "enabled (certificate will be generated on first start)".to_owned(),
            fix: None,
        }
    }
}

fn check_plugins(ctx: &Ctx) -> CheckItem {
    let configured = inspect_configured(ctx);
    let dirs = default_plugin_dirs(ctx, None);
    let discovered = discover_plugin_binaries(&dirs);
    let unpinned: Vec<String> = discovered
        .iter()
        .filter(|(id, _)| !configured.iter().any(|c| c.id == *id))
        .map(|(id, _)| id.clone())
        .collect();

    let mut bad = Vec::new();
    for p in &configured {
        if !p.enabled {
            continue;
        }
        match &p.state {
            PinState::Ok => {}
            PinState::MissingBinary => bad.push(format!("{}: missing binary", p.id)),
            PinState::Mismatch { .. } => bad.push(format!("{}: sha256 mismatch", p.id)),
            PinState::Error(e) => bad.push(format!("{}: {e}", p.id)),
        }
    }
    if !bad.is_empty() {
        return CheckItem {
            id: "plugins",
            status: Severity::Fail,
            summary: bad.join("; "),
            fix: Some(
                "run `timbre plugin sync` to refresh binary paths and SHA-256 pins".to_owned(),
            ),
        };
    }
    if !unpinned.is_empty() {
        return CheckItem {
            id: "plugins",
            status: Severity::Warn,
            summary: format!(
                "{} configured, {} unpinned on disk ({})",
                configured.len(),
                unpinned.len(),
                unpinned.join(", ")
            ),
            fix: Some("run `timbre plugin sync` to register and pin discovered plugins".to_owned()),
        };
    }
    CheckItem {
        id: "plugins",
        status: Severity::Ok,
        summary: format!("{} plugin(s) configured and verified", configured.len()),
        fix: None,
    }
}

fn check_tools() -> CheckItem {
    let ytdlp = find_on_path("yt-dlp");
    let ffmpeg = find_on_path("ffmpeg");
    match (ytdlp, ffmpeg) {
        (true, true) => CheckItem {
            id: "tools",
            status: Severity::Ok,
            summary: "yt-dlp and ffmpeg found on PATH".to_owned(),
            fix: None,
        },
        (false, _) => CheckItem {
            id: "tools",
            status: Severity::Warn,
            summary: format!(
                "yt-dlp not found on PATH (ffmpeg: {}); optional for YouTube Music",
                if ffmpeg { "found" } else { "not found" }
            ),
            fix: Some("install yt-dlp if you use the YouTube Music provider".to_owned()),
        },
        (true, false) => CheckItem {
            id: "tools",
            status: Severity::Ok,
            summary: "yt-dlp found on PATH (ffmpeg not needed; Timbre decodes natively)".to_owned(),
            fix: None,
        },
    }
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
        Ok(res) => CheckItem {
            id: "server",
            status: Severity::Ok,
            summary: format!("reachable at {} ({}ms)", res.url, res.latency_ms),
            fix: None,
        },
        Err(reason) => CheckItem {
            id: "server",
            status: Severity::Warn,
            summary: format!("not listening ({reason})"),
            fix: Some("start the server with `timbre serve`".to_owned()),
        },
    }
}
