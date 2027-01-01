//! Single-track fragmented MP4 writer backed by the native Media Foundation
//! sink and encoder transforms. The MP4 sink accepts encoded H.264/AAC while
//! SinkWriter supplies the platform encoder from raw BGRA/PCM input.

use std::{
    fs::OpenOptions,
    marker::PhantomData,
    path::{Path, PathBuf},
    ptr,
    rc::Rc,
};
use thiserror::Error;
use windows::{
    core::{Interface, HSTRING},
    Win32::{
        Media::MediaFoundation::*,
        System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED},
    },
};

const HNS_PER_SECOND: i64 = 10_000_000;

// COM requires each successful initialization to be balanced on the same
// thread. Keep the writer on the capture actor that created it.
struct ComApartment(PhantomData<Rc<()>>);

impl ComApartment {
    fn open() -> Result<Self, windows::core::Error> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        Ok(Self(PhantomData))
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

struct MfStartupGuard(bool);

impl Drop for MfStartupGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                let _ = MFShutdown();
            }
        }
    }
}

#[derive(Debug, Error)]
pub enum Fmp4EncoderError {
    #[error("Media Foundation operation failed: {0}")]
    Windows(#[from] windows::core::Error),
    #[error("could not encode sample: sample buffer exceeded Media Foundation limits")]
    SampleTooLarge,
    #[error("writer has already been finalized")]
    Finalized,
    #[error("sample does not match the configured media track")]
    WrongTrack,
    #[error("Media Foundation encoder did not expose the codec headers required by the MP4 sink")]
    CodecHeadersUnavailable,
    #[error("could not normalize Media Foundation fragmented MP4: {0}")]
    Normalization(String),
    #[error("encoder configuration or sample timing is invalid")]
    InvalidConfiguration,
    #[error("file operation failed: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Copy)]
enum Track {
    Video { width: u32, height: u32 },
    Audio { sample_rate: u32 },
}

/// One output file and exactly one media track.
pub struct Fmp4Encoder {
    writer: Option<IMFSinkWriter>,
    sink: Option<IMFMediaSink>,
    stream: u32,
    path: PathBuf,
    track: Track,
    audio_frames_written: u64,
    codec_headers_set: bool,
    mf_started: bool,
    _apartment: ComApartment,
}

impl Fmp4Encoder {
    pub fn video(
        path: &Path,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
    ) -> Result<Self, Fmp4EncoderError> {
        if width == 0
            || height == 0
            || width > 16_384
            || height > 16_384
            || fps == 0
            || bitrate == 0
        {
            return Err(Fmp4EncoderError::InvalidConfiguration);
        }
        Self::create(path, Track::Video { width, height }, fps, bitrate)
    }

    pub fn audio(path: &Path, sample_rate: u32, bitrate: u32) -> Result<Self, Fmp4EncoderError> {
        if !(8_000..=192_000).contains(&sample_rate) || bitrate == 0 {
            return Err(Fmp4EncoderError::InvalidConfiguration);
        }
        Self::create(path, Track::Audio { sample_rate }, 0, bitrate)
    }

    fn create(path: &Path, track: Track, fps: u32, bitrate: u32) -> Result<Self, Fmp4EncoderError> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?
            .sync_all()?;
        let apartment = ComApartment::open()?;
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
            let mut startup_guard = MfStartupGuard(true);

            let output_type = MFCreateMediaType()?;
            let input_type = MFCreateMediaType()?;
            match track {
                Track::Video { width, height } => {
                    output_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                    output_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
                    output_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
                    output_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_ratio(width, height))?;
                    output_type.SetUINT64(&MF_MT_FRAME_RATE, pack_ratio(fps, 1))?;
                    output_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_ratio(1, 1))?;
                    output_type
                        .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                    output_type
                        .SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base.0 as u32)?;

                    input_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                    input_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
                    input_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_ratio(width, height))?;
                    input_type.SetUINT64(&MF_MT_FRAME_RATE, pack_ratio(fps, 1))?;
                    input_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_ratio(1, 1))?;
                    input_type
                        .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                }
                Track::Audio { sample_rate } => {
                    output_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                    output_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
                    output_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
                    output_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)?;
                    output_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                    output_type.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bitrate / 8)?;
                    output_type.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
                    output_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
                    // MPEG-4 Audio Object Type 2 is AAC-LC.
                    output_type.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?;

                    input_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                    input_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
                    input_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
                    input_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)?;
                    input_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                    input_type.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
                    input_type.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, sample_rate * 4)?;
                }
            }

            let output_path = file_path(path)?;
            let byte_stream = MFCreateFile(
                MF_ACCESSMODE_READWRITE,
                MF_OPENMODE_RESET_IF_EXIST,
                MF_FILEFLAGS_NONE,
                &output_path,
            )?;
            let (video_type, audio_type) = match track {
                Track::Video { .. } => (Some(&output_type), None),
                Track::Audio { .. } => (None, Some(&output_type)),
            };
            // MFCreateFMPEG4MediaSink is explicitly a fragmented MP4 authoring sink.
            let sink = MFCreateFMPEG4MediaSink(&byte_stream, video_type, audio_type)?;
            let attributes: IMFAttributes = sink.cast()?;
            attributes.SetUINT64(&MF_MPEG4SINK_MIN_FRAGMENT_DURATION, 10_000_000)?;
            attributes.SetUINT32(&MF_MPEG4SINK_MOOV_BEFORE_MDAT, 1)?;

            let writer = MFCreateSinkWriterFromMediaSink(&sink, None)?;
            // MFCreateFMPEG4MediaSink already creates this fixed stream. The
            // sink writer exposes it as stream 0; AddStream would create a
            // second track in the same MP4.
            let stream = 0;
            writer.SetInputMediaType(stream, &input_type, None)?;
            let mut codec_headers_set = update_sink_codec_headers(&writer, &sink, stream, track)?;
            writer.BeginWriting()?;
            if !codec_headers_set {
                codec_headers_set = update_sink_codec_headers(&writer, &sink, stream, track)?;
            }
            startup_guard.0 = false;
            Ok(Self {
                writer: Some(writer),
                sink: Some(sink),
                stream,
                path: path.to_owned(),
                track,
                audio_frames_written: 0,
                codec_headers_set,
                mf_started: true,
                _apartment: apartment,
            })
        }
    }

    pub fn write_video(
        &mut self,
        bgra: &[u8],
        timestamp_hns: i64,
        duration_hns: i64,
    ) -> Result<(), Fmp4EncoderError> {
        let Track::Video { width, height } = self.track else {
            return Err(Fmp4EncoderError::WrongTrack);
        };
        if timestamp_hns < 0 || duration_hns <= 0 {
            return Err(Fmp4EncoderError::InvalidConfiguration);
        }
        let expected = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or(Fmp4EncoderError::SampleTooLarge)?;
        if bgra.len() != expected {
            return Err(Fmp4EncoderError::SampleTooLarge);
        }
        self.write_sample(bgra, timestamp_hns, duration_hns)
    }

    pub fn write_audio(
        &mut self,
        pcm: &[u8],
        sample_rate: u32,
        timestamp_hns: i64,
    ) -> Result<(), Fmp4EncoderError> {
        let Track::Audio {
            sample_rate: configured,
        } = self.track
        else {
            return Err(Fmp4EncoderError::WrongTrack);
        };
        if configured != sample_rate || sample_rate == 0 || timestamp_hns < 0 {
            return Err(Fmp4EncoderError::InvalidConfiguration);
        }
        if pcm.is_empty() || pcm.len() % 4 != 0 {
            return Err(Fmp4EncoderError::SampleTooLarge);
        }
        let frames = pcm.len() as u64 / 4;
        let start = self.audio_frames_written;
        let end = start.saturating_add(frames);
        let calculated_start =
            (start as u128 * HNS_PER_SECOND as u128 / sample_rate as u128) as i64;
        let calculated_end = (end as u128 * HNS_PER_SECOND as u128 / sample_rate as u128) as i64;
        self.audio_frames_written = end;
        self.write_sample(
            pcm,
            timestamp_hns,
            (calculated_end - calculated_start).max(1),
        )
    }

    fn write_sample(
        &mut self,
        bytes: &[u8],
        time: i64,
        duration: i64,
    ) -> Result<(), Fmp4EncoderError> {
        let length = u32::try_from(bytes.len()).map_err(|_| Fmp4EncoderError::SampleTooLarge)?;
        unsafe {
            let writer = self.writer.as_ref().ok_or(Fmp4EncoderError::Finalized)?;
            let buffer = MFCreateMemoryBuffer(length)?;
            let mut destination = ptr::null_mut();
            buffer.Lock(&mut destination, None, None)?;
            ptr::copy_nonoverlapping(bytes.as_ptr(), destination, bytes.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(length)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time)?;
            sample.SetSampleDuration(duration)?;
            writer.WriteSample(self.stream, &sample)?;
            if !self.codec_headers_set {
                self.codec_headers_set = update_sink_codec_headers(
                    writer,
                    self.sink.as_ref().ok_or(Fmp4EncoderError::Finalized)?,
                    self.stream,
                    self.track,
                )?;
                if !self.codec_headers_set {
                    return Err(Fmp4EncoderError::CodecHeadersUnavailable);
                }
            }
            Ok(())
        }
    }

    pub fn finish(mut self) -> Result<(), Fmp4EncoderError> {
        let finalize = self.writer.take().map(|writer| {
            let result = unsafe { writer.Finalize() };
            drop(writer);
            result
        });
        drop(self.sink.take());
        let shutdown = unsafe { MFShutdown() };
        self.mf_started = false;
        finalize.unwrap_or(Ok(()))?;
        shutdown?;
        let kind = match self.track {
            Track::Video { .. } => proctoring_contracts::fmp4::TrackKind::Video,
            Track::Audio { .. } => proctoring_contracts::fmp4::TrackKind::Audio,
        };
        crate::fmp4_normalize::normalize_file(&self.path, kind)
            .map_err(Fmp4EncoderError::Normalization)?;
        Ok(())
    }
}

/// The MP4 sink needs the encoder's negotiated codec configuration, not merely
/// the requested output type. Sink Writer exposes the actual per-stream MFT;
/// copy its generated sequence header/configuration to the matching sink stream
/// before the first sample so the sample description matches encoded payload.
fn update_sink_codec_headers(
    writer: &IMFSinkWriter,
    sink: &IMFMediaSink,
    stream: u32,
    track: Track,
) -> Result<bool, Fmp4EncoderError> {
    unsafe {
        let (major_type, subtype, header_attribute, required) = match track {
            Track::Video { .. } => (
                MFMediaType_Video,
                MFVideoFormat_H264,
                MF_MT_MPEG_SEQUENCE_HEADER,
                true,
            ),
            Track::Audio { .. } => (MFMediaType_Audio, MFAudioFormat_AAC, MF_MT_USER_DATA, false),
        };
        let writer_ex: IMFSinkWriterEx = writer.cast()?;
        let mut encoder_type = None;
        for transform_index in 0..8 {
            let mut transform = None;
            if writer_ex
                .GetTransformForStream(stream, transform_index, None, &mut transform)
                .is_err()
            {
                break;
            }
            let Some(transform) = transform else {
                break;
            };
            let Ok(output_type) = transform.GetOutputCurrentType(0) else {
                continue;
            };
            if output_type.GetGUID(&MF_MT_SUBTYPE).ok() == Some(subtype) {
                encoder_type = Some(output_type);
                break;
            }
        }
        let Some(encoder_type) = encoder_type else {
            return Ok(!required);
        };
        let Ok(blob_size) = encoder_type.GetBlobSize(&header_attribute) else {
            return if required { Ok(false) } else { Ok(true) };
        };
        if blob_size == 0 {
            return if required { Ok(false) } else { Ok(true) };
        }
        let mut header = vec![0; blob_size as usize];
        encoder_type.GetBlob(&header_attribute, &mut header, None)?;

        let (_sink_index, sink_id) = find_sink_stream(sink, major_type, subtype)?;
        #[cfg(test)]
        eprintln!(
            "Media Foundation stream mapping: writer stream={stream}, sink index={_sink_index}, sink id={sink_id}"
        );
        let sink_stream = sink.GetStreamSinkById(sink_id)?;
        let handler = sink_stream.GetMediaTypeHandler()?;
        handler.SetCurrentMediaType(&encoder_type)?;
        let stored_type = handler.GetCurrentMediaType()?;
        let stored_size = stored_type.GetBlobSize(&header_attribute)? as usize;
        let mut stored_header = vec![0; stored_size];
        stored_type.GetBlob(&header_attribute, &mut stored_header, None)?;
        if stored_header != header {
            return Err(Fmp4EncoderError::CodecHeadersUnavailable);
        }
        Ok(true)
    }
}

fn find_sink_stream(
    sink: &IMFMediaSink,
    major_type: windows::core::GUID,
    subtype: windows::core::GUID,
) -> Result<(u32, u32), Fmp4EncoderError> {
    unsafe {
        let count = sink.GetStreamSinkCount()?;
        for index in 0..count {
            let stream = sink.GetStreamSinkByIndex(index)?;
            let handler = stream.GetMediaTypeHandler()?;
            let media_type = handler.GetCurrentMediaType()?;
            if media_type.GetGUID(&MF_MT_MAJOR_TYPE).ok() == Some(major_type)
                && media_type.GetGUID(&MF_MT_SUBTYPE).ok() == Some(subtype)
            {
                return Ok((index, stream.GetIdentifier()?));
            }
        }
        Err(Fmp4EncoderError::CodecHeadersUnavailable)
    }
}

impl Drop for Fmp4Encoder {
    fn drop(&mut self) {
        if self.mf_started {
            // Release the sink writer before shutting down Media Foundation.
            drop(self.writer.take());
            unsafe {
                let _ = MFShutdown();
            }
            self.mf_started = false;
        }
    }
}

fn pack_ratio(numerator: u32, denominator: u32) -> u64 {
    ((numerator as u64) << 32) | denominator as u64
}

fn file_path(path: &Path) -> Result<HSTRING, Fmp4EncoderError> {
    let canonical = path.canonicalize()?.to_string_lossy().into_owned();
    Ok(HSTRING::from(file_path_from_canonical(&canonical)))
}

fn file_path_from_canonical(canonical: &str) -> String {
    // `canonicalize` on Windows may return an extended-length `\\?\` path,
    // which Media Foundation's file byte stream does not accept as a path.
    let canonical = if let Some(unc) = canonical.strip_prefix("//?/UNC/") {
        format!(r"\\{unc}")
    } else if let Some(unc) = canonical.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(local) = canonical.strip_prefix("//?/") {
        local.to_owned()
    } else if let Some(local) = canonical.strip_prefix(r"\\?\") {
        local.to_owned()
    } else {
        canonical.to_owned()
    };
    canonical
}

#[cfg(test)]
mod tests {
    use super::*;
    use proctoring_contracts::fmp4::{validate, TrackKind};
    use std::{
        fs,
        io::Read,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn output_path(label: &str) -> std::path::PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after Unix epoch")
            .as_nanos();
        let root = std::env::var_os("PROCTORING_FMP4_TEST_ARTIFACT_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        fs::create_dir_all(&root).expect("create test artifact directory");
        root.join(format!(
            "proctoring-{label}-{}-{nonce}.mp4",
            std::process::id()
        ))
    }

    fn assert_valid_file(path: &Path, kind: TrackKind, min_fragments: usize) {
        let mut file = std::fs::File::open(path).expect("Media Foundation output exists");
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .expect("read Media Foundation output");
        if let Err(error) = validate(&bytes, kind) {
            let mut offset = 0;
            let mut top_level = Vec::new();
            while offset + 8 <= bytes.len() {
                let size = u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap());
                if size < 8 || offset + size as usize > bytes.len() {
                    top_level.push(format!(
                        "invalid@{offset}: size={size}, type={:?}",
                        &bytes[offset + 4..offset + 8]
                    ));
                    break;
                }
                top_level.push(format!(
                    "{}@{offset}:{}",
                    String::from_utf8_lossy(&bytes[offset + 4..offset + 8]),
                    size
                ));
                offset += size as usize;
            }
            panic!(
                "Media Foundation output failed fmp4-v1 parser at {}: {error}; boxes={top_level:?}; first128={:02x?}",
                path.display(),
                &bytes[..bytes.len().min(128)]
            );
        }
        if min_fragments > 1 {
            let top = box_spans(&bytes, 0, bytes.len());
            let moofs = top
                .iter()
                .filter(|item| item.kind == *b"moof")
                .copied()
                .collect::<Vec<_>>();
            assert!(
                moofs.len() >= min_fragments,
                "expected at least {min_fragments} fragments, found {}",
                moofs.len()
            );
            let mut expected_decode_time = 0_u64;
            for moof in moofs {
                let traf = one_box(&bytes, moof, *b"traf");
                let tfdt = one_box(&bytes, traf, *b"tfdt");
                let body = tfdt.start + tfdt.header;
                let decode_time = match bytes[body] {
                    0 => u64::from(u32::from_be_bytes(
                        bytes[body + 4..body + 8].try_into().unwrap(),
                    )),
                    1 => u64::from_be_bytes(bytes[body + 4..body + 12].try_into().unwrap()),
                    version => panic!("unsupported tfdt version {version}"),
                };
                assert_eq!(decode_time, expected_decode_time);
                expected_decode_time += fragment_duration(&bytes, traf);
            }
        }
        fs::remove_file(path).expect("remove test output");
    }

    #[derive(Clone, Copy)]
    struct BoxSpan {
        kind: [u8; 4],
        start: usize,
        size: usize,
        header: usize,
    }

    fn box_spans(bytes: &[u8], start: usize, end: usize) -> Vec<BoxSpan> {
        let mut spans = Vec::new();
        let mut cursor = start;
        while cursor + 8 <= end {
            let short_size = u32::from_be_bytes(bytes[cursor..cursor + 4].try_into().unwrap());
            let kind = bytes[cursor + 4..cursor + 8].try_into().unwrap();
            let (size, header) = if short_size == 1 {
                (
                    u64::from_be_bytes(bytes[cursor + 8..cursor + 16].try_into().unwrap()) as usize,
                    16,
                )
            } else if short_size == 0 {
                (end - cursor, 8)
            } else {
                (short_size as usize, 8)
            };
            assert!(
                size >= header && cursor + size <= end,
                "invalid MP4 box size"
            );
            spans.push(BoxSpan {
                kind,
                start: cursor,
                size,
                header,
            });
            cursor += size;
        }
        assert_eq!(cursor, end, "invalid MP4 box boundary");
        spans
    }

    fn one_box(bytes: &[u8], parent: BoxSpan, kind: [u8; 4]) -> BoxSpan {
        let children = box_spans(
            bytes,
            parent.start + parent.header,
            parent.start + parent.size,
        );
        let mut matching = children.into_iter().filter(|item| item.kind == kind);
        let child = matching.next().expect("required MP4 child box");
        assert!(matching.next().is_none(), "duplicate MP4 child box");
        child
    }

    fn fragment_duration(bytes: &[u8], traf: BoxSpan) -> u64 {
        let tfhd = one_box(bytes, traf, *b"tfhd");
        let tfhd_body = tfhd.start + tfhd.header;
        let tfhd_flags =
            u32::from_be_bytes(bytes[tfhd_body..tfhd_body + 4].try_into().unwrap()) & 0x00ff_ffff;
        let mut tfhd_cursor = tfhd_body + 8;
        if tfhd_flags & 1 != 0 {
            tfhd_cursor += 8;
        }
        if tfhd_flags & 2 != 0 {
            tfhd_cursor += 4;
        }
        let default_duration = if tfhd_flags & 8 != 0 {
            u32::from_be_bytes(bytes[tfhd_cursor..tfhd_cursor + 4].try_into().unwrap())
        } else {
            0
        };
        let mut total = 0_u64;
        for trun in box_spans(bytes, traf.start + traf.header, traf.start + traf.size)
            .into_iter()
            .filter(|item| item.kind == *b"trun")
        {
            let body = trun.start + trun.header;
            let fullbox = u32::from_be_bytes(bytes[body..body + 4].try_into().unwrap());
            let flags = fullbox & 0x00ff_ffff;
            let count = u32::from_be_bytes(bytes[body + 4..body + 8].try_into().unwrap());
            let mut cursor = body + 8;
            if flags & 1 != 0 {
                cursor += 4;
            }
            if flags & 4 != 0 {
                cursor += 4;
            }
            for _ in 0..count {
                let duration = if flags & 0x100 != 0 {
                    let value = u32::from_be_bytes(bytes[cursor..cursor + 4].try_into().unwrap());
                    cursor += 4;
                    value
                } else {
                    default_duration
                };
                assert_ne!(duration, 0, "fragment sample has no duration");
                total += u64::from(duration);
                if flags & 0x200 != 0 {
                    cursor += 4;
                }
                if flags & 0x400 != 0 {
                    cursor += 4;
                }
                if flags & 0x800 != 0 {
                    cursor += 4;
                }
            }
            assert_eq!(cursor, trun.start + trun.size);
        }
        total
    }

    #[test]
    fn canonical_windows_paths_become_media_foundation_file_paths() {
        assert_eq!(
            file_path_from_canonical(r"C:\Users\Exam User\capture.mp4"),
            r"C:\Users\Exam User\capture.mp4"
        );
        assert_eq!(
            file_path_from_canonical(r"\\?\C:\capture.mp4"),
            r"C:\capture.mp4"
        );
        assert_eq!(
            file_path_from_canonical(r"\\?\UNC\server\share\capture.mp4"),
            r"\\server\share\capture.mp4"
        );
        assert_eq!(
            file_path_from_canonical(r"\\server\share\capture.mp4"),
            r"\\server\share\capture.mp4"
        );
    }

    #[test]
    fn video_rejects_zero_frame_rate_before_opening_media_foundation() {
        let path = output_path("invalid-fps");
        assert!(matches!(
            Fmp4Encoder::video(&path, 64, 64, 0, 500_000),
            Err(Fmp4EncoderError::InvalidConfiguration)
        ));
        assert!(!path.exists());
    }

    #[test]
    fn media_foundation_writes_parser_valid_h264_fragmented_mp4() {
        let path = output_path("video");
        let mut writer =
            Fmp4Encoder::video(&path, 64, 64, 30, 500_000).expect("create H264 writer");
        for frame in 0..90_i64 {
            let mut bgra = vec![0; 64 * 64 * 4];
            for pixel in bgra.chunks_exact_mut(4) {
                let red = ((frame * 20 + 0x20) % 256) as u8;
                pixel.copy_from_slice(&[red, 0x80, 0xE0, 0xFF]);
            }
            writer
                .write_video(&bgra, frame * 333_333, 333_333)
                .expect("encode video frame");
        }
        writer.finish().expect("finalize H264 MP4");
        assert_valid_file(&path, TrackKind::Video, 2);
    }

    #[test]
    fn media_foundation_writes_parser_valid_aac_fragmented_mp4() {
        let path = output_path("audio");
        let mut writer = Fmp4Encoder::audio(&path, 48_000, 96_000).expect("create AAC writer");
        let pcm = vec![0_u8; 4 * 48_000 * 3];
        writer
            .write_audio(&pcm, 48_000, 0)
            .expect("encode PCM audio");
        writer.finish().expect("finalize AAC MP4");
        assert_valid_file(&path, TrackKind::Audio, 2);
    }
}
