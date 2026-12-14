//! The updates module's failures.

use timbre_kernel::{Failure, FailureCode};

/// An update command needs a config file it was not given.
pub const NO_CONFIG_FILE: FailureCode = FailureCode::new("updates.no_config_file");

/// What went wrong in the updates module.
#[derive(Debug)]
pub enum UpdatesFailure {
    /// See [`NO_CONFIG_FILE`].
    NoConfigFile,
}

impl UpdatesFailure {
    /// Box this failure for `Fallible`.
    #[must_use]
    pub fn boxed(self) -> Box<dyn Failure> {
        Box::new(self)
    }
}

impl Failure for UpdatesFailure {
    fn code(&self) -> FailureCode {
        match self {
            Self::NoConfigFile => NO_CONFIG_FILE,
        }
    }

    fn status(&self) -> u16 {
        500
    }

    fn public_message(&self) -> &'static str {
        match self {
            Self::NoConfigFile => "The plugins are pinned in a config file this run did not load.",
        }
    }
}
