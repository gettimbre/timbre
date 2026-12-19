//! Streaming temp-file writer that tees full remote audio responses onto disk
//! and commits atomically on clean completion while cleaning up partial,
//! errored, or truncated transfers without ever interrupting playback.

use super::StreamCache;
use super::store::{CachedTrackMeta, now_ms};
use crate::log_events;
use std::fs::{self, File};
use std::io::{BufWriter, Write as _};
use std::path::PathBuf;
use std::sync::Arc;
use timbre_kernel::entity::EntityRef;
use timbre_kernel::identity::UserName;
use timbre_kernel::providers::Providers;
use timbre_kernel::{Ctx, log};

const WRITE_BUFFER_BYTES: usize = 64 * 1024;

/// Context passed when opening a remote stream so full responses can be teed
/// into the bounded disk cache under the originally requested track id.
#[derive(Clone)]
pub(crate) struct RemoteCacheTarget {
    pub(crate) cache: Arc<StreamCache>,
    pub(crate) user: String,
    pub(crate) track_id: String,
    pub(crate) resolved_source: String,
    pub(crate) is_preview: bool,
    pub(crate) full_duration_ms: Option<u64>,
}

impl RemoteCacheTarget {
    pub(crate) fn from_providers(
        stream_cache: &Arc<StreamCache>,
        providers: &dyn Providers,
        user: &UserName,
        orig_track: &EntityRef,
        served_track: &EntityRef,
        track_wire: String,
    ) -> Self {
        let resolved_source = served_track
            .source
            .provider()
            .map_or("remote", |p| p.as_str())
            .to_owned();
        let served_snap = providers.cached_snapshot(user, served_track);
        let orig_snap = if orig_track == served_track {
            served_snap.clone()
        } else {
            providers.cached_snapshot(user, orig_track)
        };
        let is_preview = served_snap
            .as_ref()
            .is_some_and(|item| item.snapshot.meta.preview.is_some_and(|p| p.is_preview));
        let full_duration_ms = orig_snap
            .as_ref()
            .and_then(|item| {
                item.snapshot
                    .meta
                    .preview
                    .and_then(|p| p.full_duration_ms)
                    .or(item.snapshot.duration_ms)
            })
            .or_else(|| {
                served_snap
                    .as_ref()
                    .and_then(|item| item.snapshot.duration_ms)
            });
        Self {
            cache: Arc::clone(stream_cache),
            user: user.as_str().to_owned(),
            track_id: track_wire,
            resolved_source,
            is_preview,
            full_duration_ms,
        }
    }

    pub(crate) fn start_bytes(
        &self,
        ctx: &Ctx,
        meta: &timbre_kernel::providers::SourceMeta,
    ) -> Option<TempStreamWriter> {
        let stream_ms = (!meta.duration.is_zero())
            .then(|| u64::try_from(meta.duration.as_millis()).unwrap_or(u64::MAX));
        let duration_ms = stream_ms.or(self.full_duration_ms).unwrap_or(0);
        self.cache.begin_write(
            ctx,
            CacheWriteSpec {
                user: self.user.clone(),
                track_id: self.track_id.clone(),
                codec: meta.codec.clone(),
                container: meta.container.clone(),
                content_type: meta.mime.clone(),
                duration_ms,
                resolved_source: self.resolved_source.clone(),
                expected_size: Some(meta.size),
                bitrate_kbps: meta.bitrate_kbps,
                sample_rate: meta.sample_rate,
                channels: meta.channels,
                is_preview: self.is_preview,
                stream_duration_ms: stream_ms,
                full_duration_ms: self.full_duration_ms,
            },
        )
    }

    pub(crate) fn start_timed(
        &self,
        ctx: &Ctx,
        timed: &timbre_kernel::providers::TimedStream,
    ) -> Option<TempStreamWriter> {
        // Never cache unbounded live streams (duration == None).
        let dur = timed.duration?;
        let stream_ms = u64::try_from(dur.as_millis()).unwrap_or(u64::MAX);
        let duration_ms = if stream_ms > 0 {
            stream_ms
        } else {
            self.full_duration_ms.unwrap_or(0)
        };
        self.cache.begin_write(
            ctx,
            CacheWriteSpec {
                user: self.user.clone(),
                track_id: self.track_id.clone(),
                codec: timed.codec.clone(),
                container: timed.container.clone(),
                content_type: timed.mime.clone(),
                duration_ms,
                resolved_source: self.resolved_source.clone(),
                expected_size: None,
                bitrate_kbps: None,
                sample_rate: None,
                channels: None,
                is_preview: self.is_preview,
                stream_duration_ms: Some(stream_ms),
                full_duration_ms: self.full_duration_ms,
            },
        )
    }
}

/// Metadata template captured before streaming starts; `size_bytes` and
/// `last_accessed_at` are filled in only when the full transfer finishes.
#[derive(Clone, Debug)]
pub(crate) struct CacheWriteSpec {
    pub(crate) user: String,
    pub(crate) track_id: String,
    pub(crate) codec: String,
    pub(crate) container: String,
    pub(crate) content_type: String,
    pub(crate) duration_ms: u64,
    pub(crate) resolved_source: String,
    pub(crate) expected_size: Option<u64>,
    pub(crate) bitrate_kbps: Option<u32>,
    pub(crate) sample_rate: Option<u32>,
    pub(crate) channels: Option<u8>,
    pub(crate) is_preview: bool,
    pub(crate) stream_duration_ms: Option<u64>,
    pub(crate) full_duration_ms: Option<u64>,
}

/// Exclusive temp-file tee writer owned by an active full-track stream.
///
/// Any I/O error disables caching silently and removes the temp file so
/// playback to the client is never disrupted. Dropping before clean EOF (or
/// before reaching `expected_size`) always deletes the temp file.
pub(crate) struct TempStreamWriter {
    cache: Arc<StreamCache>,
    ctx: Ctx,
    stem: String,
    tmp_path: PathBuf,
    writer: Option<BufWriter<File>>,
    spec: CacheWriteSpec,
    max_write_bytes: u64,
    bytes_written: u64,
    aborted: bool,
    committed: bool,
}

impl TempStreamWriter {
    pub(super) fn new(
        cache: Arc<StreamCache>,
        ctx: Ctx,
        stem: String,
        tmp_path: PathBuf,
        file: File,
        spec: CacheWriteSpec,
        max_write_bytes: u64,
    ) -> Self {
        Self {
            cache,
            ctx,
            stem,
            tmp_path,
            writer: Some(BufWriter::with_capacity(WRITE_BUFFER_BYTES, file)),
            spec,
            max_write_bytes,
            bytes_written: 0,
            aborted: false,
            committed: false,
        }
    }

    /// Append one streamed chunk to the temp file.
    pub(crate) fn write_chunk(&mut self, bytes: &[u8]) {
        if self.aborted || self.committed || bytes.is_empty() {
            return;
        }
        let chunk_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        let next_total = self.bytes_written.saturating_add(chunk_len);
        if next_total > self.max_write_bytes
            || self.spec.expected_size.is_some_and(|exp| next_total > exp)
        {
            self.abort();
            return;
        }
        let Some(writer) = self.writer.as_mut() else {
            self.abort();
            return;
        };
        if let Err(err) = writer.write_all(bytes) {
            log!(
                self.ctx,
                warn,
                log_events::CACHE_WRITE_FAILED,
                track = self.spec.track_id.as_str(),
                reason = err.to_string().as_str()
            );
            self.abort();
            return;
        }
        self.bytes_written = next_total;
        // Exact-length HTTP bodies may be dropped by hyper as soon as the final
        // byte is yielded without polling for a trailing `None`.
        if self.spec.expected_size == Some(self.bytes_written) && self.bytes_written > 0 {
            self.finish_eof();
        }
    }

    /// Finalize and atomically commit the temp file on clean stream EOF.
    pub(crate) fn finish_eof(&mut self) {
        if self.aborted || self.committed {
            return;
        }
        if self.bytes_written == 0
            || self
                .spec
                .expected_size
                .is_some_and(|exp| self.bytes_written != exp)
        {
            self.abort();
            return;
        }
        let Some(mut writer) = self.writer.take() else {
            self.abort();
            return;
        };
        if let Err(err) = writer.flush() {
            log!(
                self.ctx,
                warn,
                log_events::CACHE_WRITE_FAILED,
                track = self.spec.track_id.as_str(),
                reason = err.to_string().as_str()
            );
            drop(writer);
            self.abort();
            return;
        }
        drop(writer);
        self.committed = true;

        let meta = CachedTrackMeta {
            user: self.spec.user.clone(),
            track_id: self.spec.track_id.clone(),
            codec: self.spec.codec.clone(),
            container: self.spec.container.clone(),
            content_type: self.spec.content_type.clone(),
            duration_ms: self.spec.duration_ms,
            resolved_source: self.spec.resolved_source.clone(),
            size_bytes: self.bytes_written,
            bitrate_kbps: self.spec.bitrate_kbps,
            sample_rate: self.spec.sample_rate,
            channels: self.spec.channels,
            last_accessed_at: now_ms(),
        };
        self.cache
            .commit_temp(&self.ctx, &self.stem, &self.tmp_path, &meta);
    }

    /// Discard the temp file on stream error, truncation, or early drop.
    pub(crate) fn abort(&mut self) {
        if self.aborted || self.committed {
            return;
        }
        self.aborted = true;
        drop(self.writer.take());
        let _ = fs::remove_file(&self.tmp_path);
    }
}

impl Drop for TempStreamWriter {
    fn drop(&mut self) {
        if !self.committed {
            self.abort();
        }
    }
}
