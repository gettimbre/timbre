//! The config edge's failures.

use timbre_kernel::{Failure, FailureCode};

/// The config file or one of its sections is unusable.
pub const INVALID: FailureCode = FailureCode::new("config.invalid");

/// Failures raised while reading configuration.
#[derive(Debug)]
pub enum ConfigFailure {
    /// `file` is the path that was read; `line` and `col`, when present, locate
    /// where the problem is in it.
    Invalid {
        /// The offending file.
        file: String,
        /// One-based line of the problem, when the parser reported a span.
        line: Option<usize>,
        /// One-based column of the problem, when the parser reported a span.
        col: Option<usize>,
        /// What is wrong, in the parser's own words.
        reason: String,
    },
}

impl Failure for ConfigFailure {
    fn code(&self) -> FailureCode {
        INVALID
    }

    fn status(&self) -> u16 {
        // Bad configuration stops startup; nothing was served.
        500
    }

    fn public_message(&self) -> &'static str {
        "The server failed to start."
    }

    fn diagnostic_detail(&self) -> Option<String> {
        match self {
            Self::Invalid {
                file,
                line: Some(line),
                col: Some(col),
                reason,
            } => Some(format!("{file}:{line}:{col}: {reason}")),
            Self::Invalid {
                file,
                line: Some(line),
                col: None,
                reason,
            } => Some(format!("{file}:{line}: {reason}")),
            Self::Invalid {
                file,
                line: None,
                reason,
                ..
            } => Some(format!("{file}: {reason}")),
        }
    }
}
