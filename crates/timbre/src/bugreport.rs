//! `timbre bugreport [--output <path>]`: build a strictly redacted diagnostics
//! bundle (versions, environment summary, `doctor` checks, scrubbed config,
//! and server/desktop log tails) plus a pre-filled GitHub Issue URL.

use crate::ConfigDiagnosticError;
use crate::doctor;
use crate::failures::TimbreFailure;
use crate::log_events::USAGE;
use crate::logs::{read_tail_lines, resolve_desktop_log_path, resolve_server_log_path};
use crate::redact_privacy::scrub_privacy;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use timbre_edge_config::{Config, ServerSection, serde};
use timbre_kernel::{BoxFuture, Ctx, Failure, Fallible, log};

#[derive(Default, serde::Deserialize)]
#[serde(crate = "timbre_edge_config::serde", default)]
struct LibraryRootsSection {
    roots: Vec<String>,
}

const REPORT_LOG_LINES: usize = 100;
const ISSUE_BASE_URL: &str = "https://github.com/gettimbre/timbre/issues/new";

pub(crate) fn run(ctx: Ctx, rest: Vec<String>) -> BoxFuture<Fallible> {
    Box::pin(async move { execute(&ctx, &rest) })
}

fn execute(ctx: &Ctx, rest: &[String]) -> Fallible {
    let mut output_path: Option<PathBuf> = None;
    let mut iter = rest.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return print_help(ctx),
            "--output" | "-o" => {
                let Some(val) = iter.next() else {
                    return usage(ctx, "`--output` requires a file path");
                };
                output_path = Some(PathBuf::from(val));
            }
            other => {
                return usage(
                    ctx,
                    &format!(
                        "unknown argument `{other}`; usage: timbre bugreport [--output <path>]"
                    ),
                );
            }
        }
    }

    let report = build_redacted_report(ctx);
    let dest = match output_path {
        Some(path) => path,
        None => default_output_path(ctx),
    };

    if dest == Path::new("-") {
        ctx.say(format_args!("{report}"))?;
        return Ok(());
    }

    write_private(&dest, report.as_bytes())?;
    let issue_url = github_issue_url();
    ctx.say(format_args!(
        "Wrote redacted bug report to {}",
        dest.display()
    ))?;
    ctx.say(format_args!(
        "Open an issue and attach the file: {issue_url}"
    ))?;
    Ok(())
}

fn print_help(ctx: &Ctx) -> Fallible {
    ctx.say(format_args!("usage: timbre bugreport [--output <path>]"))?;
    ctx.say(format_args!(
        "  Writes a strictly redacted diagnostics report (pass `--output -` for stdout)."
    ))?;
    Ok(())
}

fn default_output_path(ctx: &Ctx) -> PathBuf {
    let data_dir = ctx
        .resource::<Config>()
        .and_then(|c| c.section::<ServerSection>("server").ok())
        .map_or_else(timbre_edge_config::default_data_dir, |s| {
            PathBuf::from(s.data_dir)
        });
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    data_dir.join(format!("timbre-bugreport-{ts}.txt"))
}

fn build_redacted_report(ctx: &Ctx) -> String {
    let extra_roots: Vec<String> = ctx
        .resource::<Config>()
        .and_then(|c| c.section::<LibraryRootsSection>("library").ok())
        .map_or_default(|s| s.roots);
    let mut out = String::with_capacity(4096);
    let version = env!("CARGO_PKG_VERSION");
    let _ = writeln!(out, "# Timbre Redacted Bug Report");
    let _ = writeln!(out, "version: {version}");
    let _ = writeln!(
        out,
        "platform: {}/{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "unknown".to_owned());
    let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let has_x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
    let _ = writeln!(
        out,
        "display: session={session} wayland={has_wayland} x11={has_x11}"
    );
    let has_pipewire = std::env::var_os("PIPEWIRE_RUNTIME_DIR").is_some()
        || std::env::var_os("XDG_RUNTIME_DIR")
            .is_some_and(|r| PathBuf::from(r).join("pipewire-0").exists());
    let _ = writeln!(out, "audio: pipewire_socket={has_pipewire}");
    let _ = writeln!(out);

    let _ = writeln!(out, "## Doctor");
    let checks = doctor::collect_checks(ctx);
    let _ = writeln!(
        out,
        "{}",
        scrub_privacy(&doctor::render_json(&checks), &extra_roots)
    );
    let _ = writeln!(out);

    let _ = writeln!(out, "## Redacted Configuration");
    if let Some(err) = ctx.resource::<ConfigDiagnosticError>() {
        let _ = writeln!(out, "error: {}", scrub_privacy(&err.0, &extra_roots));
    } else if let Some(cfg) = ctx.resource::<Config>() {
        let _ = writeln!(out, "source: {}", cfg.source());
        let scrubbed = cfg.redacted_toml();
        for line in scrubbed.lines() {
            let _ = writeln!(out, "{}", scrub_privacy(line, &extra_roots));
        }
    } else {
        let _ = writeln!(out, "(no config loaded)");
    }
    let _ = writeln!(out);

    append_log_section(
        &mut out,
        "Server Log (tail)",
        &resolve_server_log_path(ctx),
        &extra_roots,
    );
    append_log_section(
        &mut out,
        "Desktop Log (tail)",
        &resolve_desktop_log_path(),
        &extra_roots,
    );
    out
}

fn append_log_section(out: &mut String, title: &str, path: &Path, extra_roots: &[String]) {
    let _ = writeln!(out, "## {title}");
    if !path.is_file() {
        let _ = writeln!(out, "(log file not present)");
        let _ = writeln!(out);
        return;
    }
    match read_tail_lines(path, REPORT_LOG_LINES, None) {
        Ok(lines) if lines.is_empty() => {
            let _ = writeln!(out, "(empty)");
        }
        Ok(lines) => {
            for line in lines {
                let _ = writeln!(out, "{}", scrub_privacy(&line, extra_roots));
            }
        }
        Err(_) => {
            let _ = writeln!(out, "(unable to read log file)");
        }
    }
    let _ = writeln!(out);
}

fn write_private(path: &Path, bytes: &[u8]) -> Fallible {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|err| {
            Box::new(TimbreFailure::DataDir {
                reason: format!("{}: {err}", parent.display()),
            }) as Box<dyn Failure>
        })?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let mut file = opts.open(path).map_err(|err| {
        Box::new(TimbreFailure::DataDir {
            reason: format!("{}: {err}", path.display()),
        }) as Box<dyn Failure>
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|err| {
                Box::new(TimbreFailure::DataDir {
                    reason: format!("{}: {err}", path.display()),
                }) as Box<dyn Failure>
            })?;
    }
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|err| {
            Box::new(TimbreFailure::DataDir {
                reason: format!("{}: {err}", path.display()),
            }) as Box<dyn Failure>
        })?;
    Ok(())
}

fn github_issue_url() -> String {
    let title = format!(
        "Bug report (Timbre v{}, {}/{})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    let body = format!(
        "## Environment\n- Timbre: v{}\n- Platform: {}/{}\n\n## What happened\n\n## Steps to reproduce\n\n(Attach the redacted report generated by `timbre bugreport`.)",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    format!(
        "{ISSUE_BASE_URL}?title={}&body={}",
        percent_encode(&title),
        percent_encode(&body)
    )
}

fn percent_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn usage(ctx: &Ctx, reason: &str) -> Fallible {
    log!(ctx, error, USAGE, reason = reason);
    Err(Box::new(TimbreFailure::Usage) as Box<dyn Failure>)
}
