//! The binary's built-in CLI commands, registered into the kernel's command
//! table before it is finished, so dispatch is uniform (`Kernel::find_command`
//! is the only lookup) and a module that registers e.g. `db vacuum` either
//! coexists (the longest registered name wins) or fails registration with
//! `kernel.command_taken` -- never silently shadowed by a hard-coded branch.

use crate::bugreport;
use crate::db;
use crate::doctor;
use crate::failures::TimbreFailure;
use crate::health;
use crate::init;
use crate::log_events::{DATABASE_FAILED, STARTED};
use crate::logs;
use crate::plugin_cli;
use crate::status;
use std::io::Write;
use std::sync::Arc;
use timbre_edge_sqlite::{Database, SharedDatabase};
use timbre_kernel::signals::Started;
use timbre_kernel::{BoxFuture, Ctx, Failure, Fallible, Kernel, Registry, log};

/// Register every built-in command on `registry`, after the modules: a
/// module that already took one of these names fails registration rather
/// than being shadowed.
///
/// # Errors
///
/// `kernel.command_taken` when a module holds one of these names,
/// `kernel.command_invalid` for a malformed name.
pub(crate) fn register(registry: &mut Registry) -> Fallible {
    registry.command(
        "serve",
        "run the server until the stop signal (--exit-on-stdin-eof for sidecar use)",
        serve,
    )?;
    registry.command(
        "init",
        "write a starter config, data directory and optional admin user",
        init::run,
    )?;
    registry.command(
        "health",
        "probe a running server over HTTP or HTTPS: health [--json] [<url|host:port>]",
        health::run,
    )?;
    registry.command(
        "doctor",
        "check config, database, dirs, plugins, tools and server health: doctor [--json]",
        doctor::run,
    )?;
    registry.command(
        "status",
        "show one-screen summary of server, version, plugins and library: status [--json]",
        status::run,
    )?;
    registry.command(
        "plugin",
        "manage provider plugins: plugin <list|sync|verify|enable|disable>",
        plugin_cli::run,
    )?;
    registry.command(
        "logs",
        "view rotating server or desktop logs: logs [--server|--desktop|--provider <id>]",
        logs::run,
    )?;
    registry.command(
        "bugreport",
        "generate a strictly redacted diagnostics bundle: bugreport [--output <path>]",
        bugreport::run,
    )?;
    registry.command("help", "show this list", help)?;
    registry.command(
        "db",
        "database maintenance: check, backup or prune",
        db_command,
    )?;
    registry.command("db check", "run SQLite's integrity check", db_check)?;
    registry.command(
        "db backup",
        "copy the database to <file>, replacing an existing one only with --force",
        db_backup,
    )?;
    registry.command(
        "db prune",
        "list (with --yes: drop) tables no registered module owns",
        db_prune,
    )?;
    Ok(())
}

/// `timbre --version` (or `-V`) as the only argument: the version line on
/// stdout. Answered before any config is read, so an installer can run it
/// from any directory.
pub(crate) fn version_flag() -> Option<std::process::ExitCode> {
    let mut args = std::env::args_os().skip(1);
    let (Some(first), None) = (args.next(), args.next()) else {
        return None;
    };
    if first != "--version" && first != "-V" {
        return None;
    }
    let mut stdout = std::io::stdout().lock();
    let written = writeln!(stdout, "timbre {}", env!("CARGO_PKG_VERSION"));
    Some(if written.is_ok() {
        std::process::ExitCode::SUCCESS
    } else {
        std::process::ExitCode::FAILURE
    })
}

/// What a dispatched command's outcome means for the process exit; `main`
/// turns these into codes, logging only the `Failed` case.
pub(crate) enum Outcome {
    /// The command succeeded: exit 0.
    Success,
    /// The command line was unusable; its `timbre.usage` line is logged: exit 2.
    Usage,
    /// The command failed and the code that failed it already logged the
    /// explanatory line: exit 1 without a second one.
    Reported,
    /// The command failed with a failure nobody logged yet.
    Failed(Box<dyn Failure>),
}

/// Classify a dispatched command's failure for the exit path.
pub(crate) fn classify(ctx: &Ctx, outcome: Fallible) -> Outcome {
    let Err(failure) = outcome else {
        return Outcome::Success;
    };
    match failure.code() {
        crate::failures::USAGE => Outcome::Usage,
        timbre_kernel::failures::USAGE => {
            log!(
                ctx,
                error,
                crate::log_events::USAGE,
                reason = failure.public_message()
            );
            Outcome::Usage
        }
        crate::failures::REPORTED => Outcome::Reported,
        _ => Outcome::Failed(failure),
    }
}

/// The dispatcher: the kernel's table is consulted and only it. No argument
/// matches: the help list prints and the run ends with `timbre.usage`
/// (exit 2). A command accesses the shared database only when it needs it.
///
/// # Errors
///
/// Propagates the handler's failure; an unknown command is `timbre.usage`.
pub(crate) async fn dispatch(ctx: &Ctx, kernel: &Kernel, args: &[String]) -> Fallible {
    if args.len() == 1 && matches!(args.first().map(String::as_str), Some("-h" | "--help")) {
        return help_list(ctx, kernel);
    }
    let found = kernel.find_command(args).or_else(|| {
        let (first, tail) = args.split_first()?;
        if first == "backfill-artwork" {
            let mut normalized = Vec::with_capacity(tail.len() + 2);
            normalized.push("backfill".to_owned());
            normalized.push("artwork".to_owned());
            normalized.extend_from_slice(tail);
            kernel.find_command(&normalized)
        } else {
            None
        }
    });
    let Some((handler, rest)) = found else {
        if let Some(first) = args.first() {
            let _ = ctx.say(format_args!("Unknown command: {first}"));
        }
        let _ = help_list(ctx, kernel);
        return Err(Box::new(TimbreFailure::Usage) as Box<dyn Failure>);
    };
    let handled_internally = matches!(
        args.first().map(String::as_str),
        Some(
            "serve"
                | "init"
                | "health"
                | "doctor"
                | "status"
                | "plugin"
                | "logs"
                | "bugreport"
                | "db"
                | "help"
        )
    );
    if !handled_internally && rest.iter().any(|arg| arg == "-h" || arg == "--help") {
        let prefix_len = args.len().saturating_sub(rest.len());
        let name = args.get(..prefix_len).unwrap_or(args).join(" ");
        if let Some(entry) = kernel.commands().iter().find(|cmd| cmd.name == name) {
            ctx.say(format_args!("usage: timbre {}", entry.name))?;
            ctx.say(format_args!("  {}", entry.help))?;
            return Ok(());
        }
    }
    handler(ctx.clone(), rest).await
}

fn with_database<T>(
    ctx: &Ctx,
    require_configured: bool,
    read: impl FnOnce(&Database) -> Fallible<T>,
) -> Fallible<T> {
    let shared = ctx.resource::<SharedDatabase>().ok_or_else(|| {
        Box::new(TimbreFailure::DataDir {
            reason: "no database was installed for this run".to_owned(),
        }) as Box<dyn Failure>
    })?;
    if require_configured {
        db::ensure_db_target_configured(ctx, &shared)?;
    }
    match shared.get(ctx) {
        Ok(database) => read(database),
        Err(failure) => {
            log!(
                ctx,
                error,
                DATABASE_FAILED,
                code = failure.code().as_str(),
                message = failure.public_message(),
                reason = format!("{failure:?}").as_str()
            );
            Err(Box::new(TimbreFailure::Reported))
        }
    }
}

/// Options accepted by `timbre serve`.
#[derive(Default)]
pub(crate) struct ServeOptions {
    pub(crate) exit_on_stdin_eof: bool,
}

/// Parse flags passed to `timbre serve`.
pub(crate) fn parse_serve_args(args: &[String]) -> Result<ServeOptions, String> {
    let mut opts = ServeOptions::default();
    for arg in args {
        match arg.as_str() {
            "--exit-on-stdin-eof" => opts.exit_on_stdin_eof = true,
            other => {
                return Err(format!(
                    "unknown argument `{other}`; usage: timbre serve [--exit-on-stdin-eof]"
                ));
            }
        }
    }
    Ok(opts)
}

/// The `serve` command as the table knows it. `main` runs it inside the
/// tokio path -- the kernel must be finished with the serving runtime before
/// anything is built on it, and that is also the only place `HttpConfig` is
/// installed -- so reaching this handler without it is a startup bug, not a
/// serve attempt on the CLI runtime.
fn serve(ctx: Ctx, rest: Vec<String>) -> BoxFuture<Fallible> {
    Box::pin(async move {
        if rest.iter().any(|arg| arg == "-h" || arg == "--help") {
            ctx.say(format_args!("usage: timbre serve [--exit-on-stdin-eof]"))?;
            return Ok(());
        }
        if let Err(reason) = parse_serve_args(&rest) {
            log!(
                ctx,
                error,
                crate::log_events::USAGE,
                reason = reason.as_str()
            );
            return Err(Box::new(TimbreFailure::Usage) as Box<dyn Failure>);
        }
        let http = ctx
            .resource::<timbre_edge_http::HttpConfig>()
            .ok_or_else(|| Box::new(TimbreFailure::Runtime) as Box<dyn Failure>)?;
        let tls = ctx
            .resource::<timbre_edge_tls::TlsConfig>()
            .ok_or_else(|| Box::new(TimbreFailure::Runtime) as Box<dyn Failure>)?;
        with_database(&ctx, false, |_| Ok(()))?;
        let prepared_tls = if tls.enabled {
            Some(timbre_edge_tls::prepare(&ctx, &tls).await?)
        } else {
            None
        };
        let listen = http.listen.join(",");
        log!(ctx, info, STARTED, listen = listen.as_str());
        ctx.publish(&Started);
        ctx.kernel().start_jobs(&ctx);
        let acceptor = prepared_tls.map(|prepared| {
            let acceptor = Arc::clone(&prepared.acceptor);
            prepared.spawn_background(&ctx);
            acceptor
        });
        timbre_edge_http::serve_with_acceptor(ctx, (*http).clone(), acceptor).await
    })
}

fn help(ctx: Ctx, _rest: Vec<String>) -> BoxFuture<Fallible> {
    Box::pin(async move {
        let kernel = ctx.kernel();
        help_list(&ctx, kernel)
    })
}

/// The bare `db` catch-all: the table's longest-prefix rule delivers every
/// `db <unknown>` here, where an unknown verb is a usage error.
fn db_command(ctx: Ctx, rest: Vec<String>) -> BoxFuture<Fallible> {
    Box::pin(async move { db::unknown_verb(&ctx, rest.first().map_or("", String::as_str)) })
}

fn db_check(ctx: Ctx, rest: Vec<String>) -> BoxFuture<Fallible> {
    Box::pin(async move {
        if rest.iter().any(|arg| arg == "-h" || arg == "--help") {
            return ctx.say(format_args!("usage: timbre db check"));
        }
        with_database(&ctx, true, |database| db::check(&ctx, database, &rest))
    })
}

fn db_backup(ctx: Ctx, rest: Vec<String>) -> BoxFuture<Fallible> {
    Box::pin(async move {
        if rest.iter().any(|arg| arg == "-h" || arg == "--help") {
            return ctx.say(format_args!("usage: timbre db backup <file> [--force]"));
        }
        with_database(&ctx, true, |database| db::backup(&ctx, database, &rest))
    })
}

fn db_prune(ctx: Ctx, rest: Vec<String>) -> BoxFuture<Fallible> {
    Box::pin(async move {
        if rest.iter().any(|arg| arg == "-h" || arg == "--help") {
            return ctx.say(format_args!("usage: timbre db prune [--yes]"));
        }
        with_database(&ctx, true, |database| {
            db::prune(&ctx, ctx.kernel(), database, &rest)
        })
    })
}

/// The usage line plus one line per registered command, on stdout: a
/// command's own output never depends on the log filter.
fn help_list(ctx: &Ctx, kernel: &Kernel) -> Fallible {
    ctx.say(format_args!(
        "usage: timbre [--config <path>] <command> [args] | timbre --version"
    ))?;
    for command in kernel.commands() {
        ctx.say(format_args!("  {:18} {}", command.name, command.help))?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "commands_tests.rs"]
mod tests;
