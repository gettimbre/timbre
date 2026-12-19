//! The server binary: configuration, data dir, database, CLI dispatch,
//! runtimes.
//!
//! Every command shares one startup: config (argument, `TIMBRE_CONFIG`,
//! `./timbre.toml`), log filter (`TIMBRE_LOG` wins over `[log].filter`), the
//! registry with every module and the binary's own built-in commands
//! (`commands.rs`: `serve`, `health`, `help`, `db ...`), and the kernel. `serve` runs
//! on tokio; CLI commands on the kernel's `ThreadRuntime`. Commands that
//! need the database share lazy open and migration; help never opens it.

mod bugreport;
mod commands;
mod db;
mod doctor;
mod failures;
mod health;
mod init;
mod log_events;
mod logging;
mod logs;
mod modules;
mod plugin_cli;
mod plugin_inspect;
mod redact_ip;
mod redact_json;
mod redact_privacy;
mod status;

use failures::{fatal, fatal_runtime, fatal_usage, fatal_with};
use log_events::{CONFIG_FAILED, LOG_FILTER_INVALID, REGISTRATION_FAILED};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use timbre_edge_config::{Config, ServerSection};
use timbre_edge_sqlite::SharedDatabase;
use timbre_kernel::{
    Ctx, Failure, Fallible, LogFilter, Logger, Registry, Resources, ThreadRuntime, log,
};

fn parse_cli_args() -> Result<(Option<PathBuf>, Vec<String>), &'static str> {
    let mut config_path: Option<PathBuf> = None;
    let mut args = Vec::new();
    let mut next_is_config = false;
    for argument in std::env::args_os().skip(1) {
        if next_is_config {
            config_path = Some(PathBuf::from(argument));
            next_is_config = false;
            continue;
        }
        // Only command words must be Unicode; `--config` stays an `OsString`.
        let Some(text) = argument.to_str() else {
            return Err("an argument is not valid unicode");
        };
        if text == "--config" {
            next_is_config = true;
        } else {
            args.push(text.to_owned());
        }
    }
    if next_is_config {
        return Err("`--config` needs a path");
    }
    Ok((config_path, args))
}

/// Config load or validation failure preserved so `doctor` and `bugreport`
/// can still run and surface the exact file, line/column, and reason.
pub(crate) struct ConfigDiagnosticError(pub(crate) String);

fn failure_detail_text(failure: &dyn Failure) -> String {
    failure
        .diagnostic_detail()
        .unwrap_or_else(|| format!("{}: {}", failure.code().as_str(), failure.public_message()))
}

fn main() -> ExitCode {
    if let Some(code) = commands::version_flag() {
        return code;
    }
    let (config_path, args) = match parse_cli_args() {
        Ok(parsed) => parsed,
        Err(reason) => return fatal_usage(reason),
    };
    let diag_cmd = matches!(
        args.first().map(String::as_str),
        Some("doctor" | "bugreport")
    );
    let (config, config_error) = match load_initial_config(config_path.as_deref(), &args, diag_cmd)
    {
        Ok(loaded) => loaded,
        Err(code) => return code,
    };
    let config_source = config.source();
    let loaded_config_audit = config.path().map(|p| {
        (
            p.to_path_buf(),
            config.is_world_writable(),
            config.mode_octal().map(str::to_owned),
        )
    });
    let filter = match logging::filter_from(&config) {
        Ok(filter) => filter,
        Err((raw, code)) => {
            // Nothing trustworthy exists yet: log with the default filter.
            return fatal_with(&LOG_FILTER_INVALID, &raw, code);
        }
    };
    let mut registry = match modules::registry() {
        Ok(registry) => registry,
        Err(failure) => return fatal(&REGISTRATION_FAILED, &*failure),
    };
    // The binary's own commands join the table before it is finished, after
    // the modules: a module that took `db check` (or `help`, or `serve`)
    // fails the run here with `kernel.command_taken` rather than having its
    // handler shadowed by a hard-coded branch.
    if let Err(failure) = commands::register(&mut registry) {
        return fatal(&REGISTRATION_FAILED, &*failure);
    }
    let server_section: ServerSection = config.section("server").unwrap_or_default();
    let workers = server_section.workers;
    let serving = args.first().is_some_and(|first| first == "serve");
    let stderr_logs = !serving
        && (args.iter().any(|arg| arg == "--json")
            || matches!(
                args.first().map(String::as_str),
                Some("doctor" | "status" | "plugin" | "logs" | "bugreport")
            ));
    let (logger, log_file_warning) = logging::build_logger(
        filter.clone(),
        &server_section.data_dir,
        serving,
        stderr_logs,
    );
    let resources = match build_initial_resources(config, config_error, diag_cmd) {
        Ok(resources) => resources,
        Err(code) => return code,
    };
    let outcome: Fallible<ExitCode> = if serving {
        match timbre_edge_runtime::TokioRuntime::block_on_with(
            workers,
            serve_with(
                registry,
                logger,
                &args,
                resources,
                loaded_config_audit.as_ref(),
                config_source,
                log_file_warning.as_deref(),
            ),
        ) {
            Ok(outcome) => outcome,
            Err(cause) => return fatal_runtime(&cause),
        }
    } else {
        run_cli_command(
            registry,
            logger,
            resources,
            &args,
            diag_cmd,
            filter,
            &server_section.data_dir,
            stderr_logs,
            loaded_config_audit.as_ref(),
            config_source,
        )
    };
    match outcome {
        Ok(code) => code,
        Err(failure) => fatal(&log_events::COMMAND_FAILED, &*failure),
    }
}

/// The serving path, already inside the tokio runtime so the kernel is
/// finished with the real runtime. `serve` itself is the table's own
/// command handler, reached through the one dispatcher.
async fn serve_with(
    registry: Registry,
    logger: Logger,
    args: &[String],
    resources: Resources,
    loaded_config: Option<&(PathBuf, bool, Option<String>)>,
    config_source: &str,
    log_file_warning: Option<&str>,
) -> Fallible<ExitCode> {
    let runtime = timbre_edge_runtime::TokioRuntime::current();
    if commands::parse_serve_args(args.get(1..).unwrap_or(&[]))
        .is_ok_and(|opts| opts.exit_on_stdin_eof)
        && let Err(cause) = runtime.watch_stdin_eof()
    {
        return Ok(fatal_runtime(&cause));
    }
    let kernel = registry.finish_with_resources(
        logger,
        Arc::clone(&runtime) as Arc<dyn timbre_kernel::Runtime>,
        resources,
    );
    if let Err(failure) = kernel.check_config() {
        return Ok(fatal(&CONFIG_FAILED, &*failure));
    }
    let ctx = Ctx::root(&kernel);
    logging::report_log_file_warning(&ctx, log_file_warning);
    logging::audit_loaded_config(&ctx, loaded_config, config_source);
    let dispatched = commands::dispatch(&ctx, &kernel, args).await;
    runtime.trigger_shutdown();
    // Jobs get the spec's shutdown grace: up to ten seconds to finish before exit.
    let _ = kernel.wait_jobs(std::time::Duration::from_secs(10));
    ctx.publish(&timbre_kernel::signals::ServerDrained);
    log!(ctx, info, log_events::STOPPED);
    let outcome = commands::classify(&ctx, dispatched);
    kernel.flush_log();
    match outcome {
        commands::Outcome::Success => Ok(ExitCode::SUCCESS),
        commands::Outcome::Usage => Ok(ExitCode::from(2)),
        commands::Outcome::Reported => Ok(ExitCode::FAILURE),
        commands::Outcome::Failed(failure) => Err(failure),
    }
}

/// Create the directory the database lives in. A directory this process
/// created is made private; one that was already there belongs to the
/// operator, so a mode that lets other users in is reported and left alone
/// rather than changed under them.
pub(crate) fn prepare_data_dir(ctx: &Ctx, path: &Path) -> Fallible {
    let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return Ok(());
    };
    let fault = |error: &std::io::Error| {
        Box::new(failures::TimbreFailure::DataDir {
            reason: format!("{}: {error}", parent.display()),
        }) as Box<dyn Failure>
    };
    let existed = parent.try_exists().map_err(|error| fault(&error))?;
    std::fs::create_dir_all(parent).map_err(|error| fault(&error))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if existed {
            let mode = std::fs::metadata(parent)
                .map_err(|error| fault(&error))?
                .permissions()
                .mode();
            if mode & 0o077 != 0 {
                log!(
                    ctx,
                    warn,
                    log_events::DATA_DIR_PERMISSIVE,
                    path = parent.display().to_string(),
                    mode = format!("{:04o}", mode & 0o7777),
                );
            }
        } else {
            // A data dir this process just created and cannot keep private
            // must stop startup: an ignored failure here silently exposes
            // the database to every local user.
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
                .map_err(|error| fault(&error))?;
        }
    }
    #[cfg(not(unix))]
    let _ = (ctx, existed);
    Ok(())
}

pub(crate) fn runtime_resources(config: Config) -> Fallible<Resources> {
    let section: ServerSection = config.section("server")?;
    let path = Path::new(&section.data_dir).join("timbre.db");
    let http = timbre_edge_http::HttpConfig::from_config(&config)?;
    let tls = timbre_edge_tls::TlsConfig::from_config(&config, &section.data_dir)?;
    Resources::new()
        .with(Arc::new(config))?
        .with(Arc::new(http))?
        .with(Arc::new(tls))?
        .with(Arc::new(SharedDatabase::new(path, prepare_data_dir)))
}

#[expect(
    clippy::too_many_arguments,
    reason = "CLI dispatch bundles startup resources, diagnostics fallback settings, and audit state"
)]
fn run_cli_command(
    registry: Registry,
    logger: Logger,
    resources: Resources,
    args: &[String],
    diag_cmd: bool,
    filter: LogFilter,
    data_dir: &str,
    stderr_logs: bool,
    loaded_config_audit: Option<&(PathBuf, bool, Option<String>)>,
    config_source: &str,
) -> Fallible<ExitCode> {
    let mut kernel =
        registry.finish_with_resources(logger, Arc::new(ThreadRuntime::new()), resources);
    if let Err(failure) = kernel.check_config() {
        if !diag_cmd {
            return Ok(fatal(&CONFIG_FAILED, &*failure));
        }
        let Some(fallback) = diagnostic_fallback_kernel(&*failure, filter, data_dir, stderr_logs)
        else {
            return Ok(fatal(&CONFIG_FAILED, &*failure));
        };
        kernel = fallback;
    }
    let ctx = Ctx::root(&kernel).for_cli();
    logging::audit_loaded_config(&ctx, loaded_config_audit, config_source);
    let dispatched = timbre_kernel::block_on(commands::dispatch(&ctx, &kernel, args));
    let outcome = commands::classify(&ctx, dispatched);
    kernel.flush_log();
    match outcome {
        commands::Outcome::Success => Ok(ExitCode::SUCCESS),
        commands::Outcome::Usage => Ok(ExitCode::from(2)),
        commands::Outcome::Reported => Ok(ExitCode::FAILURE),
        commands::Outcome::Failed(failure) => Err(failure),
    }
}

fn load_initial_config(
    config_path: Option<&Path>,
    args: &[String],
    diag_cmd: bool,
) -> Result<(Config, Option<String>), ExitCode> {
    let help_flag = args
        .iter()
        .any(|arg| matches!(arg.as_str(), "-h" | "--help"));
    let init_cmd = args.first().is_some_and(|first| first == "init");
    if (init_cmd || help_flag)
        && config_path.is_none()
        && std::env::var_os(timbre_edge_config::CONFIG_ENV).is_none()
    {
        return Ok((Config::empty(), None));
    }
    match Config::load(config_path) {
        Ok(config) => Ok((config, None)),
        Err(failure) if diag_cmd => Ok((Config::empty(), Some(failure_detail_text(&*failure)))),
        Err(failure) => Err(fatal(&CONFIG_FAILED, &*failure)),
    }
}

fn build_initial_resources(
    config: Config,
    mut config_error: Option<String>,
    diag_cmd: bool,
) -> Result<Resources, ExitCode> {
    let resources = match runtime_resources(config) {
        Ok(resources) => resources,
        Err(failure) if diag_cmd => {
            config_error = Some(failure_detail_text(&*failure));
            runtime_resources(Config::empty()).map_err(|err| fatal(&CONFIG_FAILED, &*err))?
        }
        Err(failure) => return Err(fatal(&CONFIG_FAILED, &*failure)),
    };
    match config_error {
        Some(err) => resources
            .with(Arc::new(ConfigDiagnosticError(err)))
            .map_err(|failure| fatal(&CONFIG_FAILED, &*failure)),
        None => Ok(resources),
    }
}

fn diagnostic_fallback_kernel(
    failure: &dyn Failure,
    filter: LogFilter,
    data_dir: &str,
    stderr_logs: bool,
) -> Option<Arc<timbre_kernel::Kernel>> {
    let err_text = failure_detail_text(failure);
    let resources = runtime_resources(Config::empty())
        .and_then(|r| r.with(Arc::new(ConfigDiagnosticError(err_text))))
        .ok()?;
    let mut registry = modules::registry().ok()?;
    commands::register(&mut registry).ok()?;
    let (logger, _) = logging::build_logger(filter, data_dir, false, stderr_logs);
    Some(registry.finish_with_resources(logger, Arc::new(ThreadRuntime::new()), resources))
}
