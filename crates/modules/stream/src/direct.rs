//! Direct file asset opening, strong validator generation, and range-bounded reads.

use std::borrow::Cow;
use std::fs::{File, Metadata};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use timbre_kernel::catalog::OpenedMedia;
use timbre_kernel::http::Chunks;
use timbre_kernel::media::{Asset, AssetMeta, AssetValidator, Outcome, RangeAsk};
use timbre_kernel::{Ctx, Fallible};

use crate::cache::{CachedTrackMeta, StreamCache};
use crate::config::DIRECT_CHUNK_BYTES;
use crate::failures::StreamFailure;
use crate::ledger::Ledger;
use crate::permits::{PermitGuard, PermitPool, permit_key, principal_user};
use crate::pull::{PullStep, StepProducer, StepStream};

/// Opened, verified library track ready for direct delivery.
pub(crate) struct DirectAsset {
    ctx: Ctx,
    /// Wrapped in `Mutex` only to satisfy `Asset: Sync`; consumed exclusively in `deliver`.
    file: Mutex<File>,
    meta: AssetMeta,
    ledger: Ledger,
    permit: Arc<PermitGuard>,
}

impl DirectAsset {
    pub(crate) fn from_opened(
        ctx: Ctx,
        started: Instant,
        opened: OpenedMedia,
        fs_meta: &Metadata,
        track_id: String,
        user: Option<String>,
        permit: Arc<PermitGuard>,
    ) -> Self {
        let size = fs_meta.len();
        let modified = fs_meta.modified().unwrap_or(UNIX_EPOCH);
        let validator = build_validator(fs_meta, size, modified);
        let mime = direct_mime(&opened.source.container, &opened.source.codec);
        let bitrate = opened.source.bitrate_kbps.unwrap_or(0);
        let codec = opened.source.codec.clone();
        let meta = AssetMeta {
            size,
            modified: Some(modified),
            validator,
            mime: Cow::Borrowed(mime),
            container: opened.source.container,
            codec: opened.source.codec,
        };
        let ledger = Ledger::for_direct(ctx.clone(), started, track_id, user, codec, bitrate);
        Self {
            ctx,
            file: Mutex::new(opened.file),
            meta,
            ledger,
            permit,
        }
    }

    /// Wrap an already-validated disk file from the bounded stream cache for
    /// full RFC 9110 `Range` delivery.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors `from_opened` with explicit cache metadata and permit"
    )]
    pub(crate) fn from_cached(
        ctx: Ctx,
        started: Instant,
        file: File,
        fs_meta: &Metadata,
        cache_meta: CachedTrackMeta,
        track_id: String,
        user: Option<String>,
        permit: Arc<PermitGuard>,
    ) -> Self {
        let size = fs_meta.len();
        let modified = fs_meta.modified().unwrap_or(UNIX_EPOCH);
        let validator = build_validator(fs_meta, size, modified);
        let bitrate = cache_meta.bitrate_kbps.unwrap_or(0);
        let ledger = Ledger::for_cached(
            ctx.clone(),
            started,
            track_id,
            user,
            cache_meta.codec.clone(),
            bitrate,
        );
        let meta = AssetMeta {
            size,
            // Cached remote bytes keep remote HTTP semantics (strong `ETag`, no
            // disk-cache `Last-Modified` that could be confused with a local file).
            modified: None,
            validator,
            mime: Cow::Owned(cache_meta.content_type),
            container: cache_meta.container,
            codec: cache_meta.codec,
        };
        Self {
            ctx,
            file: Mutex::new(file),
            meta,
            ledger,
            permit,
        }
    }
}

/// Open a remote track directly from the bounded disk stream cache when present.
pub(crate) async fn open_cached(
    ctx: &Ctx,
    stream_cache: &Arc<StreamCache>,
    direct_pool: &Arc<PermitPool>,
    track_id: &str,
) -> Fallible<Option<Box<dyn Asset>>> {
    if !stream_cache.is_enabled() || ctx.principal().is_none() {
        return Ok(None);
    }
    let started = Instant::now();
    let cache = Arc::clone(stream_cache);
    let work_ctx = ctx.clone();
    let tid = track_id.to_owned();
    let Some((file, fs_meta, cache_meta)) = ctx
        .blocking(move || cache.open_cached(&work_ctx, &tid))
        .await?
    else {
        return Ok(None);
    };
    let key = permit_key(ctx);
    let user = principal_user(ctx);
    let permit = direct_pool.acquire(ctx, &key)?;
    let asset = DirectAsset::from_cached(
        ctx.clone(),
        started,
        file,
        &fs_meta,
        cache_meta,
        track_id.to_owned(),
        user,
        permit,
    );
    Ok(Some(Box::new(asset) as Box<dyn Asset>))
}

impl Asset for DirectAsset {
    fn meta(&self) -> &AssetMeta {
        &self.meta
    }

    fn deliver(
        mut self: Box<Self>,
        outcome: Outcome,
        asked: RangeAsk,
        client: Option<&str>,
    ) -> Option<Pin<Box<dyn Chunks + Send + Sync>>> {
        match outcome {
            Outcome::NotModified | Outcome::Unsatisfiable | Outcome::HeadOnly => {
                self.ledger.set_delivery(outcome, asked, client, Some(0));
                self.ledger.mark_done();
                None
            }
            Outcome::Full => {
                let remaining = self.meta.size;
                self.ledger
                    .set_delivery(outcome, asked, client, Some(remaining));
                if remaining == 0 {
                    self.ledger.mark_done();
                    return None;
                }
                let file = self
                    .file
                    .into_inner()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let producer = DirectProducer {
                    file,
                    start_offset: 0,
                    sought: true,
                    remaining,
                };
                Some(Box::pin(StepStream::new(
                    self.ctx,
                    producer,
                    self.ledger,
                    self.permit,
                )))
            }
            Outcome::Partial(span) => {
                let remaining = span.len();
                self.ledger
                    .set_delivery(outcome, asked, client, Some(remaining));
                let file = self
                    .file
                    .into_inner()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let producer = DirectProducer {
                    file,
                    start_offset: span.start(),
                    sought: span.start() == 0,
                    remaining,
                };
                Some(Box::pin(StepStream::new(
                    self.ctx,
                    producer,
                    self.ledger,
                    self.permit,
                )))
            }
        }
    }
}

struct DirectProducer {
    file: File,
    start_offset: u64,
    sought: bool,
    remaining: u64,
}

impl StepProducer for DirectProducer {
    fn next_step(&mut self, _ctx: &Ctx) -> Fallible<PullStep> {
        if self.remaining == 0 {
            return Ok(PullStep {
                bytes: Vec::new(),
                eof: true,
            });
        }
        if !self.sought {
            self.file
                .seek(SeekFrom::Start(self.start_offset))
                .map_err(|e| StreamFailure::Io(e).boxed())?;
            self.sought = true;
        }
        let want = usize::try_from(self.remaining)
            .unwrap_or(DIRECT_CHUNK_BYTES)
            .min(DIRECT_CHUNK_BYTES);
        let mut buf = vec![0u8; want];
        let n = loop {
            match self.file.read(&mut buf) {
                Ok(count) => break count,
                Err(err) if err.kind() == ErrorKind::Interrupted => {}
                Err(err) => return Err(StreamFailure::Io(err).boxed()),
            }
        };
        if n == 0 {
            // File shrank below the size promised by Content-Length; never pad.
            return Err(StreamFailure::Truncated.boxed());
        }
        buf.truncate(n);
        let read_u64 = u64::try_from(n).unwrap_or(0);
        self.remaining = self.remaining.saturating_sub(read_u64);
        Ok(PullStep {
            bytes: buf,
            eof: self.remaining == 0,
        })
    }
}

/// Build an opaque 128-bit SHA-256 strong validator from filesystem metadata so
/// raw Unix device/inode/ctime fields are never exposed on the wire.
fn build_validator(meta: &Metadata, size: u64, modified: SystemTime) -> AssetValidator {
    let (sign, secs, nanos) = match modified.duration_since(UNIX_EPOCH) {
        Ok(d) => (1u8, d.as_secs(), d.subsec_nanos()),
        Err(err) => {
            let d = err.duration();
            (0u8, d.as_secs(), d.subsec_nanos())
        }
    };
    let mut raw = Vec::with_capacity(80);
    raw.extend_from_slice(b"timbre-media-v1");
    raw.extend_from_slice(&size.to_le_bytes());
    raw.push(sign);
    raw.extend_from_slice(&secs.to_le_bytes());
    raw.extend_from_slice(&nanos.to_le_bytes());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        raw.extend_from_slice(&meta.dev().to_le_bytes());
        raw.extend_from_slice(&meta.ino().to_le_bytes());
        raw.extend_from_slice(&meta.ctime().to_le_bytes());
        raw.extend_from_slice(&meta.ctime_nsec().to_le_bytes());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        raw.extend_from_slice(&meta.creation_time().to_le_bytes());
        raw.extend_from_slice(&meta.last_write_time().to_le_bytes());
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = meta;
    }
    let digest = timbre_edge_crypto::sha256(&raw);
    AssetValidator::from_bytes(digest.as_bytes().get(..16).unwrap_or(digest.as_bytes()))
}

/// Wire MIME type for a direct-served stored audio track.
pub(crate) fn direct_mime(container: &str, codec: &str) -> &'static str {
    match container.to_ascii_lowercase().as_str() {
        "flac" => "audio/flac",
        "mp3" | "mpeg" => "audio/mpeg",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "mp4" | "m4a" | "isomp4" => "audio/mp4",
        "wav" | "wave" | "riff" => "audio/wav",
        "aiff" | "aif" => "audio/aiff",
        "aac" | "adts" => "audio/aac",
        "webm" | "mkv" | "mka" => "audio/webm",
        "caf" => "audio/x-caf",
        "wavpack" => "audio/x-wavpack",
        "ape" => "audio/x-ape",
        _ => match codec.to_ascii_lowercase().as_str() {
            "flac" => "audio/flac",
            "mp3" => "audio/mpeg",
            "opus" | "vorbis" => "audio/ogg",
            "aac" | "alac" => "audio/mp4",
            "wavpack" => "audio/x-wavpack",
            "ape" => "audio/x-ape",
            _ => "application/octet-stream",
        },
    }
}
