//! `timbre logs [--server|--desktop|--provider <name>] [--tail N] [--follow] [--path]`:
//! inspect rotating server and desktop log files, redacted by default.

use crate::failures::TimbreFailure;
use crate::log_events::USAGE;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;
use timbre_edge_config::{Config, ServerSection};
use timbre_kernel::{BoxFuture, Ctx, Failure, Fallible, log, sanitize_single_line};

const DEFAULT_TAIL: usize = 50;

#[derive(Clone, Copy, PartialEq, Eq)]
enum LogTarget {
    Server,
    Desktop,
}

pub(crate) fn run(ctx: Ctx, rest: Vec<String>) -> BoxFuture<Fallible> {
    Box::pin(async move { execute(&ctx, &rest) })
}

fn execute(ctx: &Ctx, rest: &[String]) -> Fallible {
    let mut target = LogTarget::Server;
    let mut provider: Option<String> = None;
    let mut tail = DEFAULT_TAIL;
    let mut follow = false;
    let mut path_only = false;

    let mut iter = rest.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-h" | "--help" => return print_help(ctx),
            "--server" => target = LogTarget::Server,
            "--desktop" => target = LogTarget::Desktop,
            "--provider" => {
                let Some(val) = iter.next() else {
                    return usage(ctx, "`--provider` requires a provider id");
                };
                provider = Some(val.clone());
                target = LogTarget::Server;
            }
            "--tail" | "-n" => {
                let Some(val) = iter.next() else {
                    return usage(ctx, "`--tail` requires a line count");
                };
                tail = val
                    .parse::<usize>()
                    .map_err(|_| usage_err(ctx, &format!("invalid `--tail` count `{val}`")))?;
            }
            "--follow" | "-f" => follow = true,
            "--path" => path_only = true,
            other => {
                return usage(
                    ctx,
                    &format!("unknown argument `{other}`; run `timbre logs --help`"),
                );
            }
        }
    }

    let path = match target {
        LogTarget::Server => resolve_server_log_path(ctx),
        LogTarget::Desktop => resolve_desktop_log_path(),
    };
    if path_only {
        ctx.say(format_args!("{}", path.display()))?;
        return Ok(());
    }

    if !path.is_file() {
        ctx.say(format_args!("Log file not found yet: {}", path.display()))?;
        ctx.say(format_args!(
            "fix: start Timbre first (or run `timbre logs --path` to inspect the expected path)."
        ))?;
        return Err(Box::new(TimbreFailure::Reported));
    }

    let lines = read_tail_lines(&path, tail, provider.as_deref())?;
    for line in &lines {
        ctx.say(format_args!("{}", redact_log_line(line)))?;
    }

    if follow {
        follow_file(ctx, &path, provider.as_deref())?;
    }
    Ok(())
}

fn print_help(ctx: &Ctx) -> Fallible {
    ctx.say(format_args!(
        "usage: timbre logs [--server|--desktop|--provider <name>] [--tail N] [--follow] [--path]"
    ))?;
    ctx.say(format_args!(
        "  --server            read server log (default)"
    ))?;
    ctx.say(format_args!("  --desktop           read desktop app log"))?;
    ctx.say(format_args!(
        "  --provider <name>   filter server log entries for one provider"
    ))?;
    ctx.say(format_args!(
        "  --tail <N>          number of recent lines to display (default: 50)"
    ))?;
    ctx.say(format_args!(
        "  --follow, -f        stream newly appended log lines"
    ))?;
    ctx.say(format_args!(
        "  --path              print resolved log file path"
    ))?;
    Ok(())
}

/// Resolve the server rolling log file path (`<data_dir>/logs/server.log`,
/// falling back to legacy `timbre-server.log` if only it exists).
pub(crate) fn resolve_server_log_path(ctx: &Ctx) -> PathBuf {
    let data_dir = ctx
        .resource::<Config>()
        .and_then(|c| c.section::<ServerSection>("server").ok())
        .map_or_else(timbre_edge_config::default_data_dir, |s| {
            PathBuf::from(s.data_dir)
        });
    let primary = data_dir.join("logs").join(crate::logging::SERVER_LOG_FILE);
    if primary.is_file() {
        return primary;
    }
    let legacy = data_dir
        .join("logs")
        .join(crate::logging::LEGACY_SERVER_LOG_FILE);
    if legacy.is_file() {
        return legacy;
    }
    primary
}

/// Resolve the desktop app rolling log file path (`desktop.log`, falling back
/// to legacy `timbre-desktop.log` if only it exists).
pub(crate) fn resolve_desktop_log_path() -> PathBuf {
    let base = desktop_data_dir().join("logs");
    let primary = base.join("desktop.log");
    if primary.is_file() {
        return primary;
    }
    let legacy = base.join("timbre-desktop.log");
    if legacy.is_file() {
        return legacy;
    }
    primary
}

fn desktop_data_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        return PathBuf::from(local).join("Timbre");
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("Timbre");
    }
    timbre_edge_config::default_data_dir()
}

/// Read up to the last `limit` lines (optionally matching `provider`) from `path`.
pub(crate) fn read_tail_lines(
    path: &Path,
    limit: usize,
    provider: Option<&str>,
) -> Fallible<Vec<String>> {
    let file = File::open(path).map_err(|err| {
        Box::new(TimbreFailure::DataDir {
            reason: format!("{}: {err}", path.display()),
        }) as Box<dyn Failure>
    })?;
    let reader = BufReader::new(file);
    let mut ring: VecDeque<String> = VecDeque::with_capacity(limit.min(1024));
    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        if !matches_provider(&line, provider) {
            continue;
        }
        if limit == 0 {
            continue;
        }
        if ring.len() == limit {
            ring.pop_front();
        }
        ring.push_back(line);
    }
    Ok(ring.into_iter().collect())
}

fn matches_provider(line: &str, provider: Option<&str>) -> bool {
    let Some(name) = provider else {
        return true;
    };
    let lower = line.to_ascii_lowercase();
    let needle = name.to_ascii_lowercase();
    lower.contains(&format!("\"provider\":\"{needle}\""))
        || lower.contains(&format!("provider-{needle}"))
        || lower.contains(&format!("provider={needle}"))
}

fn follow_file(ctx: &Ctx, path: &Path, provider: Option<&str>) -> Fallible {
    let mut offset = std::fs::metadata(path).map_or(0, |m| m.len());
    loop {
        std::thread::sleep(Duration::from_millis(250));
        let Ok(meta) = std::fs::metadata(path) else {
            continue;
        };
        let len = meta.len();
        if len < offset {
            offset = 0;
        }
        if len == offset {
            continue;
        }
        let Ok(mut file) = File::open(path) else {
            continue;
        };
        if file.seek(SeekFrom::Start(offset)).is_err() {
            continue;
        }
        let mut reader = BufReader::new(file);
        let mut line = String::new();
        while let Ok(n) = reader.read_line(&mut line) {
            if n == 0 {
                break;
            }
            offset = offset.saturating_add(u64::try_from(n).unwrap_or(0));
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if matches_provider(trimmed, provider) {
                ctx.say(format_args!("{}", redact_log_line(trimmed)))?;
            }
            line.clear();
        }
    }
}

/// Apply defensive redaction to a log line before printing or bundling:
/// scrubs headers, bearer tokens, cookies, device keys, query secrets, and
/// local home directory paths.
pub(crate) fn redact_log_line(raw: &str) -> String {
    let mut out = sanitize_single_line(raw);
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
        && out.contains(&home)
    {
        out = out.replace(&home, "~");
    }
    if let Ok(profile) = std::env::var("USERPROFILE")
        && !profile.is_empty()
        && out.contains(&profile)
    {
        out = out.replace(&profile, "~");
    }
    redact_unix_home_prefixes(&out)
}

fn redact_unix_home_prefixes(input: &str) -> String {
    let mut result = input.to_owned();
    for prefix in ["/home/", "/Users/"] {
        let mut cursor = 0;
        while let Some(rel) = result.get(cursor..).and_then(|s| s.find(prefix)) {
            let start = cursor + rel;
            let user_start = start + prefix.len();
            let rest = result.get(user_start..).unwrap_or("");
            let user_len = rest
                .find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-' && c != '.')
                .unwrap_or(rest.len());
            if user_len == 0 {
                cursor = user_start;
                continue;
            }
            let replacement = format!("{prefix}[user]");
            let end = user_start + user_len;
            result.replace_range(start..end, &replacement);
            cursor = start + replacement.len();
        }
    }
    result
}

fn usage(ctx: &Ctx, reason: &str) -> Fallible {
    Err(usage_err(ctx, reason))
}

fn usage_err(ctx: &Ctx, reason: &str) -> Box<dyn Failure> {
    log!(ctx, error, USAGE, reason = reason);
    Box::new(TimbreFailure::Usage)
}
