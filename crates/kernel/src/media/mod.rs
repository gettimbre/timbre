//! Protocol-independent audio delivery and transcode negotiation.

mod transcode;

pub use transcode::*;

use crate::http::Chunks;
use crate::providers::TimedStream;
use crate::{BoxFuture, Ctx, Fallible, Port};
use std::borrow::Cow;
use std::pin::Pin;
use std::time::{Duration, SystemTime};

/// An inclusive byte range `[start, end]` with a non-overflowing length.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ByteSpan {
    start: u64,
    end: u64,
}

impl ByteSpan {
    /// Build an inclusive byte range `[start, end]`, rejecting inverted bounds
    /// and the full `0..=u64::MAX` span whose byte count exceeds `u64::MAX`.
    #[must_use]
    pub const fn new(start: u64, end: u64) -> Option<Self> {
        if start > end || (start == 0 && end == u64::MAX) {
            return None;
        }
        Some(Self { start, end })
    }

    /// Inclusive first byte offset.
    #[must_use]
    pub const fn start(self) -> u64 {
        self.start
    }

    /// Inclusive last byte offset.
    #[must_use]
    pub const fn end(self) -> u64 {
        self.end
    }

    /// Number of bytes covered by the span (`end - start + 1`).
    #[must_use]
    pub const fn len(self) -> u64 {
        (self.end - self.start) + 1
    }

    /// A valid inclusive span always covers at least one byte.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        false
    }
}

/// Opaque strong version token for a stored media file.
///
/// Stored as lowercase ASCII hex with no quotes or control bytes so HTTP
/// adapters can quote it directly as a strong `ETag` and native protocols can
/// compare it as a cache key.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AssetValidator(String);

impl AssetValidator {
    /// Encode raw version bytes into a lowercase hex validator token.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Self {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(bytes.len().saturating_mul(2));
        for &byte in bytes {
            let hi = usize::from(byte >> 4);
            let lo = usize::from(byte & 0x0f);
            if let (Some(&a), Some(&b)) = (HEX.get(hi), HEX.get(lo)) {
                out.push(char::from(a));
                out.push(char::from(b));
            }
        }
        Self(out)
    }

    /// Raw lowercase hex token without quotes.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Metadata read from an opened direct-delivery audio source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetMeta {
    /// Live byte size read from the open file descriptor or remote locator.
    pub size: u64,
    /// Last modification timestamp when known (`None` for remote sources,
    /// omitting `Last-Modified` and skipping `If-Modified-Since` evaluation).
    pub modified: Option<SystemTime>,
    /// Strong file-version validator for conditional requests and `If-Range`.
    pub validator: AssetValidator,
    /// Media MIME type.
    pub mime: Cow<'static, str>,
    /// Canonical container identifier.
    pub container: String,
    /// Canonical audio codec identifier.
    pub codec: String,
}

/// How the caller decided to satisfy a direct-asset request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Deliver the entire file.
    Full,
    /// Deliver one inclusive byte span.
    Partial(ByteSpan),
    /// Conditional validator matched; deliver no body.
    NotModified,
    /// Requested byte range cannot be satisfied; deliver no body.
    Unsatisfiable,
    /// Caller asked for metadata only; deliver no body.
    HeadOnly,
}

impl Outcome {
    /// Stable lowercase label recorded in `stream.audio_served`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Partial(_) => "partial",
            Self::NotModified => "not_modified",
            Self::Unsatisfiable => "unsatisfiable",
            Self::HeadOnly => "head_only",
        }
    }
}

/// Summary of the byte range a caller asked for, for audit logging.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeAsk {
    /// No range was requested.
    None,
    /// One inclusive byte span was requested.
    Single(ByteSpan),
    /// Multiple disjoint ranges were requested (count capped to `u16::MAX`).
    Multi(u16),
    /// A range header was present but malformed or used an unknown unit.
    Invalid,
}

/// An opened, verified audio file ready for direct delivery.
///
/// Dropping an [`Asset`] without calling [`Asset::deliver`] records an error
/// outcome in the audio request log.
pub trait Asset: Send + Sync {
    /// Metadata captured from the opened file descriptor.
    fn meta(&self) -> &AssetMeta;

    /// Consume the asset under `outcome`, returning a byte stream for
    /// [`Outcome::Full`] and [`Outcome::Partial`], or `None` for bodyless
    /// outcomes while finalizing the audio request log.
    fn deliver(
        self: Box<Self>,
        outcome: Outcome,
        asked: RangeAsk,
        client: Option<&str>,
    ) -> Option<Pin<Box<dyn Chunks + Send + Sync>>>;
}

/// Opened audio stream returned by [`Media::open_stream`].
pub enum OpenedStream {
    /// Random-access byte source (local file or remote `Bytes` stream).
    Asset(Box<dyn Asset>),
    /// Time-seekable encoded audio stream (`offset_ms` -> `X-Timbre-Start-Ms`).
    Timed(TimedStream),
}

/// Lightweight stream probe returned by [`Media::head_stream`] for `HEAD`
/// requests without starting an upstream audio transfer.
pub enum StreamProbe {
    /// Random-access byte source metadata (`Asset` with no body read).
    Asset(Box<dyn Asset>),
    /// Time-seekable stream wire MIME type (`serve_timed_head`).
    Timed {
        /// Wire MIME type.
        mime: String,
    },
}

/// Audio streaming and transcode negotiation provided by the `stream` module.
pub trait Media: Port {
    /// Open and verify a catalog track for direct byte delivery.
    fn open(&self, ctx: &Ctx, track: &str) -> BoxFuture<Fallible<Box<dyn Asset>>>;

    /// Open a local or remote audio track (`Bytes` or `Timed` at `offset`).
    fn open_stream(
        &self,
        ctx: &Ctx,
        track: &str,
        offset: Duration,
    ) -> BoxFuture<Fallible<OpenedStream>> {
        let _ = offset;
        let fut = self.open(ctx, track);
        Box::pin(async move { Ok(OpenedStream::Asset(fut.await?)) })
    }

    /// Open a local or remote audio track directly from its own source,
    /// bypassing linked local copies, disk stream cache, and playback fallback.
    fn open_stream_direct(
        &self,
        ctx: &Ctx,
        track: &str,
        offset: Duration,
    ) -> BoxFuture<Fallible<OpenedStream>> {
        self.open_stream(ctx, track, offset)
    }

    /// Probe a local or remote audio track for `HEAD` without starting a remote
    /// audio stream or acquiring a remote read permit.
    fn head_stream(&self, ctx: &Ctx, track: &str) -> BoxFuture<Fallible<StreamProbe>> {
        let fut = self.open(ctx, track);
        Box::pin(async move { Ok(StreamProbe::Asset(fut.await?)) })
    }

    /// Probe a local or remote audio track directly from its own source,
    /// bypassing linked local copies, disk stream cache, and playback fallback.
    fn head_stream_direct(&self, ctx: &Ctx, track: &str) -> BoxFuture<Fallible<StreamProbe>> {
        self.head_stream(ctx, track)
    }

    /// Set up a streaming transcode (or `head_only` probe) for a catalog track.
    fn transcode(&self, ctx: &Ctx, req: TranscodeRequest) -> BoxFuture<Fallible<Transcoded>>;

    /// Decide whether `track` can play directly or should be transcoded for `caps`.
    fn decide(
        &self,
        ctx: &Ctx,
        track: &str,
        caps: ClientCapabilities,
    ) -> BoxFuture<Fallible<PlaybackDecision>>;
}

#[cfg(test)]
mod tests {
    use super::{AssetValidator, ByteSpan};

    #[test]
    fn byte_span_validates_bounds_and_avoids_len_overflow() {
        assert!(ByteSpan::new(5, 4).is_none());
        assert!(ByteSpan::new(0, u64::MAX).is_none());
        let single = ByteSpan::new(7, 7).expect("single byte");
        assert_eq!(single.start(), 7);
        assert_eq!(single.end(), 7);
        assert_eq!(single.len(), 1);
        let top = ByteSpan::new(1, u64::MAX).expect("max representable span");
        assert_eq!(top.len(), u64::MAX);
    }

    #[test]
    fn asset_validator_encodes_lowercase_hex() {
        let v = AssetValidator::from_bytes(&[0x00, 0xab, 0xff]);
        assert_eq!(v.as_str(), "00abff");
    }
}
