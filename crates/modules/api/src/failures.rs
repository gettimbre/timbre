//! Failures emitted by the `api` module.

use timbre_kernel::{Failure, FailureCode};

/// The module was invoked before startup configuration completed.
pub const NOT_CONFIGURED: FailureCode = FailureCode::new("api.not_configured");
/// A `[api]` configuration setting is out of range or invalid.
pub const INVALID_CONFIG: FailureCode = FailureCode::new("api.invalid_config");
/// A domain port required by this endpoint is not registered on this server.
pub const UNAVAILABLE: FailureCode = FailureCode::new("api.unavailable");
/// The requested resource or artwork was not found.
pub const NOT_FOUND: FailureCode = FailureCode::new("api.not_found");
/// Reading a cached artwork file failed or exceeded the byte cap.
pub const MEDIA_IO: FailureCode = FailureCode::new("api.media_io");
/// Cover-art processing concurrency limit reached.
pub const BUSY: FailureCode = FailureCode::new("api.busy");
/// Request payload exceeded the endpoint's maximum byte limit.
pub const PAYLOAD_TOO_LARGE: FailureCode = FailureCode::new("api.payload_too_large");
/// Client exceeded the endpoint's rate limit.
pub const RATE_LIMITED: FailureCode = FailureCode::new("api.rate_limited");

/// Failure enum for the `api` module.
#[derive(Debug)]
pub enum ApiFailure {
    /// Startup configuration has not completed yet.
    NotConfigured,
    /// A `[api]` config option is invalid; the message names it.
    InvalidConfig(&'static str),
    /// A required optional kernel port is absent.
    Unavailable(&'static str),
    /// The requested resource was not found.
    NotFound(&'static str),
    /// Reading a cached artwork file failed.
    MediaIo(&'static str),
    /// Cover-art worker concurrency cap reached.
    Busy,
    /// Request body exceeded the allowed byte ceiling.
    PayloadTooLarge(&'static str),
    /// Endpoint rate limit exceeded.
    RateLimited(&'static str),
}

impl ApiFailure {
    /// Box this failure for kernel return types.
    #[must_use]
    pub fn boxed(self) -> Box<dyn Failure> {
        Box::new(self)
    }
}

impl Failure for ApiFailure {
    fn code(&self) -> FailureCode {
        match self {
            Self::NotConfigured => NOT_CONFIGURED,
            Self::InvalidConfig(_) => INVALID_CONFIG,
            Self::Unavailable(_) => UNAVAILABLE,
            Self::NotFound(_) => NOT_FOUND,
            Self::MediaIo(_) => MEDIA_IO,
            Self::Busy => BUSY,
            Self::PayloadTooLarge(_) => PAYLOAD_TOO_LARGE,
            Self::RateLimited(_) => RATE_LIMITED,
        }
    }

    fn status(&self) -> u16 {
        match self {
            Self::NotConfigured | Self::InvalidConfig(_) | Self::MediaIo(_) => 500,
            Self::Unavailable(_) => 501,
            Self::NotFound(_) => 404,
            Self::Busy => 503,
            Self::PayloadTooLarge(_) => 413,
            Self::RateLimited(_) => 429,
        }
    }

    fn public_message(&self) -> &str {
        match self {
            Self::NotConfigured => "The api module is not configured.",
            Self::InvalidConfig(msg)
            | Self::Unavailable(msg)
            | Self::NotFound(msg)
            | Self::MediaIo(msg)
            | Self::PayloadTooLarge(msg)
            | Self::RateLimited(msg) => msg,
            Self::Busy => "Cover art service is temporarily busy.",
        }
    }

    fn reason(&self) -> Option<&str> {
        match self {
            Self::PayloadTooLarge(_) => Some("payload_too_large"),
            Self::RateLimited(_) => Some("rate_limited"),
            Self::Busy => Some("busy"),
            Self::Unavailable(_) => Some("unavailable"),
            Self::NotFound(_) => Some("not_found"),
            Self::NotConfigured | Self::InvalidConfig(_) | Self::MediaIo(_) => None,
        }
    }
}
