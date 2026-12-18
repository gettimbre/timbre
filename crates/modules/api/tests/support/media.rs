//! Media and artwork port stubs for `crates/modules/api/tests/`.

#![expect(
    clippy::unwrap_used,
    reason = "stub mutex lock failures must abort tests"
)]

use super::catalog::{ART_HASH_ID, StubFailure};
use std::borrow::Cow;
use std::pin::Pin;
use std::sync::{Condvar, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, UNIX_EPOCH};
use timbre_kernel::artwork::{Artwork, ArtworkEnricher, Image, ImageBody};
use timbre_kernel::http::Chunks;
use timbre_kernel::media::{
    Asset, AssetMeta, AssetValidator, ClientCapabilities, Media, Outcome, PlaybackDecision,
    RangeAsk, TargetCodec, TranscodeReason, TranscodeRequest, Transcoded,
};
use timbre_kernel::{BoxFuture, Ctx, Fallible, Port};

struct MemChunks(Option<Vec<u8>>);

impl Chunks for MemChunks {
    fn poll_chunk(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Fallible<Vec<u8>>>> {
        Poll::Ready(self.0.take().map(Ok))
    }
}

struct MemAsset {
    meta: AssetMeta,
    bytes: Vec<u8>,
}

impl Asset for MemAsset {
    fn meta(&self) -> &AssetMeta {
        &self.meta
    }

    fn deliver(
        self: Box<Self>,
        outcome: Outcome,
        _asked: RangeAsk,
        _client: Option<&str>,
    ) -> Option<Pin<Box<dyn Chunks + Send + Sync>>> {
        match outcome {
            Outcome::Full => Some(Box::pin(MemChunks(Some(self.bytes)))),
            Outcome::Partial(span) => {
                let start = usize::try_from(span.start()).unwrap();
                let end = usize::try_from(span.end()).unwrap();
                let slice = self.bytes.get(start..=end).unwrap().to_vec();
                Some(Box::pin(MemChunks(Some(slice))))
            }
            Outcome::NotModified | Outcome::Unsatisfiable | Outcome::HeadOnly => None,
        }
    }
}

pub(crate) struct MockMedia {
    pub(crate) last_transcode: Mutex<Option<TranscodeRequest>>,
    pub(crate) last_caps: Mutex<Option<ClientCapabilities>>,
}

impl MockMedia {
    pub(crate) fn new() -> Self {
        Self {
            last_transcode: Mutex::new(None),
            last_caps: Mutex::new(None),
        }
    }
}

impl Port for MockMedia {}

impl Media for MockMedia {
    fn open(&self, _: &Ctx, track: &str) -> BoxFuture<Fallible<Box<dyn Asset>>> {
        let track = track.to_owned();
        Box::pin(async move {
            if track != "tr1" {
                return Err(StubFailure::not_found());
            }
            let bytes = b"0123456789abcdef".to_vec();
            let meta = AssetMeta {
                size: u64::try_from(bytes.len()).unwrap(),
                modified: Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
                validator: AssetValidator::from_bytes(b"v1"),
                mime: Cow::Borrowed("audio/flac"),
                container: "flac".to_owned(),
                codec: "flac".to_owned(),
            };
            Ok(Box::new(MemAsset { meta, bytes }) as Box<dyn Asset>)
        })
    }

    fn transcode(&self, _: &Ctx, req: TranscodeRequest) -> BoxFuture<Fallible<Transcoded>> {
        *self.last_transcode.lock().unwrap() = Some(req.clone());
        Box::pin(async move {
            if req.track_id != "tr1" {
                return Err(StubFailure::not_found());
            }
            let actual_start = if req.time_offset > Duration::ZERO {
                Duration::from_millis(4_980)
            } else {
                Duration::ZERO
            };
            Ok(Transcoded {
                mime: req.codec.mime(),
                content_length: req.estimate_content_length.then_some(4096),
                actual_start,
                body: (!req.head_only)
                    .then(|| Box::pin(MemChunks(Some(b"OggS-transcoded".to_vec()))) as _),
            })
        })
    }

    fn decide(
        &self,
        _: &Ctx,
        track: &str,
        caps: ClientCapabilities,
    ) -> BoxFuture<Fallible<PlaybackDecision>> {
        *self.last_caps.lock().unwrap() = Some(caps.clone());
        let track = track.to_owned();
        Box::pin(async move {
            let (container, codec, bitrate) = match track.as_str() {
                "tr1" => ("flac", "flac", 900u32),
                "tr_mp4_flac" => ("mp4", "flac", 900),
                "tr_mp4_mp3" => ("mp4", "mp3", 320),
                "tr_wav_mp3" => ("wav", "mp3", 320),
                "tr_aiff_mp3" => ("aiff", "mp3", 320),
                "tr_aiff_alac" => ("aiff", "alac", 850),
                "tr_aiff_pcm" => ("aiff", "pcm", 1411),
                "tr_aac" => ("mp4", "aac", 128),
                "tr_wavpack" => ("wavpack", "wavpack", 950),
                "tr_ape" => ("ape", "ape", 900),
                _ => return Err(StubFailure::not_found()),
            };
            let supports_source = caps.direct_play.iter().any(|p| {
                p.container.eq_ignore_ascii_case(container)
                    && p.codecs.iter().any(|c| c.eq_ignore_ascii_case(codec))
            });
            let under_cap = caps.max_bitrate_kbps.is_none_or(|cap| cap >= bitrate);
            if supports_source && under_cap {
                Ok(PlaybackDecision::DirectPlay {
                    container: container.to_owned(),
                    codec: codec.to_owned(),
                    bitrate_kbps: Some(bitrate),
                    sample_rate: Some(44_100),
                    channels: Some(2),
                })
            } else {
                let target = caps
                    .transcode_targets
                    .first()
                    .copied()
                    .unwrap_or(TargetCodec::Opus);
                Ok(PlaybackDecision::Transcode {
                    codec: target,
                    container: target.container(),
                    bitrate_kbps: caps.max_transcode_bitrate_kbps.unwrap_or(160),
                    sample_rate: 48_000,
                    channels: caps.max_transcode_channels.unwrap_or(2),
                    reason: if supports_source {
                        TranscodeReason::BitrateExceeded
                    } else {
                        TranscodeReason::UnsupportedContainer
                    },
                })
            }
        })
    }
}

/// Holds every artwork read until opened, counting the reads parked on it.
#[derive(Default)]
pub(crate) struct ArtGate {
    state: Mutex<(bool, usize)>,
    changed: Condvar,
}

impl ArtGate {
    pub(crate) fn close(&self) {
        self.state.lock().unwrap().0 = true;
    }

    pub(crate) fn open(&self) {
        self.state.lock().unwrap().0 = false;
        self.changed.notify_all();
    }

    /// Wait until `count` reads are parked, or `None` after `limit`.
    pub(crate) fn wait_parked(&self, count: usize, limit: Duration) -> Option<usize> {
        let guard = self.state.lock().unwrap();
        let (guard, timeout) = self
            .changed
            .wait_timeout_while(guard, limit, |(_, parked)| *parked < count)
            .unwrap();
        (!timeout.timed_out()).then_some(guard.1)
    }

    pub(crate) fn parked(&self) -> usize {
        self.state.lock().unwrap().1
    }

    fn pass(&self) {
        let mut guard = self.state.lock().unwrap();
        guard.1 += 1;
        self.changed.notify_all();
        let mut guard = self
            .changed
            .wait_while(guard, |(closed, _)| *closed)
            .unwrap();
        guard.1 -= 1;
    }
}

pub(crate) struct MockArtwork {
    pub(crate) last_size: Mutex<Option<u32>>,
    pub(crate) gate: ArtGate,
    temp_files: Mutex<Vec<std::path::PathBuf>>,
}

impl MockArtwork {
    pub(crate) fn new() -> Self {
        Self {
            last_size: Mutex::new(None),
            gate: ArtGate::default(),
            temp_files: Mutex::new(Vec::new()),
        }
    }
}

impl Drop for MockArtwork {
    fn drop(&mut self) {
        if let Ok(paths) = self.temp_files.get_mut() {
            for path in paths.drain(..) {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

impl Port for MockArtwork {}

impl Artwork for MockArtwork {
    fn image(&self, _: &Ctx, art_id: &str, size: Option<u32>) -> Fallible<Image> {
        *self.last_size.lock().unwrap() = size;
        self.gate.pass();
        if art_id == ART_HASH_ID || art_id == "tr-1-0123456789abcdef0123456789abcdef" {
            return Ok(Image {
                body: ImageBody::Bytes(b"PNGDATA".to_vec()),
                mime: "image/png".to_owned(),
                etag: "0123456789abcdef0123456789abcdef".to_owned(),
            });
        }
        if art_id == "ar-custom" {
            return Ok(Image {
                body: ImageBody::Bytes(b"JPGDATA".to_vec()),
                mime: "image/jpeg".to_owned(),
                etag: "artist-etag-1".to_owned(),
            });
        }
        if art_id == "cache-ok" || art_id == "cache-oversize" {
            let path = std::env::temp_dir().join(format!(
                "timbre-api-art-{art_id}-{}-{}.bin",
                std::process::id(),
                self.temp_files.lock().unwrap().len(),
            ));
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            if art_id == "cache-oversize" {
                file.set_len(32 * 1024 * 1024 + 1).unwrap();
            } else {
                file.set_len(11).unwrap();
            }
            self.temp_files.lock().unwrap().push(path);
            return Ok(Image {
                body: ImageBody::CacheFile(file),
                mime: "image/jpeg".to_owned(),
                etag: format!("etag-{art_id}"),
            });
        }
        Err(StubFailure::not_found())
    }
}

pub(crate) struct MockEnricher {
    pub(crate) resolved: Mutex<Vec<(String, Option<u32>)>>,
    pub(crate) enqueued: Mutex<Vec<String>>,
}

impl MockEnricher {
    pub(crate) fn new() -> Self {
        Self {
            resolved: Mutex::new(Vec::new()),
            enqueued: Mutex::new(Vec::new()),
        }
    }
}

impl Port for MockEnricher {}

impl ArtworkEnricher for MockEnricher {
    fn resolve_on_demand(
        &self,
        _: &Ctx,
        art_id: &str,
        size: Option<u32>,
    ) -> BoxFuture<Fallible<Option<Image>>> {
        let id = art_id.to_owned();
        self.resolved.lock().unwrap().push((id.clone(), size));
        Box::pin(async move {
            if id == "al-42" {
                Ok(Some(Image {
                    body: ImageBody::Bytes(b"ENRICHEDJPG".to_vec()),
                    mime: "image/jpeg".to_owned(),
                    etag: "fedcba9876543210fedcba9876543210".to_owned(),
                }))
            } else {
                Ok(None)
            }
        })
    }

    fn enqueue_track(&self, _: &Ctx, track_id: &str) {
        self.enqueued.lock().unwrap().push(track_id.to_owned());
    }
}
