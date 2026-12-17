//! MP3 files whose Xing header declares the length: padding frames past it
//! and VBR seeks without a TOC.

#[expect(
    dead_code,
    reason = "each test binary uses a subset of the shared audio fixture helpers"
)]
mod support;

use std::io::Cursor;
use std::time::Duration;

use opus_pure::{MAX_PACKET_SAMPLES, OggOpusReader, Trim};
use timbre_edge_codec::resample::exact_output_frames;
use timbre_edge_codec::{TranscodeConfig, TranscodePipeline};
use timbre_kernel::media::TargetCodec;

const RATE: u32 = 44_100;
const SAMPLES_PER_FRAME: u32 = 1_152;

#[cfg(test)]
fn config(target: TargetCodec, container: &str, offset: Duration, exact: bool) -> TranscodeConfig {
    TranscodeConfig {
        target,
        bitrate_kbps: 0,
        max_sample_rate: None,
        max_channels: Some(2),
        time_offset: offset,
        estimate_content_length: exact,
        container_hint: container.to_owned(),
        codec_hint: container.to_owned(),
    }
}

#[cfg(test)]
struct Transcoded {
    content_length: Option<u64>,
    actual_start: Duration,
    bytes: Vec<u8>,
    mismatch: bool,
}

#[cfg(test)]
fn transcode(file: std::fs::File, cfg: &TranscodeConfig) -> Result<Transcoded, String> {
    let (probe, mut pipe, first) = TranscodePipeline::open_and_prime(file, cfg, 16_384)
        .map_err(|e| e.code().as_str().to_owned())?;
    let mut bytes = first.bytes;
    let mut mismatch = first.length_mismatch;
    let mut eof = first.eof;
    while !eof {
        let step = pipe
            .next_step(16_384)
            .map_err(|e| e.code().as_str().to_owned())?;
        bytes.extend_from_slice(&step.bytes);
        mismatch |= step.length_mismatch;
        eof = step.eof;
    }
    Ok(Transcoded {
        content_length: probe.content_length,
        actual_start: probe.actual_start,
        bytes,
        mismatch,
    })
}

#[cfg(test)]
/// Raw CBR MP3 frames (no tag) of `pcm`.
fn encode_mp3(pcm: &[f32], kbps: u32) -> Vec<u8> {
    let wav = support::make_wav(RATE, 2, pcm, None);
    let tmp = support::TempAudio::write("wav", &wav).unwrap();
    let mut cfg = config(TargetCodec::Mp3, "wav", Duration::ZERO, false);
    cfg.bitrate_kbps = kbps;
    transcode(tmp.open().unwrap(), &cfg).unwrap().bytes
}

#[cfg(test)]
fn frame_len(header: &[u8]) -> usize {
    const KBPS: [usize; 15] = [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ];
    let kbps = KBPS[usize::from(header[2] >> 4)];
    let padding = usize::from((header[2] >> 1) & 1);
    144_000 * kbps / 44_100 + padding
}

#[cfg(test)]
fn frame_count(frames: &[u8]) -> u32 {
    let mut pos = 0;
    let mut count = 0;
    while pos + 4 <= frames.len() {
        assert_eq!(frames[pos], 0xFF, "frame sync lost at byte {pos}");
        pos += frame_len(&frames[pos..]);
        count += 1;
    }
    assert_eq!(pos, frames.len(), "trailing bytes after the last frame");
    count
}

#[cfg(test)]
/// MPEG-1 stereo frame carrying a Xing tag with frame and byte counts but no TOC.
fn xing_frame(like: &[u8], frames: u32, bytes: u32) -> Vec<u8> {
    let len = frame_len(like);
    let mut out = vec![0u8; len];
    out[..4].copy_from_slice(&like[..4]);
    out[36..40].copy_from_slice(b"Xing");
    out[40..44].copy_from_slice(&3u32.to_be_bytes());
    out[44..48].copy_from_slice(&frames.to_be_bytes());
    out[48..52].copy_from_slice(&bytes.to_be_bytes());
    out
}

#[cfg(test)]
fn decode_ogg_opus(bytes: &[u8]) -> (usize, Vec<f32>) {
    let mut reader = OggOpusReader::new(Cursor::new(bytes)).unwrap();
    let head = reader.head().clone();
    let ch = usize::from(head.channel_count);
    let mut dec = head.decoder(48_000).unwrap();
    let mut trim = Trim::new(&head, 48_000, ch).unwrap();
    let mut block = vec![0.0f32; MAX_PACKET_SAMPLES * ch];
    let mut pcm = Vec::new();
    while let Some(pkt) = reader.read_packet().unwrap() {
        let n = dec
            .decode(&pkt.data, MAX_PACKET_SAMPLES, &mut block)
            .unwrap();
        pcm.extend_from_slice(trim.keep(&pkt, &block[..n * ch]));
    }
    (ch, pcm)
}

#[test]
fn padding_frames_past_the_xing_length_end_the_stream() {
    let pcm = support::sine_pcm(440.0, RATE, 2, 6 * 44_100, 0.5);
    let frames = encode_mp3(&pcm, 128);
    let total = frame_count(&frames);
    // Taggers and rippers leave runs of filler frames after the declared
    // length; more of them than the decoder's empty-packet cap.
    let declared = total - 100;
    let mut file = xing_frame(&frames, declared, u32::try_from(frames.len()).unwrap());
    file.extend_from_slice(&frames);
    let tmp = support::TempAudio::write("mp3", &file).unwrap();

    for offset in [Duration::ZERO, Duration::from_secs(2)] {
        let cfg = config(TargetCodec::Opus, "mp3", offset, true);
        let out = transcode(tmp.open().unwrap(), &cfg)
            .unwrap_or_else(|code| panic!("transcode at {offset:?} failed with {code}"));
        assert_eq!(out.actual_start, offset);
        assert_eq!(
            out.content_length,
            Some(u64::try_from(out.bytes.len()).unwrap())
        );
        assert!(!out.mismatch, "declared length and delivered audio differ");
        let (ch, decoded) = decode_ogg_opus(&out.bytes);
        let kept = u64::from(declared * SAMPLES_PER_FRAME) - offset.as_secs() * u64::from(RATE);
        let expected = exact_output_frames(kept, RATE, 48_000);
        assert_eq!(u64::try_from(decoded.len() / ch).unwrap(), expected);
    }
}

#[test]
fn vbr_seek_without_toc_lands_on_the_requested_time() {
    // 10 s of 440 Hz at 320 kbps, then 10 s of 1100 Hz at 64 kbps: the byte
    // midpoint of the file is still inside the first tone.
    let loud = encode_mp3(&support::sine_pcm(440.0, RATE, 2, 10 * 44_100, 0.5), 320);
    let quiet = encode_mp3(&support::sine_pcm(1_100.0, RATE, 2, 10 * 44_100, 0.5), 64);
    let total = frame_count(&loud) + frame_count(&quiet);
    let audio_bytes = u32::try_from(loud.len() + quiet.len()).unwrap();
    let mut file = xing_frame(&loud, total, audio_bytes);
    file.extend_from_slice(&loud);
    file.extend_from_slice(&quiet);
    let tmp = support::TempAudio::write("mp3", &file).unwrap();

    let offset = Duration::from_secs(12);
    let out = transcode(
        tmp.open().unwrap(),
        &config(TargetCodec::Opus, "mp3", offset, false),
    )
    .unwrap();
    assert_eq!(out.actual_start, offset);
    let (ch, decoded) = decode_ogg_opus(&out.bytes);
    let first_second = &decoded[..48_000 * ch];
    let at_1100 = support::goertzel_magnitude(first_second, ch, 48_000, 1_100.0);
    let at_440 = support::goertzel_magnitude(first_second, ch, 48_000, 440.0);
    assert!(
        at_1100 > 0.2 && at_440 < 0.05,
        "audio at 12 s is the wrong tone: 1100 Hz {at_1100:.3}, 440 Hz {at_440:.3}"
    );
    // 8 s of the second tone remain.
    let remaining = decoded.len() / ch;
    assert!(
        remaining.abs_diff(8 * 48_000) < 48_000 / 10,
        "{remaining} samples after the seek"
    );
}
