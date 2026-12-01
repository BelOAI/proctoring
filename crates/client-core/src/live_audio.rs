//! Bounded-format conversion for low-latency live microphone publication.

use std::collections::VecDeque;
use thiserror::Error;

const OUTPUT_RATE: u32 = 48_000;
const FRAME_SAMPLES: usize = OUTPUT_RATE as usize / 100;
const MIN_INPUT_RATE: u32 = 8_000;
const MAX_INPUT_RATE: u32 = 192_000;
const MAX_INPUT_CHUNK_NS: u64 = 250_000_000;
const MAX_CHANNELS: u16 = 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PcmSampleFormat {
    Integer,
    Float,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimedMonoFrame {
    pub timestamp_ns: u64,
    pub samples: [i16; FRAME_SAMPLES],
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum LiveAudioError {
    #[error("unsupported or invalid microphone PCM format")]
    InvalidFormat,
    #[error("microphone audio packet exceeds the configured bound")]
    TooLarge,
}

/// Reassembles captured WASAPI chunks into 10 ms, 48 kHz mono LiveKit frames.
/// Capture timestamps remain attached to each frame for gap detection and
/// diagnostics; conversion never alters the recorder's original packet.
#[derive(Default)]
pub struct LiveAudioFrameAssembler {
    samples: VecDeque<i16>,
    next_timestamp_ns: Option<u64>,
    expected_input_end_ns: Option<u64>,
}

impl LiveAudioFrameAssembler {
    pub fn push(
        &mut self,
        timestamp_ns: u64,
        sample_rate: u32,
        channels: u16,
        bits_per_sample: u16,
        format: PcmSampleFormat,
        block_align: u32,
        bytes: &[u8],
    ) -> Result<Vec<TimedMonoFrame>, LiveAudioError> {
        if bytes.len() > 4 * 1024 * 1024 {
            return Err(LiveAudioError::TooLarge);
        }
        let bytes_per_sample = match bits_per_sample {
            16 => 2,
            24 => 3,
            32 => 4,
            64 if format == PcmSampleFormat::Float => 8,
            _ => return Err(LiveAudioError::InvalidFormat),
        };
        let expected_align = (channels as usize)
            .checked_mul(bytes_per_sample)
            .ok_or(LiveAudioError::InvalidFormat)?;
        if !(MIN_INPUT_RATE..=MAX_INPUT_RATE).contains(&sample_rate)
            || channels == 0
            || channels > MAX_CHANNELS
            || block_align as usize != expected_align
            || bytes.len() % expected_align != 0
            || (format == PcmSampleFormat::Float && !matches!(bits_per_sample, 32 | 64))
        {
            return Err(LiveAudioError::InvalidFormat);
        }
        let input_frames = bytes.len() / expected_align;
        if input_frames == 0 {
            return Ok(Vec::new());
        }
        let input_duration_ns = (input_frames as u128 * 1_000_000_000_u128 / sample_rate as u128)
            .min(u64::MAX as u128) as u64;
        if input_duration_ns > MAX_INPUT_CHUNK_NS {
            return Err(LiveAudioError::TooLarge);
        }
        if let Some(expected) = self.expected_input_end_ns
            && timestamp_ns > expected.saturating_add(250_000_000)
        {
            self.samples.clear();
            self.next_timestamp_ns = None;
        }

        let mono = decode_mono(
            bytes,
            input_frames,
            channels as usize,
            bits_per_sample,
            bytes_per_sample,
            format,
        );
        let output = resample_linear(&mono, sample_rate);
        if self.next_timestamp_ns.is_none() {
            self.next_timestamp_ns = Some(timestamp_ns);
        }
        self.samples.extend(output);
        self.expected_input_end_ns = Some(timestamp_ns.saturating_add(input_duration_ns));

        let mut frames = Vec::new();
        while self.samples.len() >= FRAME_SAMPLES {
            let mut samples = [0_i16; FRAME_SAMPLES];
            for sample in &mut samples {
                *sample = self.samples.pop_front().expect("frame size checked");
            }
            let frame_timestamp = self.next_timestamp_ns.unwrap_or(timestamp_ns);
            frames.push(TimedMonoFrame {
                timestamp_ns: frame_timestamp,
                samples,
            });
            self.next_timestamp_ns = Some(frame_timestamp.saturating_add(10_000_000));
        }
        Ok(frames)
    }

    pub fn reset(&mut self) {
        self.samples.clear();
        self.next_timestamp_ns = None;
        self.expected_input_end_ns = None;
    }
}

fn decode_mono(
    bytes: &[u8],
    frames: usize,
    channels: usize,
    bits: u16,
    sample_bytes: usize,
    format: PcmSampleFormat,
) -> Vec<f32> {
    (0..frames)
        .map(|frame| {
            let mut sum = 0.0_f32;
            for channel in 0..channels {
                let offset = (frame * channels + channel) * sample_bytes;
                let sample = &bytes[offset..offset + sample_bytes];
                sum += match (format, bits) {
                    (PcmSampleFormat::Integer, 16) => {
                        i16::from_le_bytes([sample[0], sample[1]]) as f32 / 32768.0
                    }
                    (PcmSampleFormat::Integer, 24) => {
                        let raw = (sample[0] as i32)
                            | ((sample[1] as i32) << 8)
                            | ((sample[2] as i32) << 16);
                        let signed = (raw << 8) >> 8;
                        signed as f32 / 8_388_608.0
                    }
                    (PcmSampleFormat::Integer, 32) => {
                        i32::from_le_bytes(sample.try_into().expect("sample width checked")) as f32
                            / 2_147_483_648.0
                    }
                    (PcmSampleFormat::Float, 32) => {
                        f32::from_le_bytes(sample.try_into().expect("sample width checked"))
                    }
                    (PcmSampleFormat::Float, 64) => {
                        f64::from_le_bytes(sample.try_into().expect("sample width checked")) as f32
                    }
                    _ => 0.0,
                };
            }
            (sum / channels as f32).clamp(-1.0, 1.0)
        })
        .collect()
}

fn resample_linear(input: &[f32], input_rate: u32) -> Vec<i16> {
    if input.is_empty() {
        return Vec::new();
    }
    let output_len = (input.len() as u128 * OUTPUT_RATE as u128 / input_rate as u128)
        .min(OUTPUT_RATE as u128 * 10)
        .max(1) as usize;
    (0..output_len)
        .map(|index| {
            let position = index as f64 * input_rate as f64 / OUTPUT_RATE as f64;
            let left = (position.floor() as usize).min(input.len() - 1);
            let right = (left + 1).min(input.len() - 1);
            let fraction = (position - left as f64) as f32;
            let value = input[left] + (input[right] - input[left]) * fraction;
            (value.clamp(-1.0, 1.0) * 32767.0).round() as i16
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_interleaved_float_stereo_and_resamples_to_timed_ten_ms_frames() {
        let samples = (0..1920)
            .flat_map(|index| {
                let value = if index % 2 == 0 { 0.5_f32 } else { -0.5_f32 };
                value.to_le_bytes()
            })
            .collect::<Vec<_>>();
        let mut assembler = LiveAudioFrameAssembler::default();
        let frames = assembler
            .push(
                100_000_000,
                48_000,
                2,
                32,
                PcmSampleFormat::Float,
                8,
                &samples,
            )
            .unwrap();
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].timestamp_ns, 100_000_000);
        assert_eq!(frames[1].timestamp_ns, 110_000_000);
        assert!(frames.iter().all(|frame| frame.samples[0].abs() <= 2));
    }

    #[test]
    fn converts_pcm_integer_and_rejects_malformed_capture_blocks() {
        let input = (0..480)
            .flat_map(|index| {
                let value = if index % 2 == 0 {
                    16_384_i16
                } else {
                    -16_384_i16
                };
                value.to_le_bytes()
            })
            .collect::<Vec<_>>();
        let mut assembler = LiveAudioFrameAssembler::default();
        let frames = assembler
            .push(1, 48_000, 1, 16, PcmSampleFormat::Integer, 2, &input)
            .unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].samples[0], 16_384);
        assert_eq!(frames[0].samples[1], -16_384);
        assert_eq!(
            assembler.push(2, 48_000, 2, 32, PcmSampleFormat::Float, 4, &[0; 8]),
            Err(LiveAudioError::InvalidFormat)
        );
    }

    #[test]
    fn rejects_microphone_chunks_with_unbounded_duration_or_too_low_rate() {
        let mut assembler = LiveAudioFrameAssembler::default();
        let overlong = vec![0; 48_000 * 2]; // 500 ms at 48 kHz mono PCM16.
        assert_eq!(
            assembler.push(1, 48_000, 1, 16, PcmSampleFormat::Integer, 2, &overlong),
            Err(LiveAudioError::TooLarge)
        );
        assert_eq!(
            assembler.push(1, 100, 1, 16, PcmSampleFormat::Integer, 2, &[0; 2]),
            Err(LiveAudioError::InvalidFormat)
        );
    }

    #[test]
    fn discontinuity_reanchors_frame_timestamps_and_discards_partial_audio() {
        let mut assembler = LiveAudioFrameAssembler::default();
        let silence = vec![0; 960 * 2];
        let first = assembler
            .push(1_000, 48_000, 1, 16, PcmSampleFormat::Integer, 2, &silence)
            .unwrap();
        assert_eq!(first[0].timestamp_ns, 1_000);
        let next = assembler
            .push(
                500_000_000,
                48_000,
                1,
                16,
                PcmSampleFormat::Integer,
                2,
                &silence,
            )
            .unwrap();
        assert_eq!(next[0].timestamp_ns, 500_000_000);
    }
}
