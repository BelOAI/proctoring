//! CI-only encoder adapter for deterministic virtual capture events.
use crate::{
    capture::{CaptureEvent, SourceKind},
    linux_fmp4::{Fmp4Encoder, SourceFormat},
};
use ffmpeg_next as ffmpeg;
use proctoring_contracts::fmp4::{self, TrackKind};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

const VIDEO_SIZE: u32 = 64;
const VIDEO_FPS: u64 = 30;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EncodedMetadata {
    pub source_id: String,
    pub source_kind: &'static str,
    pub output_path: PathBuf,
    pub byte_length: u64,
    pub interval_start_ns: u64,
    pub interval_end_ns: u64,
    pub sha256: String,
    pub decode_verified: bool,
    pub decode_status: &'static str,
}

enum Input<'a> {
    Video {
        timestamp_ns: u64,
        width: u32,
        height: u32,
        rgba: &'a [u8],
    },
    Audio {
        timestamp_ns: u64,
        sample_rate: u32,
        channels: u16,
        samples: &'a [i16],
    },
}

/// Encode matching synthetic events as one self-contained fMP4 media track.
pub(crate) fn encode_virtual_segment(
    source_id: &str,
    kind: SourceKind,
    events: &[CaptureEvent],
    output_path: &Path,
    interval: Duration,
) -> Result<EncodedMetadata, String> {
    validate_interval(interval)?;
    let mut inputs = events
        .iter()
        .filter_map(|event| matching_input(source_id, kind, event))
        .collect::<Result<Vec<_>, _>>()?;
    inputs.sort_by_key(|input| match input {
        Input::Video { timestamp_ns, .. } | Input::Audio { timestamp_ns, .. } => *timestamp_ns,
    });
    let first_ns = inputs
        .first()
        .map(input_timestamp)
        .ok_or("no matching virtual media events")?;
    let last_ns = inputs.last().map(input_timestamp).unwrap();
    if last_ns.saturating_sub(first_ns) > interval.as_nanos().min(u64::MAX as u128) as u64 {
        return Err("virtual events exceed the requested segment interval".into());
    }

    let track_kind = match kind {
        SourceKind::Camera | SourceKind::Display => TrackKind::Video,
        SourceKind::Microphone | SourceKind::SystemAudio => TrackKind::Audio,
    };
    match track_kind {
        TrackKind::Video => encode_video(&inputs, output_path)?,
        TrackKind::Audio => encode_audio(&inputs, output_path)?,
    }

    let bytes = fs::read(output_path)
        .map_err(|error| format!("could not read encoded virtual segment: {error}"))?;
    fmp4::validate(&bytes, track_kind)
        .map_err(|error| format!("encoded virtual segment failed fMP4 validation: {error}"))?;
    let decoded_frames = decode_track(output_path, track_kind)?;
    let interval_end_ns = last_ns.saturating_add(match track_kind {
        TrackKind::Video => 1_000_000_000 / VIDEO_FPS,
        TrackKind::Audio => inputs
            .last()
            .and_then(|input| match input {
                Input::Audio {
                    sample_rate,
                    channels,
                    samples,
                    ..
                } => Some(
                    (samples.len() as u64 / u64::from(*channels)).saturating_mul(1_000_000_000)
                        / u64::from(*sample_rate),
                ),
                _ => None,
            })
            .unwrap_or(0),
    });
    let elapsed = interval_end_ns.saturating_sub(first_ns);
    if elapsed > interval.as_nanos().min(u64::MAX as u128) as u64 {
        return Err("encoded virtual segment exceeds the requested interval".into());
    }
    Ok(EncodedMetadata {
        source_id: source_id.to_owned(),
        source_kind: source_kind_name(kind),
        output_path: output_path.to_owned(),
        byte_length: bytes.len() as u64,
        interval_start_ns: first_ns,
        interval_end_ns,
        sha256: hex::encode(Sha256::digest(&bytes)),
        decode_verified: decoded_frames > 0,
        decode_status: "decoded",
    })
}

fn validate_interval(interval: Duration) -> Result<(), String> {
    if interval.is_zero() || interval > Duration::from_millis(fmp4::MAX_OBJECT_DURATION_MS as u64) {
        return Err("virtual segment interval must be between 1 ns and 30 seconds".into());
    }
    Ok(())
}

fn source_kind_name(kind: SourceKind) -> &'static str {
    match kind {
        SourceKind::Camera => "camera",
        SourceKind::Display => "display",
        SourceKind::Microphone => "microphone",
        SourceKind::SystemAudio => "system_audio",
    }
}

fn matching_input<'a>(
    source_id: &str,
    kind: SourceKind,
    event: &'a CaptureEvent,
) -> Option<Result<Input<'a>, String>> {
    match (kind, event) {
        (
            SourceKind::Camera | SourceKind::Display,
            CaptureEvent::VideoFrame {
                frame,
                width,
                height,
                rgba,
            },
        ) if frame.source_id == source_id => Some((|| {
            let expected = (*width as usize)
                .checked_mul(*height as usize)
                .and_then(|pixels| pixels.checked_mul(4))
                .ok_or("virtual RGBA dimensions overflow")?;
            if *width == 0 || *height == 0 || rgba.len() != expected {
                return Err("virtual RGBA frame dimensions do not match its pixels".into());
            }
            Ok(Input::Video {
                timestamp_ns: frame.timestamp_ns,
                width: *width,
                height: *height,
                rgba,
            })
        })()),
        (
            SourceKind::Microphone | SourceKind::SystemAudio,
            CaptureEvent::AudioSamples {
                timestamp_ns,
                source_id: event_source,
                sample_rate_hz,
                channels,
                pcm_i16,
            },
        ) if event_source == source_id => Some((|| {
            if *sample_rate_hz == 0
                || *channels == 0
                || pcm_i16.is_empty()
                || pcm_i16.len() % usize::from(*channels) != 0
            {
                return Err("virtual PCM sample configuration is invalid".into());
            }
            Ok(Input::Audio {
                timestamp_ns: *timestamp_ns,
                sample_rate: *sample_rate_hz,
                channels: *channels,
                samples: pcm_i16,
            })
        })()),
        _ => None,
    }
}

fn input_timestamp(input: &Input<'_>) -> u64 {
    match input {
        Input::Video { timestamp_ns, .. } | Input::Audio { timestamp_ns, .. } => *timestamp_ns,
    }
}

fn decode_track(path: &Path, kind: TrackKind) -> Result<u64, String> {
    let mut input = ffmpeg::format::input(&path)
        .map_err(|error| format!("could not open encoded fMP4 for decode validation: {error}"))?;
    let media_type = match kind {
        TrackKind::Video => ffmpeg::media::Type::Video,
        TrackKind::Audio => ffmpeg::media::Type::Audio,
    };
    let stream = input
        .streams()
        .best(media_type)
        .ok_or("encoded fMP4 has no track for decode validation")?;
    let stream_index = stream.index();
    let context = ffmpeg::codec::context::Context::from_parameters(stream.parameters())
        .map_err(|error| format!("could not create decoder context: {error}"))?;
    let mut decoder = match kind {
        TrackKind::Video => context
            .decoder()
            .video()
            .map(|decoder| decoder.0)
            .map_err(|error| format!("could not open encoded video decoder: {error}"))?,
        TrackKind::Audio => context
            .decoder()
            .audio()
            .map(|decoder| decoder.0)
            .map_err(|error| format!("could not open encoded audio decoder: {error}"))?,
    };
    let mut decoded = 0_u64;
    for (stream, packet) in input.packets() {
        if stream.index() != stream_index {
            continue;
        }
        decoder
            .send_packet(&packet)
            .map_err(|error| format!("decoder rejected an encoded packet: {error}"))?;
        decoded = decoded.saturating_add(receive_decoded(&mut decoder, media_type)?);
    }
    decoder
        .send_eof()
        .map_err(|error| format!("decoder could not flush the encoded track: {error}"))?;
    decoded = decoded.saturating_add(receive_decoded(&mut decoder, media_type)?);
    if decoded == 0 {
        return Err("encoded fMP4 track produced no decoded frames".into());
    }
    Ok(decoded)
}

fn receive_decoded(
    decoder: &mut ffmpeg::decoder::Opened,
    kind: ffmpeg::media::Type,
) -> Result<u64, String> {
    let mut count = 0_u64;
    loop {
        let result = match kind {
            ffmpeg::media::Type::Video => {
                let mut frame = ffmpeg::frame::Video::empty();
                decoder.receive_frame(&mut frame).map(|()| ())
            }
            ffmpeg::media::Type::Audio => {
                let mut frame = ffmpeg::frame::Audio::empty();
                decoder.receive_frame(&mut frame).map(|()| ())
            }
            _ => return Err("unsupported track kind during decoder validation".into()),
        };
        match result {
            Ok(()) => count = count.saturating_add(1),
            Err(ffmpeg::Error::Eof)
            | Err(ffmpeg::Error::Other {
                errno: ffmpeg::error::EAGAIN,
            }) => break,
            Err(error) => return Err(format!("could not decode encoded media frame: {error}")),
        }
    }
    Ok(count)
}

fn encode_video(inputs: &[Input<'_>], path: &Path) -> Result<(), String> {
    let mut encoder = Fmp4Encoder::create(
        path,
        SourceFormat::Video {
            width: VIDEO_SIZE,
            height: VIDEO_SIZE,
            pixel_format: "rgba",
        },
    )?;
    let mut previous: Option<(u64, Vec<u8>)> = None;
    for input in inputs {
        let Input::Video {
            timestamp_ns,
            width,
            height,
            rgba,
            ..
        } = input
        else {
            return Err("virtual video source contains audio input".into());
        };
        let scaled = scale_rgba(rgba, *width, *height)?;
        if let Some((previous_ns, previous_rgba)) = &previous {
            let elapsed_ns = timestamp_ns.saturating_sub(*previous_ns);
            let frames_elapsed =
                (u128::from(elapsed_ns) * u128::from(VIDEO_FPS) / 1_000_000_000) as usize;
            for _ in 1..frames_elapsed.min((VIDEO_FPS * 30) as usize) {
                encoder.write_video(previous_rgba)?;
            }
        }
        encoder.write_video(&scaled)?;
        previous = Some((*timestamp_ns, scaled));
    }
    encoder.finish()
}

fn encode_audio(inputs: &[Input<'_>], path: &Path) -> Result<(), String> {
    let (sample_rate, channels) = inputs
        .iter()
        .find_map(|input| match input {
            Input::Audio {
                sample_rate,
                channels,
                ..
            } => Some((*sample_rate, *channels)),
            _ => None,
        })
        .ok_or("virtual audio source contains no PCM")?;
    let mut encoder = Fmp4Encoder::create(
        path,
        SourceFormat::Audio {
            sample_rate,
            channels,
        },
    )?;
    let mut previous_end_ns = None;
    for input in inputs {
        let Input::Audio {
            sample_rate: rate,
            channels: count,
            samples,
            ..
        } = input
        else {
            return Err("virtual audio source contains video input".into());
        };
        if *rate != sample_rate || *count != channels {
            return Err("virtual audio configuration changed within a segment".into());
        }
        if let Some(end_ns) = previous_end_ns {
            let gap_ns = input_timestamp(input).saturating_sub(end_ns);
            let gap_frames = (u128::from(gap_ns) * u128::from(sample_rate) / 1_000_000_000)
                .min(u128::from(sample_rate) * 30) as usize;
            if gap_frames > 0 {
                encoder.write_audio(&vec![0.0; gap_frames * usize::from(channels)])?;
            }
        }
        let floats = samples
            .iter()
            .map(|sample| f32::from(*sample) / f32::from(i16::MAX))
            .collect::<Vec<_>>();
        encoder.write_audio(&floats)?;
        let sample_frames = samples.len() / usize::from(channels);
        let sample_duration_ns = (sample_frames as u128 * 1_000_000_000 / u128::from(sample_rate))
            .min(u128::from(u64::MAX)) as u64;
        previous_end_ns = Some(input_timestamp(input).saturating_add(sample_duration_ns));
    }
    encoder.finish()
}

fn scale_rgba(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or("virtual RGBA dimensions overflow")?;
    if rgba.len() != expected {
        return Err("virtual RGBA frame dimensions do not match its pixels".into());
    }
    let mut output = vec![0; VIDEO_SIZE as usize * VIDEO_SIZE as usize * 4];
    for y in 0..VIDEO_SIZE as usize {
        for x in 0..VIDEO_SIZE as usize {
            let sx = x * width as usize / VIDEO_SIZE as usize;
            let sy = y * height as usize / VIDEO_SIZE as usize;
            let src = (sy * width as usize + sx) * 4;
            let dst = (y * VIDEO_SIZE as usize + x) * 4;
            output[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{CapturedFrame, CoverageEvent};

    #[test]
    fn selects_only_matching_typed_source_events_and_orders_them() {
        let rgba = vec![0x40, 0x80, 0xc0, 0xff].repeat(4);
        let frame = |source_id: &str, timestamp_ns| CapturedFrame {
            timestamp_ns,
            source_id: source_id.into(),
            payload: rgba.clone(),
        };
        let events = vec![
            CaptureEvent::Coverage(CoverageEvent::SourceUnavailable {
                source_id: "display:one".into(),
                timestamp_ns: 0,
                reason: "test".into(),
            }),
            CaptureEvent::VideoFrame {
                frame: frame("camera:wrong", 2),
                width: 2,
                height: 2,
                rgba: rgba.clone(),
            },
            CaptureEvent::VideoFrame {
                frame: frame("display:one", 5),
                width: 2,
                height: 2,
                rgba: rgba.clone(),
            },
            CaptureEvent::VideoFrame {
                frame: frame("display:one", 3),
                width: 2,
                height: 2,
                rgba,
            },
        ];
        let mut matching = events
            .iter()
            .filter_map(|event| matching_input("display:one", SourceKind::Display, event))
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        matching.sort_by_key(input_timestamp);
        assert_eq!(matching.len(), 2);
        assert_eq!(input_timestamp(&matching[0]), 3);
        assert_eq!(
            scale_rgba(&[1, 2, 3, 4].repeat(4), 2, 2).unwrap().len(),
            64 * 64 * 4
        );
        assert!(matching_input("display:one", SourceKind::Microphone, &events[2]).is_none());
    }

    #[test]
    fn rejects_interval_over_fmp4_profile_bound() {
        assert!(validate_interval(Duration::from_secs(31)).is_err());
        assert!(validate_interval(Duration::ZERO).is_err());
    }

    #[test]
    fn reports_system_audio_kind_in_capture_contract_spelling() {
        assert_eq!(source_kind_name(SourceKind::SystemAudio), "system_audio");
    }
}
