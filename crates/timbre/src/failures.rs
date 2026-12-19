//! The binary's own failure codes.

use crate::log_events;
use std::process::ExitCode;
use std::sync::Arc;
use timbre_kernel::{
    Ctx, Failure, FailureCode, LogEvent, LogFilter, Logger, Registry, ThreadRuntime, log,
};

/// The async executor could not start; the server does not run.
pub(crate) const RUNTIME_FAILED: FailureCode = FailureCode::new("timbre.runtime_failed");
/// `[server].data_dir` could not be created or kept owner-only; startup stops.
pub(crate) const DATA_DIR_FAILED: FailureCode = FailureCode::new("timbre.data_dir_failed");
/// `timbre init` could not create the starter configuration or admin setup.
pub(crate) const INIT_FAILED: FailureCode = FailureCode::new("timbre.init_failed");
/// A usage error whose `timbre.usage` line the handler already logged; exit 2.
pub(crate) const USAGE: FailureCode = FailureCode::new("timbre.usage");
/// A failed command whose explanatory line the handler already logged;
/// exit 1 without a second `timbre.command_failed` line.
pub(crate) const REPORTED: FailureCode = FailureCode::new("timbre.reported");

/// Failures the binary itself raises.
#[derive(Debug)]
pub(crate) enum TimbreFailure {
    /// The async executor could not start; `main` logs the operating
    /// system's reason beside this code, since the failure carries none.
    Runtime,
    /// The data directory could not be created or made owner-only;
    /// `reason` names the path and the operating system's complaint.
    DataDir {
        /// The failed directory and error.
        reason: String,
    },
    /// `timbre init` could not write its config or complete optional setup.
    Init {
        /// Human-readable cause recorded in logs.
        reason: String,
    },
    /// An unusable command line; the `timbre.usage` line is already logged.
    Usage,
    /// A failure already reported by the code raising this one; the exit
    /// is 1 and no further line belongs to it.
    Reported,
}

impl Failure for TimbreFailure {
    fn code(&self) -> FailureCode {
        match self {
            Self::Runtime => RUNTIME_FAILED,
            Self::DataDir { .. } => DATA_DIR_FAILED,
            Self::Init { .. } => INIT_FAILED,
            Self::Usage => USAGE,
            Self::Reported => REPORTED,
        }
    }

    fn status(&self) -> u16 {
        match self {
            Self::Usage => 400,
            Self::Runtime | Self::DataDir { .. } | Self::Init { .. } | Self::Reported => 500,
        }
    }

    fn public_message(&self) -> &'static str {
        match self {
            Self::Runtime => "The server failed to start its runtime.",
            Self::DataDir { .. } | Self::Reported => "The server failed to start.",
            Self::Init { .. } => "Initialization failed.",
            Self::Usage => "The command line is not usable.",
        }
    }

    fn diagnostic_detail(&self) -> Option<String> {
        match self {
            Self::DataDir { reason } | Self::Init { reason } => Some(reason.clone()),
            Self::Runtime | Self::Usage | Self::Reported => None,
        }
    }
}

/// Report a startup or command failure with the default logger and exit 1.
pub(crate) fn fatal(event: &LogEvent, failure: &dyn Failure) -> ExitCode {
    let kernel = Registry::new().finish(
        Logger::stdout(LogFilter::default()),
        Arc::new(ThreadRuntime::new()),
    );
    let detail = failure.diagnostic_detail();
    if let Some(detail) = detail.as_deref() {
        log!(
            Ctx::root(&kernel),
            error,
            *event,
            code = failure.code().as_str(),
            message = failure.public_message(),
            detail = detail
        );
    } else {
        log!(
            Ctx::root(&kernel),
            error,
            *event,
            code = failure.code().as_str(),
            message = failure.public_message()
        );
    }
    kernel.flush_log();
    ExitCode::FAILURE
}

/// The command line itself is unusable: report it like the usage block,
/// exit 2, with the queue drained before the process leaves.
pub(crate) fn fatal_usage(reason: &str) -> ExitCode {
    let kernel = Registry::new().finish(
        Logger::stdout(LogFilter::default()),
        Arc::new(ThreadRuntime::new()),
    );
    log!(
        Ctx::root(&kernel),
        error,
        log_events::USAGE,
        reason = reason
    );
    kernel.flush_log();
    ExitCode::from(2)
}

pub(crate) fn fatal_with(event: &LogEvent, raw: &str, code: FailureCode) -> ExitCode {
    let kernel = Registry::new().finish(
        Logger::stdout(LogFilter::default()),
        Arc::new(ThreadRuntime::new()),
    );
    log!(
        Ctx::root(&kernel),
        error,
        *event,
        value = raw,
        code = code.as_str()
    );
    kernel.flush_log();
    ExitCode::FAILURE
}

/// The async executor could not start: report the operating system's reason.
pub(crate) fn fatal_runtime(cause: &std::io::Error) -> ExitCode {
    let failure = TimbreFailure::Runtime;
    let reason = cause.to_string();
    let kernel = Registry::new().finish(
        Logger::stdout(LogFilter::default()),
        Arc::new(ThreadRuntime::new()),
    );
    log!(
        Ctx::root(&kernel),
        error,
        log_events::RUNTIME_FAILED,
        code = failure.code().as_str(),
        message = failure.public_message(),
        reason = reason.as_str()
    );
    kernel.flush_log();
    ExitCode::FAILURE
}
