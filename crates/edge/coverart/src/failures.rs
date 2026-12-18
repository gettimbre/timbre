//! Failure codes for cover art enrichment.

use timbre_kernel::{Failure, FailureCode};

/// An upstream returned an invalid, non-HTTPS, or disallowed artwork URL.
pub const INVALID_URL: FailureCode = FailureCode::new("coverart.invalid_url");
/// Downloaded artwork failed MIME, byte-size, dimension, or decode checks.
pub const IMAGE_REJECTED: FailureCode = FailureCode::new("coverart.image_rejected");
/// An upstream API or CDN call failed due to network, HTTP, or parse error.
pub const UPSTREAM_FAILED: FailureCode = FailureCode::new("coverart.upstream_failed");
/// An upstream API returned a rate-limit or quota exhaustion response.
pub const RATE_LIMITED: FailureCode = FailureCode::new("coverart.rate_limited");
/// The async runtime needed for blocking CLI execution could not start.
pub const RUNTIME_FAILED: FailureCode = FailureCode::new("coverart.runtime_failed");

/// Typed errors raised by the cover art resolver edge crate.
#[derive(Debug)]
pub enum CoverArtFailure {
    /// Upstream returned an unusable or disallowed URL.
    InvalidUrl(String),
    /// Downloaded image failed validation.
    ImageRejected(String),
    /// Upstream API request failed.
    UpstreamFailed(String),
    /// Upstream throttled requests.
    RateLimited(String),
    /// Local async runtime creation failed.
    RuntimeFailed(String),
}

impl CoverArtFailure {
    /// Box this failure as a kernel `Failure` trait object.
    pub fn boxed(self) -> Box<dyn Failure> {
        Box::new(self)
    }
}

impl Failure for CoverArtFailure {
    fn code(&self) -> FailureCode {
        match self {
            Self::InvalidUrl(_) => INVALID_URL,
            Self::ImageRejected(_) => IMAGE_REJECTED,
            Self::UpstreamFailed(_) => UPSTREAM_FAILED,
            Self::RateLimited(_) => RATE_LIMITED,
            Self::RuntimeFailed(_) => RUNTIME_FAILED,
        }
    }

    fn status(&self) -> u16 {
        match self {
            Self::InvalidUrl(_) | Self::ImageRejected(_) | Self::UpstreamFailed(_) => 502,
            Self::RateLimited(_) => 429,
            Self::RuntimeFailed(_) => 500,
        }
    }

    fn public_message(&self) -> &str {
        match self {
            Self::InvalidUrl(_) => "Upstream artwork URL was rejected.",
            Self::ImageRejected(_) => "Upstream artwork image failed validation.",
            Self::UpstreamFailed(_) => "Cover art upstream request failed.",
            Self::RateLimited(_) => "Cover art upstream is rate-limited.",
            Self::RuntimeFailed(_) => "Cover art resolver runtime failed.",
        }
    }
}
