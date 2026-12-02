//! CI-only encoder adapter for deterministic virtual capture events.
use crate::capture::{CaptureEvent, SourceKind};
use proctoring_contracts::fmp4::{self, TrackKind};
use proctoring_windows_capture::Fmp4Encoder;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    ffi::c_void,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

const VIDEO_SIZE: u32 = 64;
const VIDEO_FPS: u64 = 30;
// Media Foundation's AAC encoder supports the common 48 kHz configuration;
// the virtual microphone fixture intentionally supplies 16 kHz PCM.
const OUTPUT_AUDIO_RATE: u32 = 48_000;
const HNS_PER_SECOND: u64 = 10_000_000;
const MF_VERSION: u32 = 0x0002_0070;
const MFSTARTUP_FULL: u32 = 0;
const COINIT_MULTITHREADED: u32 = 0;
const MF_SOURCE_READER_ANY_STREAM: u32 = u32::MAX - 1;
const MF_SOURCE_READERF_ERROR: u32 = 0x1;
const MF_SOURCE_READERF_ENDOFSTREAM: u32 = 0x2;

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
    inputs.sort_by_key(input_timestamp);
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
        TrackKind::Video => encode_video(&inputs, output_path, first_ns)?,
        TrackKind::Audio => encode_audio(&inputs, output_path, first_ns)?,
    }

    let bytes = fs::read(output_path)
        .map_err(|error| format!("could not read encoded virtual segment: {error}"))?;
    fmp4::validate(&bytes, track_kind)
        .map_err(|error| format!("encoded virtual segment failed fMP4 validation: {error}"))?;
    let decoded_samples = decode_with_media_foundation(output_path)?;
    let last_duration_ns = match inputs.last().unwrap() {
        Input::Video { .. } => 1_000_000_000 / VIDEO_FPS,
        Input::Audio {
            sample_rate,
            channels,
            samples,
            ..
        } => {
            (samples.len() as u64 / u64::from(*channels)).saturating_mul(1_000_000_000)
                / u64::from(*sample_rate)
        }
    };
    let interval_end_ns = last_ns.saturating_add(last_duration_ns);
    if interval_end_ns.saturating_sub(first_ns) > interval.as_nanos().min(u64::MAX as u128) as u64 {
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
        decode_verified: decoded_samples > 0,
        decode_status: "decoded_by_media_foundation",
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

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoInitializeEx(reserved: *mut c_void, concurrency_model: u32) -> i32;
    fn CoUninitialize();
}

#[link(name = "mfplat")]
unsafe extern "system" {
    fn MFStartup(version: u32, flags: u32) -> i32;
    fn MFShutdown() -> i32;
}

#[link(name = "mfreadwrite")]
unsafe extern "system" {
    fn MFCreateSourceReaderFromURL(
        url: *const u16,
        attributes: *mut c_void,
        reader: *mut *mut c_void,
    ) -> i32;
}

struct ComApartment;

impl ComApartment {
    fn open() -> Result<Self, String> {
        let status = unsafe { CoInitializeEx(std::ptr::null_mut(), COINIT_MULTITHREADED) };
        if status < 0 {
            return Err(format!(
                "COM initialization for decode validation failed: 0x{:08x}",
                status as u32
            ));
        }
        Ok(Self)
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

struct MfStartupGuard(bool);

impl MfStartupGuard {
    fn open() -> Result<Self, String> {
        let status = unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) };
        if status < 0 {
            return Err(format!(
                "Media Foundation startup for decode validation failed: 0x{:08x}",
                status as u32
            ));
        }
        Ok(Self(true))
    }

    fn finish(mut self) -> Result<(), String> {
        self.0 = false;
        let status = unsafe { MFShutdown() };
        if status < 0 {
            return Err(format!(
                "Media Foundation shutdown after decode validation failed: 0x{:08x}",
                status as u32
            ));
        }
        Ok(())
    }
}

impl Drop for MfStartupGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                let _ = MFShutdown();
            }
        }
    }
}

struct SourceReader(*mut c_void);

impl SourceReader {
    fn open(path: &Path) -> Result<Self, String> {
        let normalized_path = source_reader_path(path).map_err(|error| {
            format!("could not canonicalize fMP4 for decode validation: {error}")
        })?;
        let mut url = normalized_path.encode_utf16().collect::<Vec<_>>();
        url.push(0);
        let mut reader = std::ptr::null_mut();
        let status =
            unsafe { MFCreateSourceReaderFromURL(url.as_ptr(), std::ptr::null_mut(), &mut reader) };
        if status < 0 {
            return Err(format!(
                "Media Foundation could not open the encoded fMP4 at {normalized_path}: 0x{:08x}",
                status as u32
            ));
        }
        if reader.is_null() {
            return Err("Media Foundation returned a null source reader".into());
        }
        Ok(Self(reader))
    }

    fn read_sample(&self) -> Result<(u32, *mut c_void), String> {
        type ReadSample = unsafe extern "system" fn(
            *mut c_void,
            u32,
            u32,
            *mut u32,
            *mut u32,
            *mut i64,
            *mut *mut c_void,
        ) -> i32;
        let vtable = unsafe { *(self.0 as *mut *mut *mut c_void) };
        let call: ReadSample = unsafe { std::mem::transmute(*vtable.add(9)) };
        let mut actual_stream = 0;
        let mut flags = 0;
        let mut timestamp = 0;
        let mut sample = std::ptr::null_mut();
        let status = unsafe {
            call(
                self.0,
                MF_SOURCE_READER_ANY_STREAM,
                0,
                &mut actual_stream,
                &mut flags,
                &mut timestamp,
                &mut sample,
            )
        };
        if status < 0 {
            if !sample.is_null() {
                // SAFETY: ReadSample returned an owned COM sample pointer.
                unsafe { release_unknown(sample) };
            }
            return Err(format!(
                "Media Foundation SourceReader failed while decoding: 0x{:08x}",
                status as u32
            ));
        }
        if flags & MF_SOURCE_READERF_ERROR != 0 {
            if !sample.is_null() {
                // SAFETY: ReadSample returned an owned COM sample pointer.
                unsafe { release_unknown(sample) };
            }
            return Err("Media Foundation SourceReader reported a decode error flag".into());
        }
        Ok((flags, sample))
    }
}

fn source_reader_path(path: &Path) -> Result<String, std::io::Error> {
    let canonical = path.canonicalize()?.to_string_lossy().into_owned();
    Ok(strip_extended_path_prefix(&canonical))
}

fn strip_extended_path_prefix(canonical: &str) -> String {
    if let Some(unc) = canonical.strip_prefix("//?/UNC/") {
        format!(r"\\{unc}")
    } else if let Some(unc) = canonical.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(local) = canonical.strip_prefix("//?/") {
        local.to_owned()
    } else if let Some(local) = canonical.strip_prefix(r"\\?\") {
        local.to_owned()
    } else {
        canonical.to_owned()
    }
}

impl Drop for SourceReader {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: this object owns the valid source-reader interface until drop.
            unsafe { release_unknown(self.0) };
        }
    }
}

/// # Safety
/// `interface` must be a live COM interface pointer with a standard IUnknown vtable.
unsafe fn release_unknown(interface: *mut c_void) {
    type Release = unsafe extern "system" fn(*mut c_void) -> u32;
    // SAFETY: the caller guarantees a live COM interface; IUnknown::Release is slot 2.
    unsafe {
        let vtable = *(interface as *mut *mut *mut c_void);
        let release: Release = std::mem::transmute(*vtable.add(2));
        release(interface);
    }
}

fn decode_with_media_foundation(path: &Path) -> Result<u64, String> {
    let _apartment = ComApartment::open()?;
    let startup = MfStartupGuard::open()?;
    let reader = SourceReader::open(path)?;
    let mut decoded = 0_u64;
    let mut reached_end = false;
    while !reached_end {
        let (flags, sample) = reader.read_sample()?;
        if !sample.is_null() {
            decoded = decoded.saturating_add(1);
            // SAFETY: ReadSample returned an owned COM sample pointer.
            unsafe { release_unknown(sample) };
        }
        reached_end = flags & MF_SOURCE_READERF_ENDOFSTREAM != 0;
    }
    drop(reader);
    startup.finish()?;
    if decoded == 0 {
        return Err("Media Foundation SourceReader decoded no samples".into());
    }
    Ok(decoded)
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
            if !(8_000..=192_000).contains(sample_rate_hz)
                || !(1..=2).contains(channels)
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

fn encode_video(inputs: &[Input<'_>], path: &Path, base_timestamp_ns: u64) -> Result<(), String> {
    if !matches!(inputs.first(), Some(Input::Video { .. })) {
        return Err("virtual video source contains no frames".into());
    }
    let mut encoder = Fmp4Encoder::video(path, VIDEO_SIZE, VIDEO_SIZE, VIDEO_FPS as u32, 500_000)
        .map_err(|error| error.to_string())?;
    let mut frames = Vec::with_capacity(inputs.len());
    for input in inputs {
        let Input::Video {
            timestamp_ns,
            width,
            height,
            rgba,
        } = input
        else {
            return Err("virtual video source contains audio input".into());
        };
        frames.push((*timestamp_ns, rgba_to_bgra(rgba, *width, *height)?));
    }
    for (index, (timestamp_ns, bgra)) in frames.iter().enumerate() {
        let next = frames.get(index + 1).map(|frame| frame.0);
        let duration_ns = next
            .map(|next_ns| next_ns.saturating_sub(*timestamp_ns))
            .filter(|duration| *duration > 0)
            .unwrap_or(1_000_000_000 / VIDEO_FPS);
        let time_hns = ns_to_hns(timestamp_ns.saturating_sub(base_timestamp_ns))?;
        let duration_hns = ns_to_hns(duration_ns)?.max(1);
        encoder
            .write_video(bgra, time_hns, duration_hns)
            .map_err(|error| error.to_string())?;
    }
    encoder.finish().map_err(|error| error.to_string())
}

fn encode_audio(inputs: &[Input<'_>], path: &Path, base_timestamp_ns: u64) -> Result<(), String> {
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
    let mut encoder =
        Fmp4Encoder::audio(path, OUTPUT_AUDIO_RATE, 96_000).map_err(|error| error.to_string())?;
    for input in inputs {
        let Input::Audio {
            timestamp_ns,
            sample_rate: rate,
            channels: count,
            samples,
        } = input
        else {
            return Err("virtual audio source contains video input".into());
        };
        if *rate != sample_rate || *count != channels {
            return Err("virtual audio configuration changed within a segment".into());
        }
        let pcm = resample_stereo_pcm(samples, channels, sample_rate, OUTPUT_AUDIO_RATE)?;
        encoder
            .write_audio(
                &pcm,
                OUTPUT_AUDIO_RATE,
                ns_to_hns(timestamp_ns.saturating_sub(base_timestamp_ns))?,
            )
            .map_err(|error| error.to_string())?;
    }
    encoder.finish().map_err(|error| error.to_string())
}

fn ns_to_hns(ns: u64) -> Result<i64, String> {
    i64::try_from(ns / 100).map_err(|_| "virtual timestamp exceeds Media Foundation limits".into())
}

fn to_stereo_pcm(samples: &[i16], channels: u16) -> Result<Vec<u8>, String> {
    if channels == 0 || samples.is_empty() || samples.len() % usize::from(channels) != 0 {
        return Err("virtual PCM sample configuration is invalid".into());
    }
    let mut bytes = Vec::with_capacity(samples.len() * if channels == 1 { 4 } else { 2 });
    for frame in samples.chunks_exact(usize::from(channels)) {
        let left = frame[0];
        let right = if channels == 1 { left } else { frame[1] };
        bytes.extend_from_slice(&left.to_le_bytes());
        bytes.extend_from_slice(&right.to_le_bytes());
    }
    Ok(bytes)
}

fn resample_stereo_pcm(
    samples: &[i16],
    channels: u16,
    input_rate: u32,
    output_rate: u32,
) -> Result<Vec<u8>, String> {
    if input_rate == 0 || output_rate == 0 {
        return Err("virtual PCM sample rate must be nonzero".into());
    }
    let stereo = to_stereo_pcm(samples, channels)?;
    if input_rate == output_rate {
        return Ok(stereo);
    }

    let input_frames = stereo.len() / 4;
    let output_frames = usize::try_from(
        (input_frames as u128 * u128::from(output_rate) + u128::from(input_rate) / 2)
            / u128::from(input_rate),
    )
    .map_err(|_| "virtual PCM resampling size overflow")?;
    let output_bytes = output_frames
        .checked_mul(4)
        .ok_or("virtual PCM resampling size overflow")?;
    let mut output = Vec::with_capacity(output_bytes);
    for output_frame in 0..output_frames {
        // Deterministic nearest-neighbor conversion is sufficient for synthetic CI audio.
        let source_frame =
            (output_frame as u128 * u128::from(input_rate) / u128::from(output_rate)) as usize;
        let source_offset = source_frame.min(input_frames - 1) * 4;
        output.extend_from_slice(&stereo[source_offset..source_offset + 4]);
    }
    Ok(output)
}

fn rgba_to_bgra(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or("virtual RGBA dimensions overflow")?;
    if width == 0 || height == 0 || rgba.len() != expected {
        return Err("virtual RGBA frame dimensions do not match its pixels".into());
    }
    let mut bgra = vec![0; VIDEO_SIZE as usize * VIDEO_SIZE as usize * 4];
    for y in 0..VIDEO_SIZE as usize {
        for x in 0..VIDEO_SIZE as usize {
            let source = ((y * height as usize / VIDEO_SIZE as usize) * width as usize
                + x * width as usize / VIDEO_SIZE as usize)
                * 4;
            let target = (y * VIDEO_SIZE as usize + x) * 4;
            bgra[target..target + 4].copy_from_slice(&[
                rgba[source + 2],
                rgba[source + 1],
                rgba[source],
                rgba[source + 3],
            ]);
        }
    }
    Ok(bgra)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{CapturedFrame, CoverageEvent};

    #[test]
    fn converts_rgba_and_mono_pcm_to_media_foundation_input() {
        let bgra = rgba_to_bgra(&[10, 20, 30, 255].repeat(4), 2, 2).unwrap();
        assert_eq!(&bgra[..4], &[30, 20, 10, 255]);
        assert_eq!(bgra.len(), 64 * 64 * 4);
        assert_eq!(
            to_stereo_pcm(&[1, -2], 1).unwrap(),
            [
                1_i16.to_le_bytes(),
                1_i16.to_le_bytes(),
                (-2_i16).to_le_bytes(),
                (-2_i16).to_le_bytes()
            ]
            .concat()
        );
    }

    #[test]
    fn resamples_virtual_microphone_pcm_to_media_foundation_rate() {
        let pcm = resample_stereo_pcm(&[100, -200, 300], 1, 16_000, OUTPUT_AUDIO_RATE).unwrap();
        assert_eq!(pcm.len(), 3 * 3 * 4);
        let samples = pcm
            .chunks_exact(4)
            .map(|bytes| i16::from_le_bytes([bytes[0], bytes[1]]))
            .collect::<Vec<_>>();
        assert_eq!(
            samples,
            vec![100, 100, 100, -200, -200, -200, 300, 300, 300]
        );
    }

    #[test]
    fn ignores_other_sources_and_coverage_records() {
        let event = CaptureEvent::VideoFrame {
            frame: CapturedFrame {
                timestamp_ns: 1,
                source_id: "camera:other".into(),
                payload: vec![],
            },
            width: 1,
            height: 1,
            rgba: vec![0, 0, 0, 255],
        };
        let coverage = CaptureEvent::Coverage(CoverageEvent::SourceUnavailable {
            source_id: "camera:one".into(),
            timestamp_ns: 2,
            reason: "fixture".into(),
        });
        assert!(matching_input("camera:one", SourceKind::Camera, &event).is_none());
        assert!(matching_input("camera:one", SourceKind::Camera, &coverage).is_none());
        assert!(validate_interval(Duration::from_secs(31)).is_err());
    }

    #[test]
    fn removes_extended_windows_prefix_for_source_reader_paths() {
        assert_eq!(
            strip_extended_path_prefix(r"\\?\D:\runner\capture.mp4"),
            r"D:\runner\capture.mp4"
        );
        assert_eq!(
            strip_extended_path_prefix(r"\\?\UNC\server\share\capture.mp4"),
            r"\\server\share\capture.mp4"
        );
        assert_eq!(
            strip_extended_path_prefix(r"D:\runner\capture.mp4"),
            r"D:\runner\capture.mp4"
        );
    }

    #[test]
    fn reports_system_audio_kind_in_capture_contract_spelling() {
        assert_eq!(source_kind_name(SourceKind::SystemAudio), "system_audio");
    }
}
