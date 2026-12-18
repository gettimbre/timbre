//! Failure codes for external lyrics enrichment.

use timbre_kernel::{Failure, FailureCode};

/// An upstream lyrics API call failed due to network, HTTP, or parse error.
pub const UPSTREAM_FAILED: FailureCode = FailureCode::new("lyrics.upstream_failed");
/// An upstream lyrics API returned a rate-limit or anti-bot throttling signal.
pub const RATE_LIMITED: FailureCode = FailureCode::new("lyrics.rate_limited");
/// Returned LRC or plain lyrics failed structural or duration validation.
pub const INVALID_LRC: FailureCode = FailureCode::new("lyrics.invalid_lrc");
/// The async runtime needed for non-Tokio execution could not start.
pub const RUNTIME_FAILED: FailureCode = FailureCode::new("lyrics.runtime_failed");

/// Typed errors raised by the lyrics resolver edge crate.
#[derive(Debug)]
pub enum LyricsFailure {
    /// Upstream API request failed.
    UpstreamFailed(String),
    /// Upstream throttled requests.
    RateLimited(String),
    /// Lyrics payload failed validation.
    InvalidLrc(String),
    /// Local async runtime creation failed.
    RuntimeFailed(String),
}

impl LyricsFailure {
    /// Box this failure as a kernel `Failure` trait object.
    pub fn boxed(self) -> Box<dyn Failure> {
        Box::new(self)
    }
}

impl Failure for LyricsFailure {
    fn code(&self) -> FailureCode {
        match self {
            Self::UpstreamFailed(_) => UPSTREAM_FAILED,
            Self::RateLimited(_) => RATE_LIMITED,
            Self::InvalidLrc(_) => INVALID_LRC,
            Self::RuntimeFailed(_) => RUNTIME_FAILED,
        }
    }

    fn status(&self) -> u16 {
        match self {
            Self::UpstreamFailed(_) | Self::InvalidLrc(_) => 502,
            Self::RateLimited(_) => 429,
            Self::RuntimeFailed(_) => 500,
        }
    }

    fn public_message(&self) -> &str {
        match self {
            Self::UpstreamFailed(_) => "Lyrics upstream request failed.",
            Self::RateLimited(_) => "Lyrics upstream is rate-limited.",
            Self::InvalidLrc(_) => "Upstream lyrics failed validation.",
            Self::RuntimeFailed(_) => "Lyrics resolver runtime failed.",
        }
    }
}
