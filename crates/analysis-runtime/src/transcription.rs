//! Bounded in-process native transcription through pinned whisper.cpp bindings.
//!
//! Model weights are not bundled. Call `transcribe` from a bounded worker
//! thread. The backend accepts short mono 16 kHz PCM WAV windows, bounds
//! inference time/output/concurrency, and stamps model segments
//! onto the caller's monotonic recording timeline.

use serde::Serialize;
#[cfg(any(feature = "native-whisper", test))]
use sha2::{Digest, Sha256};
#[cfg(any(feature = "native-whisper", test))]
use std::time::Duration;
#[cfg(feature = "native-whisper")]
use std::time::Instant;
#[cfg(feature = "native-whisper")]
use std::{
    fs::File,
    io::Read,
    path::PathBuf,
    sync::{Mutex, TryLockError},
};
#[cfg(feature = "native-whisper")]
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

#[cfg(any(feature = "native-whisper", test))]
const MAX_WAV_BYTES: usize = 1_000_128;
#[cfg(any(feature = "native-whisper", test))]
const MAX_AUDIO_NS: u64 = Duration::from_secs(30).as_nanos() as u64;
#[cfg(feature = "native-whisper")]
const MAX_SEGMENTS: usize = 1_000;
#[cfg(feature = "native-whisper")]
const MAX_TRANSCRIPT_BYTES: usize = 64 * 1024;
#[cfg(feature = "native-whisper")]
const MAX_SEGMENT_TEXT_BYTES: usize = 8 * 1024;
#[cfg(feature = "native-whisper")]
const MAX_MODEL_BYTES: u64 = 512 * 1024 * 1024;
#[cfg(feature = "native-whisper")]
const PROCESS_DEADLINE: Duration = Duration::from_secs(45);
#[cfg(feature = "native-whisper")]
static PROCESS_SLOT: Mutex<()> = Mutex::new(());
#[cfg(any(feature = "native-whisper", test))]
const TRANSCRIPTION_CONFIGURATION: &str = "mono-pcm-s16le-16000;max_duration=30s;threads=2;word_segments;max_segments=1000;max_segment_text_bytes=8192;max_transcript_bytes=65536;deadline=45s";

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptStatus {
    Complete,
    Partial,
    Unavailable,
    Failed,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptProvenance {
    pub component_id: &'static str,
    pub component_version: Option<String>,
    pub model_id: String,
    pub model_sha256: String,
    pub configuration: &'static str,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptWord {
    pub text: String,
    pub started_at_ns: u64,
    pub ended_at_ns: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptionOutput {
    pub source_id: String,
    pub started_at_ns: u64,
    pub ended_at_ns: u64,
    pub status: TranscriptStatus,
    pub text: String,
    pub words: Vec<TranscriptWord>,
    pub provenance: TranscriptProvenance,
    pub reason: Option<String>,
}

#[derive(Clone, Copy)]
pub struct TranscriptionRequest<'a> {
    pub source_id: &'a str,
    pub started_at_ns: u64,
    pub ended_at_ns: u64,
    /// A mono, 16 kHz, 16-bit PCM RIFF/WAVE segment no longer than 30 seconds.
    pub audio_wav: &'a [u8],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranscriptionAvailability {
    Available,
    Unavailable(String),
}

/// Implementations must bound input, runtime, output, and concurrency, and
/// include runtime/model provenance on every result.
pub trait NativeTranscriptionBackend: Send + Sync {
    fn availability(&self) -> TranscriptionAvailability;
    fn transcribe(&self, request: TranscriptionRequest<'_>) -> TranscriptionOutput;
}

#[cfg(feature = "native-whisper")]
pub struct WhisperCppBackend {
    context: WhisperContext,
    model_id: String,
    model_sha256: String,
    runtime_version: String,
}

#[derive(Clone, Debug)]
pub struct UnavailableTranscriptionBackend {
    reason: String,
}

impl UnavailableTranscriptionBackend {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl NativeTranscriptionBackend for UnavailableTranscriptionBackend {
    fn availability(&self) -> TranscriptionAvailability {
        TranscriptionAvailability::Unavailable(self.reason.clone())
    }

    fn transcribe(&self, request: TranscriptionRequest<'_>) -> TranscriptionOutput {
        empty_output(
            request,
            TranscriptStatus::Unavailable,
            self.reason.clone(),
            empty_provenance(),
        )
    }
}

#[cfg(feature = "native-whisper")]
impl WhisperCppBackend {
    /// Discover the explicitly selected local model. No model is downloaded
    /// or selected implicitly.
    pub fn discover() -> Result<Self, String> {
        let model = std::env::var_os("PROCTORING_WHISPER_MODEL_PATH")
            .map(PathBuf::from)
            .ok_or_else(|| "PROCTORING_WHISPER_MODEL_PATH is not configured".to_owned())?;
        let model_id = std::env::var("PROCTORING_WHISPER_MODEL_ID")
            .map_err(|_| "PROCTORING_WHISPER_MODEL_ID is not configured".to_owned())?;
        let expected_sha256 = std::env::var("PROCTORING_WHISPER_MODEL_SHA256")
            .map_err(|_| "PROCTORING_WHISPER_MODEL_SHA256 is not configured".to_owned())?;
        Self::from_paths(model, model_id, &expected_sha256)
    }

    /// Construct and validate a backend from a pinned local model artifact.
    /// The computed model digest is included in every result.
    pub fn from_paths(
        model: PathBuf,
        model_id: impl Into<String>,
        expected_sha256: &str,
    ) -> Result<Self, String> {
        let model_id = model_id.into();
        if model_id.trim().is_empty() || model_id.len() > 128 {
            return Err("transcription model ID must contain 1 to 128 bytes".into());
        }
        validate_model_sha256_pin(expected_sha256)?;
        let file =
            File::open(&model).map_err(|_| "transcription model file is unavailable".to_owned())?;
        let metadata = file
            .metadata()
            .map_err(|_| "transcription model metadata is unavailable".to_owned())?;
        let size = metadata.len();
        if !metadata.is_file() || size == 0 || size > MAX_MODEL_BYTES {
            return Err(
                "transcription model is outside the supported regular-file size bound".into(),
            );
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(size as usize)
            .map_err(|_| "transcription model buffer is unavailable".to_owned())?;
        file.take(size)
            .read_to_end(&mut bytes)
            .map_err(|_| "transcription model could not be read".to_owned())?;
        if bytes.len() as u64 != size {
            return Err("transcription model changed while loading".into());
        }
        let model_sha256 = verify_model_sha256(expected_sha256, &bytes)?;
        let mut parameters = WhisperContextParameters::default();
        parameters.use_gpu(false);
        // The hash covers the exact bytes consumed by the native loader.
        let context = WhisperContext::new_from_buffer_with_params(&bytes, parameters)
            .map_err(|_| "whisper.cpp could not initialize the configured model".to_owned())?;
        Ok(Self {
            context,
            model_id,
            model_sha256,
            runtime_version: "whisper-rs 0.14.3 / whisper.cpp".to_owned(),
        })
    }

    fn provenance(&self) -> TranscriptProvenance {
        TranscriptProvenance {
            component_id: "proctoring.native.transcription.whisper-cpp",
            component_version: Some(self.runtime_version.clone()),
            model_id: self.model_id.clone(),
            model_sha256: self.model_sha256.clone(),
            configuration: TRANSCRIPTION_CONFIGURATION,
        }
    }

    /// Stable identifiers for queue keys and persisted analysis provenance.
    pub fn model_id(&self) -> &str {
        &self.model_id
    }

    pub fn model_sha256(&self) -> &str {
        &self.model_sha256
    }

    pub fn runtime_version(&self) -> &str {
        &self.runtime_version
    }
}

/// Check the host-pinned digest against the exact model bytes handed to the
/// native loader. Keep this independent of whisper.cpp so tests need no model.
#[cfg(any(feature = "native-whisper", test))]
fn verify_model_sha256(expected: &str, bytes: &[u8]) -> Result<String, String> {
    validate_model_sha256_pin(expected)?;
    let actual = format!("{:x}", Sha256::digest(bytes));
    if !actual.eq_ignore_ascii_case(expected) {
        return Err("transcription model SHA-256 does not match the configured digest".into());
    }
    Ok(actual)
}

#[cfg(any(feature = "native-whisper", test))]
fn validate_model_sha256_pin(expected: &str) -> Result<(), String> {
    if expected.len() != 64 || !expected.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(
            "PROCTORING_WHISPER_MODEL_SHA256 must be exactly 64 hexadecimal characters".into(),
        );
    }
    Ok(())
}

#[cfg(feature = "native-whisper")]
impl NativeTranscriptionBackend for WhisperCppBackend {
    fn availability(&self) -> TranscriptionAvailability {
        TranscriptionAvailability::Available
    }

    fn transcribe(&self, request: TranscriptionRequest<'_>) -> TranscriptionOutput {
        let provenance = self.provenance();
        if let Err(reason) = validate_request(&request) {
            return empty_output(request, TranscriptStatus::Failed, reason, provenance);
        }
        let _guard = match PROCESS_SLOT.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => {
                return empty_output(
                    request,
                    TranscriptStatus::Unavailable,
                    "another transcription is using the bounded native worker".into(),
                    provenance,
                );
            }
            Err(TryLockError::Poisoned(_)) => {
                return empty_output(
                    request,
                    TranscriptStatus::Failed,
                    "transcription worker state is unavailable".into(),
                    provenance,
                );
            }
        };
        self.transcribe_locked(request, provenance)
    }
}

#[cfg(feature = "native-whisper")]
impl WhisperCppBackend {
    fn transcribe_locked(
        &self,
        request: TranscriptionRequest<'_>,
        provenance: TranscriptProvenance,
    ) -> TranscriptionOutput {
        let samples = match pcm_samples(request.audio_wav) {
            Ok(samples) => samples,
            Err(reason) => {
                return empty_output(request, TranscriptStatus::Failed, reason, provenance);
            }
        };
        let started = Instant::now();
        let mut state = match self.context.create_state() {
            Ok(state) => state,
            Err(_) => {
                return empty_output(
                    request,
                    TranscriptStatus::Failed,
                    "whisper.cpp inference state could not be created".into(),
                    provenance,
                );
            }
        };
        let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        params.set_n_threads(2);
        params.set_language(None);
        params.set_print_special(false);
        params.set_print_progress(false);
        params.set_print_realtime(false);
        params.set_print_timestamps(false);
        params.set_token_timestamps(true);
        // Keep whisper.cpp's default (0 = no per-segment character cap).
        // The result is still bounded below by MAX_SEGMENTS and byte limits.
        params.set_split_on_word(true);
        let abort: Box<dyn FnMut() -> bool> =
            Box::new(move || started.elapsed() >= PROCESS_DEADLINE);
        params.set_abort_callback_safe::<_, Box<dyn FnMut() -> bool>>(Some(abort));
        if state.full(params, &samples).is_err() {
            let reason = if started.elapsed() >= PROCESS_DEADLINE {
                "whisper.cpp exceeded the 45-second processing deadline"
            } else {
                "whisper.cpp reported an inference failure"
            };
            return empty_output(request, TranscriptStatus::Failed, reason.into(), provenance);
        }

        let mut words = Vec::new();
        let mut transcript_bytes = 0_usize;
        let count = match state.full_n_segments() {
            Ok(count) if count >= 0 => count.min(MAX_SEGMENTS as i32),
            _ => {
                return empty_output(
                    request,
                    TranscriptStatus::Failed,
                    "whisper.cpp returned invalid segments".into(),
                    provenance,
                );
            }
        };
        let mut partial = count as usize == MAX_SEGMENTS;
        for index in 0..count {
            let text = match state.full_get_segment_text(index) {
                Ok(text) => text.trim().to_owned(),
                Err(_) => continue,
            };
            if text.is_empty() {
                continue;
            }
            if text.len() > MAX_SEGMENT_TEXT_BYTES
                || transcript_bytes.saturating_add(text.len()) > MAX_TRANSCRIPT_BYTES
            {
                partial = true;
                break;
            }
            let (Ok(t0), Ok(t1)) = (
                state.full_get_segment_t0(index),
                state.full_get_segment_t1(index),
            ) else {
                continue;
            };
            // whisper.cpp timestamps use 10 ms ticks. Segment timestamps remain
            // monotonic and are offset onto the recording's original timeline.
            let offset = |tick: i64| -> Option<u64> {
                if tick < 0 {
                    return None;
                }
                request
                    .started_at_ns
                    .checked_add((tick as u64).saturating_mul(10_000_000))
            };
            let (Some(start_ns), Some(end_ns)) = (offset(t0), offset(t1)) else {
                continue;
            };
            if end_ns <= start_ns || start_ns >= request.ended_at_ns {
                continue;
            }
            let end_ns = end_ns.min(request.ended_at_ns);
            transcript_bytes += text.len();
            words.push(TranscriptWord {
                text,
                started_at_ns: start_ns,
                ended_at_ns: end_ns,
            });
        }
        let text = words
            .iter()
            .map(|word| word.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        TranscriptionOutput {
            source_id: request.source_id.to_owned(),
            started_at_ns: request.started_at_ns,
            ended_at_ns: request.ended_at_ns,
            status: if partial {
                TranscriptStatus::Partial
            } else {
                TranscriptStatus::Complete
            },
            text,
            words,
            provenance,
            reason: partial.then(|| {
                "transcript exceeded configured result bounds; valid prefix retained".into()
            }),
        }
    }
}

#[cfg(any(feature = "native-whisper", test))]
fn validate_request(request: &TranscriptionRequest<'_>) -> Result<(), String> {
    if request.source_id.is_empty() || request.source_id.len() > 128 {
        return Err("transcription source identifier is invalid".into());
    }
    let duration = request.ended_at_ns.saturating_sub(request.started_at_ns);
    if request.started_at_ns == 0 || request.ended_at_ns <= request.started_at_ns {
        return Err("transcription timeline interval is invalid".into());
    }
    if duration > MAX_AUDIO_NS {
        return Err("transcription audio interval exceeds 30 seconds".into());
    }
    let wav_duration = validate_wav(request.audio_wav)?;
    if wav_duration.abs_diff(duration) > Duration::from_millis(200).as_nanos() as u64 {
        return Err("WAV duration does not match its recording timeline interval".into());
    }
    Ok(())
}

#[cfg(any(feature = "native-whisper", test))]
fn validate_wav(wav: &[u8]) -> Result<u64, String> {
    if wav.len() < 44 || wav.len() > MAX_WAV_BYTES || &wav[..4] != b"RIFF" || &wav[8..12] != b"WAVE"
    {
        return Err("transcription input must be a bounded RIFF/WAVE PCM file".into());
    }
    let riff_end = u32::from_le_bytes(wav[4..8].try_into().expect("four-byte field")) as usize + 8;
    if riff_end != wav.len() {
        return Err("WAV RIFF length does not match the supplied input".into());
    }
    let mut offset = 12_usize;
    let mut format = None;
    let mut data_bytes = None;
    while offset + 8 <= riff_end {
        let chunk_id = &wav[offset..offset + 4];
        let chunk_size = u32::from_le_bytes(
            wav[offset + 4..offset + 8]
                .try_into()
                .expect("four-byte field"),
        ) as usize;
        let body_start = offset + 8;
        let body_end = body_start
            .checked_add(chunk_size)
            .filter(|end| *end <= riff_end)
            .ok_or_else(|| "WAV chunk extends beyond the supplied input".to_owned())?;
        if chunk_id == b"fmt " {
            if chunk_size < 16 {
                return Err("WAV format header is incomplete".into());
            }
            format = Some((
                u16::from_le_bytes(wav[body_start..body_start + 2].try_into().unwrap()),
                u16::from_le_bytes(wav[body_start + 2..body_start + 4].try_into().unwrap()),
                u32::from_le_bytes(wav[body_start + 4..body_start + 8].try_into().unwrap()),
                u32::from_le_bytes(wav[body_start + 8..body_start + 12].try_into().unwrap()),
                u16::from_le_bytes(wav[body_start + 12..body_start + 14].try_into().unwrap()),
                u16::from_le_bytes(wav[body_start + 14..body_start + 16].try_into().unwrap()),
            ));
        } else if chunk_id == b"data" {
            data_bytes = Some(chunk_size);
        }
        offset = body_end + (chunk_size & 1);
    }
    let Some((encoding, channels, sample_rate, byte_rate, block_align, bits)) = format else {
        return Err("WAV format chunk is missing".into());
    };
    let data_bytes = data_bytes.ok_or_else(|| "WAV data chunk is missing".to_owned())?;
    if encoding != 1
        || channels != 1
        || sample_rate != 16_000
        || byte_rate != 32_000
        || block_align != 2
        || bits != 16
        || data_bytes == 0
        || data_bytes % 2 != 0
    {
        return Err("WAV must be mono, 16 kHz, signed 16-bit PCM".into());
    }
    let duration_ns = (data_bytes as u64)
        .checked_mul(1_000_000_000)
        .and_then(|value| value.checked_div(32_000))
        .ok_or_else(|| "WAV duration is invalid".to_owned())?;
    if duration_ns == 0 || duration_ns > MAX_AUDIO_NS {
        return Err("WAV duration must be between 0 and 30 seconds".into());
    }
    Ok(duration_ns)
}

#[cfg(any(feature = "native-whisper", test))]
fn pcm_samples(wav: &[u8]) -> Result<Vec<f32>, String> {
    let mut offset = 12_usize;
    while offset + 8 <= wav.len() {
        let size = u32::from_le_bytes(wav[offset + 4..offset + 8].try_into().unwrap()) as usize;
        let start = offset + 8;
        let end = start
            .checked_add(size)
            .filter(|end| *end <= wav.len())
            .ok_or_else(|| "WAV chunk extends beyond the supplied input".to_owned())?;
        if &wav[offset..offset + 4] == b"data" {
            return Ok(wav[start..end]
                .chunks_exact(2)
                .map(|sample| i16::from_le_bytes([sample[0], sample[1]]) as f32 / 32768.0)
                .collect());
        }
        offset = end + (size & 1);
    }
    Err("WAV data chunk is missing".into())
}

fn empty_provenance() -> TranscriptProvenance {
    TranscriptProvenance {
        component_id: "proctoring.native.transcription.whisper-cpp",
        component_version: None,
        model_id: String::new(),
        model_sha256: String::new(),
        configuration: "unavailable",
    }
}

fn empty_output(
    request: TranscriptionRequest<'_>,
    status: TranscriptStatus,
    reason: String,
    provenance: TranscriptProvenance,
) -> TranscriptionOutput {
    TranscriptionOutput {
        source_id: request.source_id.to_owned(),
        started_at_ns: request.started_at_ns,
        ended_at_ns: request.ended_at_ns,
        status,
        text: String::new(),
        words: Vec::new(),
        provenance,
        reason: Some(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav(duration_ms: u32) -> Vec<u8> {
        let samples = duration_ms * 16;
        let data_len = samples * 2;
        let mut wav = Vec::with_capacity(44 + data_len as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_len).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&16_000_u32.to_le_bytes());
        wav.extend_from_slice(&32_000_u32.to_le_bytes());
        wav.extend_from_slice(&2_u16.to_le_bytes());
        wav.extend_from_slice(&16_u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        wav.resize(44 + data_len as usize, 0);
        wav
    }

    #[test]
    fn pcm_decoder_respects_wav_data_chunk() {
        let mut audio = wav(1);
        audio[44..46].copy_from_slice(&i16::MIN.to_le_bytes());
        audio[46..48].copy_from_slice(&i16::MAX.to_le_bytes());
        let samples = pcm_samples(&audio).unwrap();
        assert_eq!(samples.len(), 16);
        assert_eq!(samples[0], -1.0);
        assert!(samples[1] > 0.99);
    }

    #[test]
    fn unavailable_backend_preserves_task_identity_and_interval() {
        let backend = UnavailableTranscriptionBackend::new("not configured");
        let audio = wav(1);
        let output = backend.transcribe(TranscriptionRequest {
            source_id: "recording-7",
            started_at_ns: 1_000_000_000,
            ended_at_ns: 1_001_000_000,
            audio_wav: &audio,
        });
        assert_eq!(output.source_id, "recording-7");
        assert_eq!(output.started_at_ns, 1_000_000_000);
        assert_eq!(output.ended_at_ns, 1_001_000_000);
        assert_eq!(output.status, TranscriptStatus::Unavailable);
    }

    #[test]
    fn transcription_configuration_provenance_matches_output_bounds() {
        assert!(TRANSCRIPTION_CONFIGURATION.contains("max_segments=1000"));
        assert!(TRANSCRIPTION_CONFIGURATION.contains("max_segment_text_bytes=8192"));
        assert!(TRANSCRIPTION_CONFIGURATION.contains("max_transcript_bytes=65536"));
    }

    #[test]
    fn model_digest_verification_accepts_matching_synthetic_bytes() {
        let bytes = b"synthetic whisper model bytes";
        let expected = format!("{:x}", Sha256::digest(bytes));
        assert_eq!(verify_model_sha256(&expected, bytes).unwrap(), expected);
        assert_eq!(
            verify_model_sha256(&expected.to_uppercase(), bytes).unwrap(),
            expected
        );
    }

    #[test]
    fn model_digest_verification_rejects_mismatch_and_malformed_pins() {
        let bytes = b"synthetic whisper model bytes";
        let mismatch = "0".repeat(64);
        assert!(
            verify_model_sha256(&mismatch, bytes)
                .unwrap_err()
                .contains("does not match")
        );
        let malformed_pins = [
            String::new(),
            "abc".to_owned(),
            "g".repeat(64),
            "a".repeat(63),
        ];
        for malformed in &malformed_pins {
            assert!(
                verify_model_sha256(malformed, bytes)
                    .unwrap_err()
                    .contains("64 hexadecimal")
            );
        }
    }

    #[test]
    fn request_validation_accepts_matching_local_pcm_window() {
        let audio = wav(1_000);
        let request = TranscriptionRequest {
            source_id: "microphone:default",
            started_at_ns: 2_000_000_000,
            ended_at_ns: 3_000_000_000,
            audio_wav: &audio,
        };

        assert_eq!(
            validate_wav(&audio).unwrap(),
            Duration::from_secs(1).as_nanos() as u64
        );
        assert!(validate_request(&request).is_ok());
    }

    #[test]
    fn request_validation_rejects_timeline_and_wav_mismatches() {
        let audio = wav(1_000);
        let request = TranscriptionRequest {
            source_id: "microphone:default",
            started_at_ns: 2_000_000_000,
            ended_at_ns: 4_000_000_000,
            audio_wav: &audio,
        };
        assert!(
            validate_request(&request)
                .unwrap_err()
                .contains("WAV duration does not match")
        );

        let invalid_interval = TranscriptionRequest {
            source_id: "microphone:default",
            started_at_ns: 3_000_000_000,
            ended_at_ns: 2_000_000_000,
            audio_wav: &audio,
        };
        assert!(
            validate_request(&invalid_interval)
                .unwrap_err()
                .contains("timeline interval is invalid")
        );
    }

    #[test]
    fn wav_validation_rejects_wrong_format_and_truncated_chunks() {
        let mut stereo = wav(1_000);
        stereo[22..24].copy_from_slice(&2_u16.to_le_bytes());
        assert!(validate_wav(&stereo).unwrap_err().contains("mono, 16 kHz"));

        let mut truncated = wav(1_000);
        truncated[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(
            validate_wav(&truncated)
                .unwrap_err()
                .contains("chunk extends beyond")
        );

        let too_long = wav(30_001);
        assert!(
            validate_wav(&too_long)
                .unwrap_err()
                .contains("between 0 and 30 seconds")
        );
    }
}
