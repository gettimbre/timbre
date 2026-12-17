//! Symphonia container probing, extension hints, timestamp conversion, and
//! raw MP3/ADTS exact-sample scanning.

use std::fs::File;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use symphonia::core::audio::Channels;
use symphonia::core::codecs::audio::AudioCodecParameters;
use symphonia::core::errors::{Error as SymError, SeekErrorKind};
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::well_known::{FORMAT_ID_ADTS, FORMAT_ID_MP3};
use symphonia::core::formats::{
    FormatId, FormatOptions, FormatReader, SeekMode, SeekTo, TrackType,
};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::{Time, TimeBase, Timestamp};
use timbre_kernel::Fallible;

use crate::dsp::validate_audio_params;
use crate::failures;
use crate::scan::{Mp3Scan, duration_to_samples, scan_adts_samples, scan_mp3_if_headerless};

/// Maximum bytes Symphonia may read during container probing and seeking so an
/// unindexed container cannot cause a full linear scan to EOF.
const SEEK_PROBE_BYTE_CAP: u64 = 16 * 1024 * 1024;
const MAX_COARSE_DISCARD_SECS: u64 = 10;
/// MP3 files up to this size seek by walking frame headers from the start.
const MP3_ACCURATE_SEEK_MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_UNSEEKABLE_SKIP_SECS: u64 = 30;

/// Resulting start offset and discard budget from a Symphonia container seek.
pub(crate) struct SeekPlan {
    pub(crate) actual_start_sample: u64,
    pub(crate) discard_remaining: u64,
    pub(crate) eof: bool,
}

struct BudgetState {
    active: AtomicBool,
    remaining: AtomicU64,
    exceeded: AtomicBool,
}

/// Shared handle controlling the probe/seek read cap on a [`CappedFile`].
pub(crate) struct SeekBudget(Arc<BudgetState>);

impl SeekBudget {
    fn new(cap_bytes: u64) -> Self {
        Self(Arc::new(BudgetState {
            active: AtomicBool::new(true),
            remaining: AtomicU64::new(cap_bytes),
            exceeded: AtomicBool::new(false),
        }))
    }

    /// Allow `bytes` more reads under the cap.
    fn widen(&self, bytes: u64) {
        let rem = self.0.remaining.load(Ordering::Acquire);
        self.0
            .remaining
            .store(rem.saturating_add(bytes), Ordering::Release);
    }

    pub(crate) fn exceeded(&self) -> bool {
        self.0.exceeded.load(Ordering::Acquire)
    }

    /// Lift the read cap once probe and seek complete so playback streams freely.
    pub(crate) fn release(&self) {
        self.0.active.store(false, Ordering::Release);
    }
}

struct CappedFile {
    file: File,
    state: Arc<BudgetState>,
}

impl Read for CappedFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.state.active.load(Ordering::Acquire) {
            return self.file.read(buf);
        }
        if buf.is_empty() {
            return Ok(0);
        }
        let rem = self.state.remaining.load(Ordering::Acquire);
        if rem == 0 {
            self.state.exceeded.store(true, Ordering::Release);
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "probe/seek byte budget exceeded",
            ));
        }
        let max_len = usize::try_from(rem).unwrap_or(usize::MAX).min(buf.len());
        let Some(dst) = buf.get_mut(..max_len) else {
            return Ok(0);
        };
        let n = self.file.read(dst)?;
        let n_u64 = u64::try_from(n).unwrap_or(u64::MAX);
        self.state
            .remaining
            .store(rem.saturating_sub(n_u64), Ordering::Release);
        Ok(n)
    }
}

impl Seek for CappedFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

impl MediaSource for CappedFile {
    fn is_seekable(&self) -> bool {
        self.file.is_seekable()
    }

    fn byte_len(&self) -> Option<u64> {
        self.file.byte_len()
    }
}

pub(crate) struct TrackInfo {
    pub(crate) track_id: u32,
    pub(crate) params: AudioCodecParameters,
    pub(crate) sample_rate: u32,
    pub(crate) channels: u8,
    pub(crate) num_frames: Option<u64>,
    pub(crate) time_base: Option<TimeBase>,
    pub(crate) start_ts: Timestamp,
    pub(crate) byte_len: Option<u64>,
}

pub(crate) fn open_format_capped(
    file: File,
    container_hint: &str,
) -> Fallible<(Box<dyn FormatReader>, TrackInfo, SeekBudget)> {
    let budget = SeekBudget::new(SEEK_PROBE_BYTE_CAP);
    let byte_len = file.metadata().ok().map(|m| m.len());
    let capped = CappedFile {
        file,
        state: Arc::clone(&budget.0),
    };
    let mss = MediaSourceStream::new(Box::new(capped), MediaSourceStreamOptions::default());
    let mut hint = Hint::new();
    if let Some(ext) = normalize_container_hint(container_hint) {
        hint.with_extension(ext);
    }
    let format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|e| {
            if budget.exceeded() {
                failures::unseekable("container probe exceeded 16 MiB read cap")
            } else {
                failures::unsupported(format!("unrecognized container: {e}"))
            }
        })?;

    let track = format
        .default_track(TrackType::Audio)
        .ok_or_else(|| failures::unsupported("container has no audio track"))?
        .clone();
    let params = track
        .codec_params
        .as_ref()
        .and_then(|cp| cp.audio())
        .ok_or_else(|| failures::unsupported("track is not audio"))?
        .clone();

    let sample_rate = params
        .sample_rate
        .ok_or_else(|| failures::invalid("audio track missing sample rate"))?;
    let raw_channels = params
        .channels
        .as_ref()
        .map(Channels::count)
        .ok_or_else(|| failures::invalid("audio track missing channel layout"))?;
    let channels = u8::try_from(raw_channels)
        .map_err(|_| failures::invalid("audio track channel count exceeds u8"))?;
    validate_audio_params(sample_rate, channels)?;

    Ok((
        format,
        TrackInfo {
            track_id: track.id,
            params,
            sample_rate,
            channels,
            num_frames: track.num_frames,
            time_base: track.time_base,
            start_ts: track.start_ts,
            byte_len,
        },
        budget,
    ))
}

pub(crate) fn scan_confirmed_raw(
    format_id: FormatId,
    num_frames: Option<u64>,
    file: &mut File,
) -> Fallible<(Option<u64>, bool)> {
    if format_id == FORMAT_ID_MP3 {
        match scan_mp3_if_headerless(file)? {
            Mp3Scan::HasHeaderTag => Ok((num_frames, false)),
            Mp3Scan::ExactSamples(n) => Ok((Some(n), true)),
            Mp3Scan::Unknown => Ok((None, true)),
        }
    } else {
        Ok((scan_adts_samples(file)?, true))
    }
}

/// Convert a Symphonia track timestamp (relative to `start_ts`) into sample frames.
pub(crate) fn ts_to_samples(
    ts: Timestamp,
    start_ts: Timestamp,
    time_base: Option<TimeBase>,
    sample_rate: u32,
) -> u64 {
    let Ok(delta) = u64::try_from(ts.get().saturating_sub(start_ts.get())) else {
        return 0;
    };
    let Some(tb) = time_base else {
        return delta;
    };
    let numer = tb.numer.get();
    let denom = tb.denom.get();
    if numer == 1 && denom == sample_rate {
        return delta;
    }
    let num = u128::from(delta)
        .saturating_mul(u128::from(numer))
        .saturating_mul(u128::from(sample_rate));
    u64::try_from(num / u128::from(denom).max(1)).unwrap_or(u64::MAX)
}

/// Map canonical container identifiers to Symphonia file-extension hints.
fn normalize_container_hint(hint: &str) -> Option<&'static str> {
    match hint.to_ascii_lowercase().as_str() {
        "flac" => Some("flac"),
        "mp3" | "mpeg" => Some("mp3"),
        "wav" | "wave" | "riff" => Some("wav"),
        "aiff" | "aif" => Some("aiff"),
        "caf" => Some("caf"),
        "mp4" | "m4a" | "isomp4" | "alac" => Some("m4a"),
        "ogg" | "oga" | "vorbis" => Some("ogg"),
        "mkv" | "mka" | "webm" => Some("mkv"),
        "aac" | "adts" => Some("aac"),
        _ => None,
    }
}

/// Seek a probed Symphonia container to `offset` within `budget`, without
/// requiring an audio decoder.
pub(crate) fn seek_format(
    format: &mut dyn FormatReader,
    budget: &SeekBudget,
    format_id: FormatId,
    info: &TrackInfo,
    total_samples: Option<u64>,
    exact_total: bool,
    offset: Duration,
) -> Fallible<SeekPlan> {
    let target_sample = duration_to_samples(offset, info.sample_rate)?;
    // Raw ADTS has no random-access index and only an approximate frame-count
    // unless `need_exact_samples` scanned every frame.
    if format_id == FORMAT_ID_ADTS {
        return unseekable_skip(offset, target_sample, total_samples, exact_total);
    }
    if let Some(total) = total_samples
        && target_sample >= total
    {
        return Ok(SeekPlan {
            actual_start_sample: total,
            discard_remaining: 0,
            eof: true,
        });
    }

    let secs_i64 = i64::try_from(offset.as_secs())
        .map_err(|_| failures::invalid("seek offset exceeds Time seconds range"))?;
    let seek_time = Time::try_new(secs_i64, offset.subsec_nanos())
        .ok_or_else(|| failures::invalid("invalid seek time"))?;
    let seek_req = SeekTo::Time {
        time: seek_time,
        track_id: Some(info.track_id),
    };

    // A coarse MP3 seek guesses the timestamp from the byte position, which
    // is seconds off in VBR files: the stream then starts elsewhere than
    // `actual_start` says, and the real tail is trimmed as padding.
    let mode = match info.byte_len {
        Some(len) if format_id == FORMAT_ID_MP3 && len <= MP3_ACCURATE_SEEK_MAX_BYTES => {
            budget.widen(len);
            SeekMode::Accurate
        }
        _ => SeekMode::Coarse,
    };
    match format.seek(mode, seek_req) {
        Ok(sought) => {
            let landed = ts_to_samples(
                sought.actual_ts,
                info.start_ts,
                info.time_base,
                info.sample_rate,
            );
            if landed < target_sample {
                let max_discard =
                    MAX_COARSE_DISCARD_SECS.saturating_mul(u64::from(info.sample_rate));
                let discard = (target_sample - landed).min(max_discard);
                Ok(SeekPlan {
                    actual_start_sample: landed.saturating_add(discard),
                    discard_remaining: discard,
                    eof: false,
                })
            } else {
                Ok(SeekPlan {
                    actual_start_sample: landed,
                    discard_remaining: 0,
                    eof: false,
                })
            }
        }
        Err(_) if budget.exceeded() => Err(failures::unseekable("seek exceeded 16 MiB read cap")),
        Err(SymError::SeekError(SeekErrorKind::OutOfRange)) => Ok(SeekPlan {
            actual_start_sample: total_samples.unwrap_or(target_sample),
            discard_remaining: 0,
            eof: true,
        }),
        Err(SymError::SeekError(_) | SymError::Unsupported(_)) => {
            unseekable_skip(offset, target_sample, total_samples, exact_total)
        }
        Err(err) => Err(failures::invalid(format!("seek failed: {err}"))),
    }
}

fn unseekable_skip(
    offset: Duration,
    target_sample: u64,
    total_samples: Option<u64>,
    exact_total: bool,
) -> Fallible<SeekPlan> {
    if offset > Duration::from_secs(MAX_UNSEEKABLE_SKIP_SECS) {
        return Err(failures::unseekable(
            "unseekable stream offset exceeds 30 second cap",
        ));
    }
    if exact_total
        && let Some(total) = total_samples
        && target_sample >= total
    {
        return Ok(SeekPlan {
            actual_start_sample: total,
            discard_remaining: 0,
            eof: true,
        });
    }
    Ok(SeekPlan {
        actual_start_sample: target_sample,
        discard_remaining: target_sample,
        eof: false,
    })
}
