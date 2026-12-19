//! Bounded server-side LRU disk cache for fully streamed remote audio tracks.
//!
//! Cached tracks are served straight from disk with full RFC 9110 `Range`
//! support even when the originating external provider is offline or degraded.

pub(crate) mod store;
pub(crate) mod tee;

pub(crate) use store::CachedTrackMeta;
pub(crate) use tee::{CacheWriteSpec, TempStreamWriter};

use crate::log_events;
use std::collections::HashMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use store::{
    audio_path, create_temp_file, ensure_cache_dir, now_ms, open_regular_audio, remove_entry_files,
    sanitize_cache_key, scan_existing, write_meta_atomic,
};
use timbre_kernel::{Ctx, log};

/// Default disk cap for `[stream_cache]` (10 GiB).
pub(crate) const DEFAULT_STREAM_CACHE_MAX_BYTES: u64 = 10 * 1024 * 1024 * 1024;
/// Minimum full-track duration threshold (15 s) for preview rejection when the
/// track's declared full duration is longer.
pub(crate) const MIN_FULL_TRACK_MS: u64 = 15_000;
/// Only rewrite sidecar `last_accessed_at` after 60 s to avoid write chatter
/// across consecutive Range requests.
const TOUCH_INTERVAL_MS: u64 = 60_000;
/// Hard per-file ceiling for timed streams whose total length is not declared
/// up front (512 MiB).
const MAX_TIMED_CACHE_BYTES: u64 = 512 * 1024 * 1024;

/// Validated `[stream_cache]` runtime settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StreamCacheConfig {
    pub(crate) enabled: bool,
    pub(crate) dir: PathBuf,
    pub(crate) max_bytes: u64,
}

#[derive(Default)]
struct CacheIndex {
    loaded: bool,
    entries: HashMap<String, CachedTrackMeta>,
    total_bytes: u64,
}

/// Thread-safe bounded LRU disk cache for remote audio tracks.
pub(crate) struct StreamCache {
    config: StreamCacheConfig,
    index: Mutex<CacheIndex>,
}

impl StreamCache {
    /// Construct a new cache handle; directory creation and scanning happen
    /// lazily so unused or disabled caches never touch the filesystem.
    pub(crate) fn new(config: StreamCacheConfig) -> Arc<Self> {
        Arc::new(Self {
            config,
            index: Mutex::new(CacheIndex::default()),
        })
    }

    pub(crate) const fn is_enabled(&self) -> bool {
        self.config.enabled && self.config.max_bytes > 0
    }

    /// Look up cached metadata for `(user, track_id)` (used by `Media::decide`)
    /// without opening the audio file for reading, verifying the audio file
    /// still exists on disk with its expected non-zero byte length.
    pub(crate) fn lookup_meta(&self, user: &str, track_id: &str) -> Option<CachedTrackMeta> {
        if !self.is_enabled() || user.is_empty() {
            return None;
        }
        let stem = sanitize_cache_key(user, track_id);
        let meta = {
            let mut guard = self.index.lock().unwrap_or_else(PoisonError::into_inner);
            self.ensure_loaded(&mut guard);
            guard
                .entries
                .get(&stem)
                .filter(|m| m.user == user && m.track_id == track_id && m.size_bytes > 0)
                .cloned()?
        };
        let path = audio_path(&self.config.dir, &stem);
        let ok = fs::symlink_metadata(&path).is_ok_and(|fs_meta| {
            !fs_meta.file_type().is_symlink()
                && fs_meta.file_type().is_file()
                && fs_meta.len() == meta.size_bytes
        });
        if !ok {
            self.invalidate_stem(&stem);
            return None;
        }
        Some(meta)
    }

    /// Open a valid cached audio file for the authenticated user and `track_id`,
    /// updating its LRU access time. Returns `None` without touching disk for
    /// anonymous callers, on miss, or if the on-disk file disappeared/corrupted.
    pub(crate) fn open_cached(
        &self,
        ctx: &Ctx,
        track_id: &str,
    ) -> Option<(File, fs::Metadata, CachedTrackMeta)> {
        if !self.is_enabled() {
            return None;
        }
        let user = ctx.principal()?.user().as_str();
        if user.is_empty() {
            return None;
        }
        let stem = sanitize_cache_key(user, track_id);
        let meta = {
            let mut guard = self.index.lock().unwrap_or_else(PoisonError::into_inner);
            self.ensure_loaded(&mut guard);
            guard
                .entries
                .get(&stem)
                .filter(|m| m.user == user && m.track_id == track_id && m.size_bytes > 0)
                .cloned()?
        };

        let path = audio_path(&self.config.dir, &stem);
        let Ok(Some(opened)) = open_regular_audio(&path, meta.size_bytes) else {
            self.invalidate_stem(&stem);
            return None;
        };

        let now = now_ms();
        let should_persist_touch = {
            let mut guard = self.index.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = guard.entries.get_mut(&stem) {
                let stale = now.saturating_sub(entry.last_accessed_at) >= TOUCH_INTERVAL_MS;
                entry.last_accessed_at = now;
                stale.then(|| entry.clone())
            } else {
                None
            }
        };
        if let Some(updated) = should_persist_touch {
            let _ = write_meta_atomic(&self.config.dir, &stem, &updated);
        }

        log!(
            ctx,
            debug,
            log_events::CACHE_HIT,
            track = track_id,
            resolved_source = meta.resolved_source.as_str(),
            bytes = meta.size_bytes
        );
        Some((opened.0, opened.1, meta))
    }

    /// Begin teeing a full remote stream into a temporary file if eligible for
    /// caching. Never errors playback: returns `None` when disabled, preview,
    /// oversize, or if disk setup fails.
    pub(crate) fn begin_write(
        self: &Arc<Self>,
        ctx: &Ctx,
        spec: CacheWriteSpec,
    ) -> Option<TempStreamWriter> {
        if !self.is_enabled() || spec.user.is_empty() {
            return None;
        }
        if !is_cacheable_duration(
            spec.is_preview,
            spec.stream_duration_ms,
            spec.full_duration_ms,
        ) {
            return None;
        }
        if let Some(exp) = spec.expected_size
            && (exp == 0 || exp > self.config.max_bytes)
        {
            return None;
        }
        if let Err(err) = ensure_cache_dir(&self.config.dir) {
            log!(
                ctx,
                warn,
                log_events::CACHE_WRITE_FAILED,
                track = spec.track_id.as_str(),
                reason = err.to_string().as_str()
            );
            return None;
        }
        // Scan existing entries and sweep crashed `.tmp-*` files BEFORE creating
        // a new temp file so a concurrent first lookup cannot unlink our active write.
        {
            let mut guard = self.index.lock().unwrap_or_else(PoisonError::into_inner);
            self.ensure_loaded(&mut guard);
        }
        let stem = sanitize_cache_key(&spec.user, &spec.track_id);
        let (tmp_path, file) = match create_temp_file(&self.config.dir, &stem, "part") {
            Ok(pair) => pair,
            Err(err) => {
                log!(
                    ctx,
                    warn,
                    log_events::CACHE_WRITE_FAILED,
                    track = spec.track_id.as_str(),
                    reason = err.to_string().as_str()
                );
                return None;
            }
        };
        let max_write_bytes = self.config.max_bytes.min(MAX_TIMED_CACHE_BYTES);
        Some(TempStreamWriter::new(
            Arc::clone(self),
            ctx.clone(),
            stem,
            tmp_path,
            file,
            spec,
            max_write_bytes,
        ))
    }

    pub(super) fn commit_temp(
        &self,
        ctx: &Ctx,
        stem: &str,
        tmp_path: &Path,
        meta: &CachedTrackMeta,
    ) {
        if !self.is_enabled() || meta.size_bytes == 0 || meta.size_bytes > self.config.max_bytes {
            let _ = fs::remove_file(tmp_path);
            return;
        }
        let target_audio = audio_path(&self.config.dir, stem);
        if let Err(err) = fs::rename(tmp_path, &target_audio) {
            let _ = fs::remove_file(tmp_path);
            log!(
                ctx,
                warn,
                log_events::CACHE_WRITE_FAILED,
                track = meta.track_id.as_str(),
                reason = err.to_string().as_str()
            );
            return;
        }
        if let Err(err) = write_meta_atomic(&self.config.dir, stem, meta) {
            let _ = fs::remove_file(&target_audio);
            log!(
                ctx,
                warn,
                log_events::CACHE_WRITE_FAILED,
                track = meta.track_id.as_str(),
                reason = err.to_string().as_str()
            );
            return;
        }

        let victims = {
            let mut guard = self.index.lock().unwrap_or_else(PoisonError::into_inner);
            self.ensure_loaded(&mut guard);
            if let Some(prev) = guard.entries.insert(stem.to_owned(), meta.clone()) {
                guard.total_bytes = guard.total_bytes.saturating_sub(prev.size_bytes);
            }
            guard.total_bytes = guard.total_bytes.saturating_add(meta.size_bytes);
            evict_over_cap(&mut guard, self.config.max_bytes, Some(stem))
        };

        log!(
            ctx,
            info,
            log_events::CACHE_STORED,
            track = meta.track_id.as_str(),
            resolved_source = meta.resolved_source.as_str(),
            codec = meta.codec.as_str(),
            bytes = meta.size_bytes
        );
        if !victims.is_empty() {
            let count = u64::try_from(victims.len()).unwrap_or(u64::MAX);
            for victim in victims {
                remove_entry_files(&self.config.dir, &victim);
            }
            log!(ctx, debug, log_events::CACHE_EVICTED, count = count);
        }
    }

    fn ensure_loaded(&self, index: &mut CacheIndex) {
        if index.loaded {
            return;
        }
        index.loaded = true;
        for (stem, meta) in scan_existing(&self.config.dir) {
            index.total_bytes = index.total_bytes.saturating_add(meta.size_bytes);
            index.entries.insert(stem, meta);
        }
        let victims = evict_over_cap(index, self.config.max_bytes, None);
        for victim in victims {
            remove_entry_files(&self.config.dir, &victim);
        }
    }

    fn invalidate_stem(&self, stem: &str) {
        let mut guard = self.index.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(prev) = guard.entries.remove(stem) {
            guard.total_bytes = guard.total_bytes.saturating_sub(prev.size_bytes);
        }
        drop(guard);
        remove_entry_files(&self.config.dir, stem);
    }
}

/// Reject preview-flagged streams and truncated streams shorter than 15 s when
/// the track's known full duration is longer.
pub(crate) fn is_cacheable_duration(
    is_preview: bool,
    stream_duration_ms: Option<u64>,
    full_duration_ms: Option<u64>,
) -> bool {
    if is_preview {
        return false;
    }
    if let Some(stream_ms) = stream_duration_ms
        && stream_ms > 0
        && stream_ms < MIN_FULL_TRACK_MS
        && full_duration_ms.is_some_and(|full| full > stream_ms)
    {
        return false;
    }
    true
}

fn evict_over_cap(index: &mut CacheIndex, max_bytes: u64, protect: Option<&str>) -> Vec<String> {
    let mut victims = Vec::new();
    while index.total_bytes > max_bytes {
        let oldest = index
            .entries
            .iter()
            .filter(|(k, _)| Some(k.as_str()) != protect)
            .min_by_key(|(k, e)| (e.last_accessed_at, k.as_str()))
            .map(|(k, _)| k.clone());
        let Some(key) = oldest else {
            break;
        };
        if let Some(removed) = index.entries.remove(&key) {
            index.total_bytes = index.total_bytes.saturating_sub(removed.size_bytes);
            victims.push(key);
        }
    }
    victims
}

#[cfg(test)]
mod tests;
