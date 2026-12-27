//! Bounded, in-process audio extraction through the dynamically linked libav API.
use ffmpeg_next as av;
use std::{
    io::Write,
    path::Path,
    time::{Duration, Instant},
};

pub fn initialize() -> Result<(), String> {
    av::init().map_err(|_| "libav_initialization_failed".into())
}

pub fn versions() -> (String, String) {
    (
        version("libavcodec", av::codec::version()),
        version("libavformat", av::format::version()),
    )
}

fn version(name: &str, value: u32) -> String {
    format!(
        "{name}-{}.{}.{}",
        value >> 16,
        (value >> 8) & 255,
        value & 255
    )
}

pub fn has_audio(path: &Path) -> Result<bool, String> {
    let deadline = Instant::now() + Duration::from_secs(20);
    let input = av::format::input_with_interrupt(path, move || Instant::now() >= deadline)
        .map_err(|_| "libav_input_open_failed")?;
    Ok(input
        .streams()
        .any(|stream| stream.parameters().medium() == av::media::Type::Audio))
}

/// Decode only the requested time interval and return mono 16 kHz PCM WAV.
/// Output storage is capped at 1 MB (the worker's existing Whisper limit).
pub fn extract_window(path: &Path, start_ms: i64, duration_ms: i64) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + Duration::from_secs(120);
    let input = av::format::input_with_interrupt(path, move || Instant::now() >= deadline)
        .map_err(|_| "libav_input_open_failed")?;
    let mut input = input;
    let stream = input
        .streams()
        .best(av::media::Type::Audio)
        .ok_or("libav_audio_stream_missing")?;
    let stream_index = stream.index();
    let time_base = stream.time_base();
    let stream_start = stream.start_time();
    let stream_start_seconds = if stream_start == i64::MIN {
        0.0
    } else {
        stream_start as f64 * f64::from(time_base)
    };
    let params = stream.parameters();
    let mut decoder = av::codec::context::Context::from_parameters(params)
        .map_err(|_| "libav_decoder_setup_failed")?
        .decoder()
        .audio()
        .map_err(|_| "libav_decoder_setup_failed")?;
    let seek_us = ((stream_start_seconds + start_ms as f64 / 1000.0) * 1_000_000.0)
        .clamp(i64::MIN as f64, i64::MAX as f64) as i64;
    input
        .seek(seek_us, ..seek_us)
        .map_err(|_| "libav_seek_failed")?;
    decoder.flush();
    let layout = decoder.channel_layout();
    let layout = if layout.is_empty() {
        av::ChannelLayout::default(decoder.channels() as i32)
    } else {
        layout
    };
    let mut resampler = av::software::resampling::Context::get(
        decoder.format(),
        layout,
        decoder.rate(),
        av::format::Sample::I16(av::format::sample::Type::Packed),
        av::ChannelLayout::MONO,
        16_000,
    )
    .map_err(|_| "libav_resampler_setup_failed")?;

    let requested_start = start_ms as f64 / 1000.0;
    let requested_end = requested_start + duration_ms as f64 / 1000.0;
    const HEADER: usize = 44;
    let mut wav = Vec::with_capacity(HEADER + (duration_ms.clamp(0, 30_000) as usize) * 32);
    wav.resize(HEADER, 0);
    let mut decoded = av::frame::Audio::empty();
    let mut finished_window = false;
    for (packet_stream, packet) in input.packets() {
        if Instant::now() >= deadline {
            return Err("libav_decode_timeout".into());
        }
        if packet_stream.index() != stream_index {
            continue;
        }
        decoder
            .send_packet(&packet)
            .map_err(|_| "libav_packet_decode_failed")?;
        while decoder.receive_frame(&mut decoded).is_ok() {
            let ts = decoded.timestamp().or_else(|| decoded.pts()).unwrap_or(0);
            let frame_start = ts as f64 * f64::from(time_base) - stream_start_seconds;
            if frame_start > requested_end + 0.25 {
                finished_window = true;
                break;
            }
            let mut converted = av::frame::Audio::empty();
            resampler
                .run(&decoded, &mut converted)
                .map_err(|_| "libav_resample_failed")?;
            let data = converted.data(0);
            let frame_samples = converted.samples();
            let frame_end = frame_start + frame_samples as f64 / 16_000.0;
            let keep_start = ((requested_start - frame_start).max(0.0) * 16_000.0).ceil() as usize;
            let keep_end =
                ((requested_end.min(frame_end) - frame_start).max(0.0) * 16_000.0).ceil() as usize;
            let lo = keep_start.min(frame_samples) * 2;
            let hi = keep_end
                .min(frame_samples)
                .max(keep_start.min(frame_samples))
                * 2;
            if wav.len().saturating_add(hi.saturating_sub(lo)) > HEADER + 1_000_000 {
                return Err("libav_output_limit_exceeded".into());
            }
            wav.extend_from_slice(&data[lo..hi]);
            if frame_end >= requested_end {
                finished_window = true;
                break;
            }
        }
        if finished_window {
            break;
        }
    }
    if wav.len() == HEADER {
        return Err("libav_no_audio_samples".into());
    }
    let len = (wav.len() - HEADER) as u32;
    let mut file = &mut wav[..HEADER];
    file.write_all(b"RIFF")
        .and_then(|_| file.write_all(&(36 + len).to_le_bytes()))
        .and_then(|_| file.write_all(b"WAVEfmt "))
        .and_then(|_| file.write_all(&16u32.to_le_bytes()))
        .and_then(|_| file.write_all(&1u16.to_le_bytes()))
        .and_then(|_| file.write_all(&1u16.to_le_bytes()))
        .and_then(|_| file.write_all(&16_000u32.to_le_bytes()))
        .and_then(|_| file.write_all(&32_000u32.to_le_bytes()))
        .and_then(|_| file.write_all(&2u16.to_le_bytes()))
        .and_then(|_| file.write_all(&16u16.to_le_bytes()))
        .and_then(|_| file.write_all(b"data"))
        .and_then(|_| file.write_all(&len.to_le_bytes()))
        .map_err(|_| "libav_output_write_failed")?;
    debug_assert!(file.is_empty());
    Ok(wav)
}

#[cfg(test)]
mod fixture_tests {
    use super::*;
    #[test]
    fn decode_repository_fmp4_at_nonzero_and_eof() {
        let input = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/contracts/tests/fixtures/fmp4-audio.mp4");
        assert!(has_audio(&input).unwrap());
        for (offset, duration) in [(500, 300), (900, 300)] {
            let bytes = extract_window(&input, offset, duration).unwrap();
            assert_eq!(
                super::super::wav_to_mono_s16le_16khz(&bytes, true)
                    .unwrap()
                    .len()
                    * 2,
                bytes.len() - 44
            );
            assert!(
                super::super::wav_to_mono_s16le_16khz(&bytes, false)
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(&bytes[..4], b"RIFF");
            assert!(bytes.len() > 44 && bytes.len() <= 1_000_044);
            if offset == 900 {
                assert!(bytes.len() < 44 + duration as usize * 32);
            }
        }
    }
}
