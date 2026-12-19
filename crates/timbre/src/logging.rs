//! Rolling server log file setup (`<data_dir>/logs/server.log`,
//! 5 MiB x 3 generations), log filter resolution, and loaded-config auditing.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use timbre_edge_config::{Config, LogSection};
use timbre_kernel::{
    Ctx, DEFAULT_LOG_MAX_BYTES, DEFAULT_LOG_MAX_FILES, FailureCode, Format, LogFilter, LogValue,
    Logger, RollingLogFile, log,
};

/// File name of the rolling server log under `<data_dir>/logs/`.
pub(crate) const SERVER_LOG_FILE: &str = "server.log";
/// Legacy server log file name checked by `timbre logs` when `server.log` is absent.
pub(crate) const LEGACY_SERVER_LOG_FILE: &str = "timbre-server.log";

/// Build the process logger, attaching a rolling sanitized JSON log file under
/// `<data_dir>/logs/server.log` when running `timbre serve` (or when the logs
/// directory already exists for maintenance commands).
///
/// When `json_cli` is true (`--json` on a CLI command), diagnostic logs route
/// to stderr so stdout remains pure machine-readable JSON.
pub(crate) fn build_logger(
    filter: LogFilter,
    data_dir: &str,
    serving: bool,
    json_cli: bool,
) -> (Logger, Option<String>) {
    let (file_sink, warning) = if serving {
        open_server_log(data_dir)
    } else {
        (None, None)
    };
    let primary: Box<dyn Write + Send> = if json_cli {
        Box::new(std::io::stderr())
    } else {
        Box::new(std::io::stdout())
    };
    let format = if !json_cli && std::io::stdout().is_terminal() {
        Format::Pretty
    } else {
        Format::Json
    };
    let logger = Logger::with_file_sink(
        filter,
        format,
        primary,
        file_sink,
        std::time::SystemTime::now,
    );
    (logger, warning)
}

/// Open `<data_dir>/logs/server.log` as a rolling log sink.
///
/// Failures are returned as a warning message rather than aborting startup so
/// read-only container setups keep logging to stdout.
pub(crate) fn open_server_log(data_dir: &str) -> (Option<Box<dyn Write + Send>>, Option<String>) {
    let path = Path::new(data_dir).join("logs").join(SERVER_LOG_FILE);
    match RollingLogFile::open(&path, DEFAULT_LOG_MAX_BYTES, DEFAULT_LOG_MAX_FILES) {
        Ok(file) => (Some(Box::new(file)), None),
        Err(error) => (None, Some(format!("{}: {error}", path.display()))),
    }
}

pub(crate) fn report_log_file_warning(ctx: &Ctx, warning: Option<&str>) {
    if let Some(reason) = warning {
        log!(
            ctx,
            warn,
            crate::log_events::LOG_FILE_FAILED,
            reason = reason
        );
    }
}

/// Record which configuration file was loaded and emit an unfiltered security
/// warning if the opened file handle was world-writable on Unix.
pub(crate) fn audit_loaded_config(
    ctx: &Ctx,
    loaded: Option<&(PathBuf, bool, Option<String>)>,
    source: &str,
) {
    let Some((path, world_writable, mode)) = loaded else {
        return;
    };
    let path_str = path.display().to_string();
    log!(
        ctx,
        info,
        crate::log_events::CONFIG_LOADED,
        source = source,
        path = path_str.as_str(),
    );
    if *world_writable {
        let mode_str = mode.as_deref().unwrap_or("unknown");
        ctx.log_security(
            &crate::log_events::CONFIG_PERMISSIVE,
            &[
                ("source", &source as &dyn LogValue),
                ("path", &path_str as &dyn LogValue),
                ("mode", &mode_str as &dyn LogValue),
            ],
        );
    }
}

/// The filter named by `TIMBRE_LOG`, else `[log].filter`, else the default;
/// on `Err` the raw value and the code that explain the rejection.
pub(crate) fn filter_from(config: &Config) -> Result<LogFilter, (String, FailureCode)> {
    let raw = match std::env::var("TIMBRE_LOG") {
        Err(std::env::VarError::NotPresent) => {
            let section: LogSection = config
                .section("log")
                .map_err(|failure| ("<log>".to_owned(), failure.code()))?;
            match section.filter {
                Some(filter) => filter,
                None => return Ok(LogFilter::default()),
            }
        }
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err((
                "<not unicode>".to_owned(),
                timbre_kernel::failures::LOG_FILTER_INVALID,
            ));
        }
        Ok(raw) => raw,
    };
    LogFilter::parse(&raw).map_err(|failure| (raw, failure.code()))
}
