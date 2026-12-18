//! Failure codes returned by the stream module.

use timbre_kernel::{Failure, FailureCode};

/// The stream module was invoked before configuration ran.
pub const NOT_CONFIGURED: FailureCode = FailureCode::new("stream.not_configured");
/// The `[stream]` configuration section has invalid bounds.
pub const INVALID_CONFIG: FailureCode = FailureCode::new("stream.invalid_config");
/// The catalog port required to resolve tracks is not registered.
pub const CATALOG_UNAVAILABLE: FailureCode = FailureCode::new("stream.catalog_unavailable");
/// Global or per-user concurrency permit cap was reached.
pub const OVERLOADED: FailureCode = FailureCode::new("stream.overloaded");
/// Reading a media file failed with an I/O error.
pub const IO: FailureCode = FailureCode::new("stream.io");
/// A direct-served file ended before delivering its declared byte count.
pub const TRUNCATED: FailureCode = FailureCode::new("stream.truncated");
/// Track requires client-side DRM playback.
pub const CLIENT_DRM: FailureCode = FailureCode::new("stream.client_drm");
/// The external providers port required to resolve remote tracks is absent.
pub const PROVIDERS_UNAVAILABLE: FailureCode = FailureCode::new("stream.providers_unavailable");
/// Transcoding remote provider tracks is not supported in this release.
pub const REMOTE_TRANSCODE_UNSUPPORTED: FailureCode =
    FailureCode::new("stream.remote_transcode_unsupported");
/// Authenticated user principal is required to stream remote provider tracks.
pub const UNAUTHENTICATED: FailureCode = FailureCode::new("stream.unauthenticated");
/// Track identifier is malformed.
pub const INVALID_TRACK: FailureCode = FailureCode::new("stream.invalid_track");

#[derive(Debug)]
pub(crate) enum StreamFailure {
    NotConfigured,
    InvalidConfig,
    CatalogUnavailable,
    ProvidersUnavailable,
    Overloaded,
    Io(std::io::Error),
    Truncated,
    ClientDrm,
    RemoteTranscodeUnsupported,
    Unauthenticated,
    InvalidTrack,
}

impl StreamFailure {
    pub(crate) fn boxed(self) -> Box<dyn Failure> {
        Box::new(self)
    }
}

impl Failure for StreamFailure {
    fn code(&self) -> FailureCode {
        match self {
            Self::NotConfigured => NOT_CONFIGURED,
            Self::InvalidConfig => INVALID_CONFIG,
            Self::CatalogUnavailable => CATALOG_UNAVAILABLE,
            Self::ProvidersUnavailable => PROVIDERS_UNAVAILABLE,
            Self::Overloaded => OVERLOADED,
            Self::Io(_) => IO,
            Self::Truncated => TRUNCATED,
            Self::ClientDrm => CLIENT_DRM,
            Self::RemoteTranscodeUnsupported => REMOTE_TRANSCODE_UNSUPPORTED,
            Self::Unauthenticated => UNAUTHENTICATED,
            Self::InvalidTrack => INVALID_TRACK,
        }
    }

    fn status(&self) -> u16 {
        match self {
            Self::InvalidConfig | Self::Io(_) | Self::Truncated => 500,
            Self::NotConfigured
            | Self::CatalogUnavailable
            | Self::ProvidersUnavailable
            | Self::Overloaded => 503,
            Self::ClientDrm => 409,
            Self::RemoteTranscodeUnsupported => 501,
            Self::Unauthenticated => 401,
            Self::InvalidTrack => 400,
        }
    }

    fn public_message(&self) -> &str {
        match self {
            Self::NotConfigured => "Audio streaming is not configured.",
            Self::InvalidConfig => "Audio streaming configuration is invalid.",
            Self::CatalogUnavailable => "The music catalog is currently unavailable.",
            Self::ProvidersUnavailable => "External music providers are currently unavailable.",
            Self::Overloaded => "Too many active audio streams; try again shortly.",
            Self::Io(error) => {
                let _ = error.kind();
                "The audio file could not be read."
            }
            Self::Truncated => "The audio file changed while streaming.",
            Self::ClientDrm => {
                "This track requires client-side DRM playback and cannot be streamed from the server."
            }
            Self::RemoteTranscodeUnsupported => {
                "Transcoding external provider tracks is not supported."
            }
            Self::Unauthenticated => "Authentication is required to stream remote tracks.",
            Self::InvalidTrack => "Invalid track identifier.",
        }
    }

    fn reason(&self) -> Option<&str> {
        match self {
            Self::ClientDrm => Some("client_drm"),
            Self::Overloaded => Some("overloaded"),
            Self::Truncated => Some("stream_truncated"),
            Self::Io(_) => Some("io_error"),
            Self::ProvidersUnavailable => Some("providers_unavailable"),
            Self::RemoteTranscodeUnsupported => Some("remote_transcode_unsupported"),
            Self::NotConfigured
            | Self::InvalidConfig
            | Self::CatalogUnavailable
            | Self::Unauthenticated
            | Self::InvalidTrack => None,
        }
    }
}
