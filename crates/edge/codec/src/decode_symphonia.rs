//! Symphonia 0.6 streaming decoder with pre-allocation bounds, bounded seek
//! discard, unseekable 30 s cap, and 64-error cutoff.

use std::fs::File;
use std::io::{ErrorKind, Seek, SeekFrom};
use std::time::Duration;

use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::well_known::{FORMAT_ID_ADTS, FORMAT_ID_MP3};
use symphonia::core::formats::{FormatId, FormatReader};
use symphonia::core::packet::Packet;
use timbre_kernel::Fallible;

use crate::failures;
use crate::symphonia_probe::{
    SeekBudget, SeekPlan, TrackInfo, open_format_capped, scan_confirmed_raw, seek_format,
};
use crate::tail::{needs_tail_check, verify_symphonia_tail};

const MAX_CONSECUTIVE_DECODE_ERRORS: u32 = 64;
const MAX_CONSECUTIVE_EMPTY_PACKETS: u32 = 64;
const MAX_SKIPPED_OTHER_TRACK_PACKETS: u32 = 1024;
const MAX_PACKETS_PER_READ: u32 = 16_384;
const MAX_PACKET_DATA_BYTES: usize = 4 * 1024 * 1024;
const MAX_DECODED_FRAMES: usize = 262_144;

/// Metadata probed from a Symphonia container without allocating a PCM decoder.
pub(crate) struct SymphoniaProbe {
    pub(crate) sample_rate: u32,
    pub(crate) channels: u8,
    pub(crate) total_samples: Option<u64>,
    pub(crate) actual_start_sample: u64,
}

struct OpenedFormat {
    format: Box<dyn FormatReader>,
    info: TrackInfo,
    format_id: FormatId,
    total_samples: Option<u64>,
    budget: SeekBudget,
}

fn open_for_seek(
    file: File,
    container_hint: &str,
    need_exact_samples: bool,
    keep_open_at_start: bool,
) -> Fallible<OpenedFormat> {
    let mut reopen_handle = if need_exact_samples {
        Some(file.try_clone().map_err(failures::io)?)
    } else {
        None
    };
    let (mut format, mut info, mut budget) = open_format_capped(file, container_hint)?;
    let format_id = format.format_info().format;
    let mut scanned_to_eof = false;
    let mut total_samples = if need_exact_samples
        && matches!(format_id, FORMAT_ID_MP3 | FORMAT_ID_ADTS)
        && let Some(handle) = reopen_handle.as_mut()
    {
        drop(format);
        let (scanned, verified) = scan_confirmed_raw(format_id, info.num_frames, handle)?;
        scanned_to_eof = verified;
        handle.seek(SeekFrom::Start(0)).map_err(failures::io)?;
        let clone = handle.try_clone().map_err(failures::io)?;
        let reopened = open_format_capped(clone, container_hint)?;
        format = reopened.0;
        info = reopened.1;
        budget = reopened.2;
        scanned
    } else {
        info.num_frames
    };

    if need_exact_samples
        && !scanned_to_eof
        && let Some(total) = total_samples
        && needs_tail_check(total, info.sample_rate)
    {
        if !verify_symphonia_tail(format.as_mut(), &budget, &info, total) {
            total_samples = None;
        }
        if keep_open_at_start && let Some(mut handle) = reopen_handle.take() {
            drop(format);
            handle.seek(SeekFrom::Start(0)).map_err(failures::io)?;
            let reopened = open_format_capped(handle, container_hint)?;
            format = reopened.0;
            info = reopened.1;
            budget = reopened.2;
        }
    }

    Ok(OpenedFormat {
        format,
        info,
        format_id,
        total_samples,
        budget,
    })
}

/// Probe container headers and perform a byte-capped seek to `time_offset`
/// without allocating a PCM decoder.
pub(crate) fn probe_symphonia_at_offset(
    file: File,
    container_hint: &str,
    time_offset: Duration,
    need_exact_samples: bool,
) -> Fallible<SymphoniaProbe> {
    if time_offset.is_zero() {
        let opened = open_for_seek(file, container_hint, need_exact_samples, false)?;
        return Ok(SymphoniaProbe {
            sample_rate: opened.info.sample_rate,
            channels: opened.info.channels,
            total_samples: opened.total_samples,
            actual_start_sample: 0,
        });
    }

    let mut opened = open_for_seek(file, container_hint, need_exact_samples, true)?;
    let exact_total = opened.format_id != FORMAT_ID_ADTS || need_exact_samples;
    let plan = seek_format(
        opened.format.as_mut(),
        &opened.budget,
        opened.format_id,
        &opened.info,
        opened.total_samples,
        exact_total,
        time_offset,
    )?;
    Ok(SymphoniaProbe {
        sample_rate: opened.info.sample_rate,
        channels: opened.info.channels,
        total_samples: opened.total_samples,
        actual_start_sample: plan.actual_start_sample,
    })
}

/// Streaming Symphonia file decoder.
pub(crate) struct SymphoniaFileDecoder {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    sample_rate: u32,
    channels: u8,
    total_samples: Option<u64>,
    actual_start_sample: u64,
    discard_remaining: u64,
    consecutive_errors: u32,
    eof: bool,
    scratch: Vec<f32>,
}

impl SymphoniaFileDecoder {
    /// Open and seek a Symphonia-supported file to `time_offset`.
    pub(crate) fn open(
        file: File,
        container_hint: &str,
        time_offset: Duration,
        need_exact_samples: bool,
    ) -> Fallible<Self> {
        let mut opened = open_for_seek(file, container_hint, need_exact_samples, true)?;
        let plan = if time_offset.is_zero() {
            SeekPlan {
                actual_start_sample: 0,
                discard_remaining: 0,
                eof: false,
            }
        } else {
            let exact_total = opened.format_id != FORMAT_ID_ADTS || need_exact_samples;
            seek_format(
                opened.format.as_mut(),
                &opened.budget,
                opened.format_id,
                &opened.info,
                opened.total_samples,
                exact_total,
                time_offset,
            )?
        };
        opened.budget.release();

        let decoder = symphonia::default::get_codecs()
            .make_audio_decoder(&opened.info.params, &AudioDecoderOptions::default())
            .map_err(|e| failures::unsupported(format!("unsupported audio codec: {e}")))?;

        Ok(Self {
            format: opened.format,
            decoder,
            track_id: opened.info.track_id,
            sample_rate: opened.info.sample_rate,
            channels: opened.info.channels,
            total_samples: opened.total_samples,
            actual_start_sample: plan.actual_start_sample,
            discard_remaining: plan.discard_remaining,
            consecutive_errors: 0,
            eof: plan.eof,
            scratch: Vec::new(),
        })
    }

    pub(crate) const fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub(crate) const fn channels(&self) -> u8 {
        self.channels
    }

    pub(crate) const fn total_samples(&self) -> Option<u64> {
        self.total_samples
    }

    pub(crate) const fn actual_start_sample(&self) -> u64 {
        self.actual_start_sample
    }

    pub(crate) fn read_next_pcm(&mut self, out: &mut Vec<f32>) -> Fallible<bool> {
        out.clear();
        if self.eof {
            return Ok(false);
        }
        let expected_ch = usize::from(self.channels);
        let mut skipped_other = 0u32;
        let mut consecutive_empty = 0u32;
        let mut step_packets = 0u32;

        while out.is_empty() {
            step_packets += 1;
            if step_packets > MAX_PACKETS_PER_READ {
                return Err(failures::invalid("exceeded packet budget while reading"));
            }
            let packet = match self.format.next_packet() {
                Ok(Some(pkt)) if !lies_past_declared_end(&pkt) => pkt,
                Ok(_) => {
                    self.eof = true;
                    return Ok(false);
                }
                Err(SymError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => {
                    self.eof = true;
                    return Ok(false);
                }
                Err(SymError::ResetRequired) => {
                    self.decoder.reset();
                    self.bump_error_budget("repeated decoder resets")?;
                    continue;
                }
                Err(SymError::DecodeError(_)) => {
                    self.bump_error_budget("exceeded consecutive demux error cap")?;
                    continue;
                }
                Err(err) => return Err(failures::invalid(format!("demux error: {err}"))),
            };

            if packet.track_id != self.track_id {
                skipped_other += 1;
                if skipped_other >= MAX_SKIPPED_OTHER_TRACK_PACKETS {
                    return Err(failures::invalid("too many consecutive non-audio packets"));
                }
                continue;
            }
            if packet.data.len() > MAX_PACKET_DATA_BYTES {
                return Err(failures::invalid("audio packet exceeds 4 MiB cap"));
            }

            match self.decoder.decode(&packet) {
                Ok(buf) => {
                    if buf.spec().channels().count() != expected_ch {
                        return Err(failures::invalid("mid-stream channel layout change"));
                    }
                    if buf.spec().rate() != self.sample_rate {
                        return Err(failures::invalid("mid-stream sample rate change"));
                    }
                    if buf.frames() > MAX_DECODED_FRAMES {
                        return Err(failures::invalid("decoded audio frame exceeds cap"));
                    }
                    let frames_u64 = u64::try_from(buf.frames()).unwrap_or(0);
                    if frames_u64 == 0 {
                        consecutive_empty += 1;
                        if consecutive_empty >= MAX_CONSECUTIVE_EMPTY_PACKETS {
                            return Err(failures::invalid(
                                "too many consecutive empty audio packets",
                            ));
                        }
                        continue;
                    }
                    self.consecutive_errors = 0;
                    skipped_other = 0;
                    consecutive_empty = 0;
                    if self.discard_remaining >= frames_u64 {
                        self.discard_remaining -= frames_u64;
                        continue;
                    }
                    self.scratch.clear();
                    buf.copy_to_vec_interleaved(&mut self.scratch);
                    let skip_frames = usize::try_from(self.discard_remaining).unwrap_or(0);
                    self.discard_remaining = 0;
                    if let Some(kept) = self.scratch.get(skip_frames * expected_ch..)
                        && !kept.is_empty()
                    {
                        out.extend_from_slice(kept);
                    }
                }
                Err(SymError::DecodeError(_)) => {
                    self.bump_error_budget("exceeded consecutive decode error cap")?;
                }
                Err(SymError::ResetRequired) => {
                    self.decoder.reset();
                    self.bump_error_budget("repeated decoder resets")?;
                }
                Err(SymError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => {
                    self.eof = true;
                    return Ok(false);
                }
                Err(err) => return Err(failures::invalid(format!("decode error: {err}"))),
            }
        }
        Ok(true)
    }

    fn bump_error_budget(&mut self, msg: &'static str) -> Fallible<()> {
        self.consecutive_errors += 1;
        if self.consecutive_errors >= MAX_CONSECUTIVE_DECODE_ERRORS {
            return Err(failures::invalid(msg));
        }
        Ok(())
    }
}

/// Gapless trimming empties every packet that lies wholly past the length the
/// container declares; MP3 files often carry more such padding frames than the
/// empty-packet cap allows, and only more of them can follow.
fn lies_past_declared_end(packet: &Packet) -> bool {
    packet.trim_end.get() > 0 && packet.trim_end >= packet.dur
}
