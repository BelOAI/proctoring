//! Bounded native speech-overlap analysis through a configured helper.
//!
//! No helper or model bytes are distributed by this crate. The helper receives
//! short mono PCM windows and returns only overlap intervals and confidence;
//! it must not return speech text, speaker identities, or audio samples.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Mutex, TryLockError},
    thread,
    time::{Duration, Instant},
};

const SAMPLE_RATE: u32 = 16_000;
const MAX_WINDOW_NS: u64 = 30_000_000_000;
const MAX_SAMPLES: usize = SAMPLE_RATE as usize * 30;
const MAX_MODEL_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_STDOUT_BYTES: usize = 16 * 1024;
const MAX_STDERR_BYTES: usize = 4 * 1024;
const MAX_OVERLAPS: usize = 128;
const DISCOVERY_DEADLINE: Duration = Duration::from_secs(3);
const PROCESS_DEADLINE: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
static PROCESS_SLOT: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SpeechOverlapStatus {
    Detected,
    NotDetected,
    Unavailable,
    Failed,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeechOverlapProvenance {
    pub component_id: &'static str,
    pub component_version: Option<String>,
    pub model_id: Option<String>,
    pub model_version: Option<String>,
    pub model_sha256: Option<String>,
    pub configuration_id: &'static str,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeechOverlapInterval {
    pub started_at_ns: u64,
    pub ended_at_ns: u64,
    pub confidence: f32,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeechOverlapObservation {
    pub source_id: String,
    pub started_at_ns: u64,
    pub ended_at_ns: u64,
    pub status: SpeechOverlapStatus,
    pub overlaps: Vec<SpeechOverlapInterval>,
    pub reason: Option<String>,
    pub provenance: SpeechOverlapProvenance,
}

#[derive(Clone, Copy)]
pub struct SpeechOverlapRequest<'a> {
    pub source_id: &'a str,
    pub started_at_ns: u64,
    pub ended_at_ns: u64,
    pub sample_rate: u32,
    /// Interleaved signed PCM; this adapter requires mono 16 kHz input.
    pub samples: &'a [i16],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpeechOverlapAvailability {
    Available,
    Unavailable(String),
}

pub trait NativeSpeechOverlapBackend: Send + Sync {
    fn availability(&self) -> SpeechOverlapAvailability;
    fn analyze(&self, request: SpeechOverlapRequest<'_>) -> SpeechOverlapObservation;
}

#[derive(Clone, Debug)]
pub struct SpeechOverlapCliBackend {
    executable: PathBuf,
    model: PathBuf,
    model_id: String,
    model_version: String,
    model_sha256: String,
    runtime_version: String,
}

#[derive(Clone, Debug)]
pub struct UnavailableSpeechOverlapBackend {
    reason: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HelperDescription {
    protocol_version: u32,
    detector: String,
    model_id: String,
    model_version: String,
    model_sha256: String,
    sample_rate: u32,
    channels: u16,
    max_duration_seconds: u8,
    runtime_version: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HelperResult {
    protocol_version: u32,
    model_id: String,
    model_version: String,
    model_sha256: String,
    duration_ms: u32,
    overlaps: Vec<HelperOverlap>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HelperOverlap {
    start_ms: u32,
    end_ms: u32,
    confidence: f32,
}

impl UnavailableSpeechOverlapBackend {
    pub fn new(reason: impl Into<String>) -> Self {
        let reason: String = reason.into().chars().take(256).collect();
        Self { reason }
    }
}

impl NativeSpeechOverlapBackend for UnavailableSpeechOverlapBackend {
    fn availability(&self) -> SpeechOverlapAvailability {
        SpeechOverlapAvailability::Unavailable(self.reason.clone())
    }

    fn analyze(&self, request: SpeechOverlapRequest<'_>) -> SpeechOverlapObservation {
        observation(
            request,
            SpeechOverlapStatus::Unavailable,
            Vec::new(),
            Some(self.reason.clone()),
            empty_provenance(),
        )
    }
}

impl SpeechOverlapCliBackend {
    /// Resolve explicitly configured runtime/model artifacts and verify their
    /// immutable identity before any audio is passed to the helper.
    pub fn discover() -> Result<Self, String> {
        let executable = std::env::var_os("PROCTORING_SPEECH_OVERLAP_HELPER")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("proctoring-speech-overlap"));
        let model = std::env::var_os("PROCTORING_SPEECH_OVERLAP_MODEL_PATH")
            .map(PathBuf::from)
            .ok_or_else(|| "PROCTORING_SPEECH_OVERLAP_MODEL_PATH is not configured".to_owned())?;
        let model_id = required_env("PROCTORING_SPEECH_OVERLAP_MODEL_ID")?;
        let model_version = required_env("PROCTORING_SPEECH_OVERLAP_MODEL_VERSION")?;
        let expected_sha256 = required_env("PROCTORING_SPEECH_OVERLAP_MODEL_SHA256")?;
        let expected_runtime = required_env("PROCTORING_SPEECH_OVERLAP_RUNTIME_VERSION")?;
        let backend =
            Self::from_paths(executable, model, model_id, model_version, &expected_sha256)?;
        if backend.runtime_version != expected_runtime {
            return Err("speech-overlap helper runtime does not match its configured pin".into());
        }
        Ok(backend)
    }

    pub fn from_paths(
        executable: PathBuf,
        model: PathBuf,
        model_id: impl Into<String>,
        model_version: impl Into<String>,
        expected_sha256: &str,
    ) -> Result<Self, String> {
        let model_id = model_id.into();
        let model_version = model_version.into();
        if !valid_identity(&model_id) || !valid_identity(&model_version) {
            return Err("speech-overlap model ID and version must contain 1 to 128 bytes".into());
        }
        let expected_sha256 = expected_sha256.to_ascii_lowercase();
        if !valid_sha256(&expected_sha256) {
            return Err("speech-overlap model SHA-256 pin is invalid".into());
        }
        if std::fs::symlink_metadata(&model)
            .map_err(|_| "configured speech-overlap model is unavailable".to_owned())?
            .file_type()
            .is_symlink()
        {
            return Err("speech-overlap model symlinks are not allowed".into());
        }
        let model_sha256 = hash_model(&model)?;
        if model_sha256 != expected_sha256 {
            return Err("speech-overlap model digest does not match its configured pin".into());
        }

        let describe = run_bounded_command(
            &executable,
            &["--describe", "--model", path_arg(&model)?],
            DISCOVERY_DEADLINE,
            2048,
        )?;
        let description: HelperDescription = serde_json::from_slice(&describe)
            .map_err(|_| "speech-overlap helper returned an invalid description".to_owned())?;
        if description.protocol_version != 1
            || description.detector != "speech_overlap"
            || description.model_id != model_id
            || description.model_version != model_version
            || description.model_sha256.to_ascii_lowercase() != model_sha256
            || description.sample_rate != SAMPLE_RATE
            || description.channels != 1
            || description.max_duration_seconds != 30
            || !valid_identity(&description.runtime_version)
        {
            return Err(
                "speech-overlap helper description is incompatible with the pinned runtime".into(),
            );
        }

        Ok(Self {
            executable,
            model,
            model_id,
            model_version,
            model_sha256,
            runtime_version: description.runtime_version,
        })
    }

    fn provenance(&self) -> SpeechOverlapProvenance {
        SpeechOverlapProvenance {
            component_id: "proctoring.native.speech-overlap",
            component_version: Some(self.runtime_version.clone()),
            model_id: Some(self.model_id.clone()),
            model_version: Some(self.model_version.clone()),
            model_sha256: Some(self.model_sha256.clone()),
            configuration_id: "pcm-s16le-mono-16000;max-duration=30s;max-overlaps=128",
        }
    }
}

impl NativeSpeechOverlapBackend for SpeechOverlapCliBackend {
    fn availability(&self) -> SpeechOverlapAvailability {
        if self.executable.is_file() && self.model.is_file() {
            SpeechOverlapAvailability::Available
        } else {
            SpeechOverlapAvailability::Unavailable(
                "configured speech-overlap helper or model is no longer available".into(),
            )
        }
    }

    fn analyze(&self, request: SpeechOverlapRequest<'_>) -> SpeechOverlapObservation {
        let provenance = self.provenance();
        let duration_ns = match validate_request(&request) {
            Ok(value) => value,
            Err(reason) => {
                return observation(
                    request,
                    SpeechOverlapStatus::Failed,
                    Vec::new(),
                    Some(reason),
                    provenance,
                );
            }
        };
        let _slot = match PROCESS_SLOT.try_lock() {
            Ok(slot) => slot,
            Err(TryLockError::WouldBlock) => {
                return observation(
                    request,
                    SpeechOverlapStatus::Unavailable,
                    Vec::new(),
                    Some("another speech-overlap inference is using the bounded worker".into()),
                    provenance,
                );
            }
            Err(TryLockError::Poisoned(_)) => {
                return observation(
                    request,
                    SpeechOverlapStatus::Failed,
                    Vec::new(),
                    Some("speech-overlap worker state is unavailable".into()),
                    provenance,
                );
            }
        };

        let duration_ms = ((duration_ns as u128 * 1_000) / 1_000_000_000) as u32;
        let model_digest = self.model_sha256.clone();
        let mut child = match Command::new(&self.executable)
            .arg("--model")
            .arg(&self.model)
            .arg("--sample-rate")
            .arg(SAMPLE_RATE.to_string())
            .arg("--channels")
            .arg("1")
            .arg("--format")
            .arg("s16le")
            .arg("--duration-ms")
            .arg(duration_ms.to_string())
            .arg("-")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(_) => {
                return observation(
                    request,
                    SpeechOverlapStatus::Unavailable,
                    Vec::new(),
                    Some("speech-overlap helper could not be started".into()),
                    provenance,
                );
            }
        };
        let Some(mut stdin) = child.stdin.take() else {
            let _ = child.kill();
            return failed(
                request,
                "speech-overlap helper stdin is unavailable",
                provenance,
            );
        };
        let stdout = child.stdout.take().expect("stdout was piped");
        let stderr = child.stderr.take().expect("stderr was piped");
        // The validated request caps this owned copy at 960 KiB and keeps the
        // writer thread independent of the caller's borrowed frame lifetime.
        let samples = request.samples.to_vec();
        let writer = thread::spawn(move || {
            let mut bytes = [0_u8; 16 * 1024];
            for chunk in samples.chunks(bytes.len() / 2) {
                for (pair, sample) in bytes.chunks_exact_mut(2).zip(chunk) {
                    pair.copy_from_slice(&sample.to_le_bytes());
                }
                let payload = &bytes[..chunk.len() * 2];
                if stdin.write_all(payload).is_err() {
                    break;
                }
            }
        });
        let stdout_reader = thread::spawn(move || read_bounded(stdout, MAX_STDOUT_BYTES));
        let stderr_reader = thread::spawn(move || read_bounded(stderr, MAX_STDERR_BYTES));
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if started.elapsed() < PROCESS_DEADLINE => {
                    thread::sleep(POLL_INTERVAL);
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };
        let _ = writer.join();
        let stdout = stdout_reader.join().ok().and_then(Result::ok);
        let stderr = stderr_reader.join().ok().and_then(Result::ok);
        let Some(status) = status else {
            return failed(
                request,
                "speech-overlap helper timed out or could not be waited",
                provenance,
            );
        };
        if !status.success() {
            let detail = stderr
                .as_deref()
                .map(|bytes| safe_detail(bytes, MAX_STDERR_BYTES))
                .filter(|detail| !detail.is_empty())
                .unwrap_or_else(|| "speech-overlap helper exited unsuccessfully".into());
            return failed(request, &detail, provenance);
        }
        let Some(stdout) = stdout else {
            return failed(
                request,
                "speech-overlap helper output exceeded its configured bound",
                provenance,
            );
        };
        let result: HelperResult = match serde_json::from_slice(&stdout) {
            Ok(result) => result,
            Err(_) => {
                return failed(
                    request,
                    "speech-overlap helper returned invalid output",
                    provenance,
                );
            }
        };
        let overlaps = match validate_result(
            result,
            duration_ms,
            &self.model_id,
            &self.model_version,
            &model_digest,
            request.started_at_ns,
            duration_ns,
        ) {
            Ok(overlaps) => overlaps,
            Err(reason) => return failed(request, &reason, provenance),
        };
        observation(
            request,
            if overlaps.is_empty() {
                SpeechOverlapStatus::NotDetected
            } else {
                SpeechOverlapStatus::Detected
            },
            overlaps,
            None,
            provenance,
        )
    }
}

fn validate_request(request: &SpeechOverlapRequest<'_>) -> Result<u64, String> {
    if request.source_id.trim().is_empty()
        || request.source_id.len() > 256
        || request.source_id.chars().any(char::is_control)
    {
        return Err("speech-overlap source ID must contain 1 to 256 bytes".into());
    }
    if request.sample_rate != SAMPLE_RATE {
        return Err("speech-overlap input must be mono 16 kHz signed PCM".into());
    }
    let duration_ns = request.ended_at_ns.saturating_sub(request.started_at_ns);
    if request.started_at_ns == 0
        || request.ended_at_ns <= request.started_at_ns
        || !(500_000_000..=MAX_WINDOW_NS).contains(&duration_ns)
    {
        return Err("speech-overlap window must be between 500 ms and 30 seconds".into());
    }
    if request.samples.is_empty() || request.samples.len() > MAX_SAMPLES {
        return Err("speech-overlap sample count is outside its configured bound".into());
    }
    let sample_duration_ns =
        (request.samples.len() as u128 * 1_000_000_000_u128 / u128::from(SAMPLE_RATE)) as u64;
    if sample_duration_ns.abs_diff(duration_ns) > 200_000_000 {
        return Err("speech-overlap samples do not match the supplied timeline interval".into());
    }
    Ok(duration_ns)
}

fn validate_result(
    result: HelperResult,
    duration_ms: u32,
    model_id: &str,
    model_version: &str,
    model_sha256: &str,
    started_at_ns: u64,
    duration_ns: u64,
) -> Result<Vec<SpeechOverlapInterval>, String> {
    if result.protocol_version != 1
        || result.model_id != model_id
        || result.model_version != model_version
        || result.model_sha256.to_ascii_lowercase() != model_sha256
        || result.duration_ms.abs_diff(duration_ms) > 200
        || result.overlaps.len() > MAX_OVERLAPS
    {
        return Err("speech-overlap helper result does not match the request or model".into());
    }
    let mut intervals = Vec::with_capacity(result.overlaps.len());
    let mut previous_end_ms = 0_u32;
    for overlap in result.overlaps {
        if overlap.start_ms >= overlap.end_ms
            || overlap.start_ms >= duration_ms
            || overlap.end_ms > duration_ms
            || overlap.start_ms < previous_end_ms
            || !overlap.confidence.is_finite()
            || !(0.0..=1.0).contains(&overlap.confidence)
        {
            return Err("speech-overlap helper returned an invalid interval or confidence".into());
        }
        previous_end_ms = overlap.end_ms;
        let start_offset = u64::from(overlap.start_ms).saturating_mul(1_000_000);
        let end_offset = u64::from(overlap.end_ms).saturating_mul(1_000_000);
        intervals.push(SpeechOverlapInterval {
            started_at_ns: started_at_ns
                .saturating_add(start_offset)
                .min(started_at_ns.saturating_add(duration_ns)),
            ended_at_ns: started_at_ns
                .saturating_add(end_offset)
                .min(started_at_ns.saturating_add(duration_ns)),
            confidence: overlap.confidence,
        });
    }
    Ok(intervals)
}

fn observation(
    request: SpeechOverlapRequest<'_>,
    status: SpeechOverlapStatus,
    overlaps: Vec<SpeechOverlapInterval>,
    reason: Option<String>,
    provenance: SpeechOverlapProvenance,
) -> SpeechOverlapObservation {
    SpeechOverlapObservation {
        source_id: request.source_id.to_owned(),
        started_at_ns: request.started_at_ns,
        ended_at_ns: request.ended_at_ns,
        status,
        overlaps,
        reason,
        provenance,
    }
}

fn failed(
    request: SpeechOverlapRequest<'_>,
    reason: &str,
    provenance: SpeechOverlapProvenance,
) -> SpeechOverlapObservation {
    observation(
        request,
        SpeechOverlapStatus::Failed,
        Vec::new(),
        Some(reason.chars().take(256).collect()),
        provenance,
    )
}

fn empty_provenance() -> SpeechOverlapProvenance {
    SpeechOverlapProvenance {
        component_id: "proctoring.native.speech-overlap",
        component_version: None,
        model_id: None,
        model_version: None,
        model_sha256: None,
        configuration_id: "pcm-s16le-mono-16000;max-duration=30s;max-overlaps=128",
    }
}

fn required_env(name: &str) -> Result<String, String> {
    let value = std::env::var(name).map_err(|_| format!("{name} is not configured"))?;
    if !valid_identity(&value) {
        return Err(format!("{name} must contain 1 to 128 bytes"));
    }
    Ok(value)
}

fn valid_identity(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 128 && !value.chars().any(char::is_control)
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn hash_model(path: &Path) -> Result<String, String> {
    let file = File::open(path).map_err(|_| "speech-overlap model is unavailable".to_owned())?;
    let metadata = file
        .metadata()
        .map_err(|_| "speech-overlap model metadata is unavailable".to_owned())?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_MODEL_BYTES {
        return Err("speech-overlap model file is outside its configured size bound".into());
    }
    let mut reader = file.take(MAX_MODEL_BYTES + 1);
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    let mut total = 0_u64;
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|_| "speech-overlap model could not be hashed".to_owned())?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if total > MAX_MODEL_BYTES {
            return Err("speech-overlap model exceeds its configured size bound".into());
        }
        digest.update(&buffer[..read]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn path_arg(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| "speech-overlap model path is not valid UTF-8".to_owned())
}

fn run_bounded_command(
    executable: &Path,
    args: &[&str],
    deadline: Duration,
    max_output: usize,
) -> Result<Vec<u8>, String> {
    let mut child = Command::new(executable)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| "speech-overlap helper could not be started".to_owned())?;
    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    let output = thread::spawn(move || read_bounded(stdout, max_output));
    let error_output = thread::spawn(move || read_bounded(stderr, MAX_STDERR_BYTES));
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() < deadline => thread::sleep(POLL_INTERVAL),
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let stdout = output.join().ok().and_then(Result::ok);
    let stderr = error_output.join().ok().and_then(Result::ok);
    let Some(status) = status else {
        return Err("speech-overlap helper discovery timed out".into());
    };
    if !status.success() {
        let reason = stderr
            .as_deref()
            .map(|bytes| safe_detail(bytes, MAX_STDERR_BYTES))
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "speech-overlap helper discovery failed".into());
        return Err(reason);
    }
    stdout.ok_or_else(|| "speech-overlap helper description exceeded its bound".into())
}

fn read_bounded<R: Read>(mut reader: R, max_bytes: usize) -> Result<Vec<u8>, ()> {
    let mut output = Vec::with_capacity(max_bytes.min(4096));
    let mut buffer = [0_u8; 1024];
    loop {
        let read = reader.read(&mut buffer).map_err(|_| ())?;
        if read == 0 {
            break;
        }
        let remaining = max_bytes.saturating_add(1).saturating_sub(output.len());
        output.extend_from_slice(&buffer[..read.min(remaining)]);
        if output.len() > max_bytes {
            return Err(());
        }
    }
    Ok(output)
}

fn safe_detail(bytes: &[u8], max_bytes: usize) -> String {
    String::from_utf8_lossy(&bytes[..bytes.len().min(max_bytes)])
        .chars()
        .filter(|character| !character.is_control() || *character == '\n' || *character == '\t')
        .take(256)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(samples: &[i16]) -> SpeechOverlapRequest<'_> {
        SpeechOverlapRequest {
            source_id: "microphone:primary",
            started_at_ns: 1_000_000_000,
            ended_at_ns: 2_000_000_000,
            sample_rate: SAMPLE_RATE,
            samples,
        }
    }

    #[test]
    fn request_requires_a_bounded_aligned_mono_window() {
        let samples = vec![0_i16; SAMPLE_RATE as usize];
        assert!(validate_request(&request(&samples)).is_ok());
        assert!(
            validate_request(&SpeechOverlapRequest {
                sample_rate: 48_000,
                ..request(&samples)
            })
            .is_err()
        );
        assert!(
            validate_request(&SpeechOverlapRequest {
                samples: &[],
                ..request(&samples)
            })
            .is_err()
        );
        assert!(
            validate_request(&SpeechOverlapRequest {
                ended_at_ns: 40_000_000_000,
                ..request(&samples)
            })
            .is_err()
        );
    }

    #[test]
    fn output_intervals_are_bounded_and_mapped_to_monotonic_timeline() {
        let model_sha256 = "a".repeat(64);
        let parsed = HelperResult {
            protocol_version: 1,
            model_id: "synthetic-model".into(),
            model_version: "test-1".into(),
            model_sha256: model_sha256.clone(),
            duration_ms: 1_000,
            overlaps: vec![
                HelperOverlap {
                    start_ms: 100,
                    end_ms: 300,
                    confidence: 0.91,
                },
                HelperOverlap {
                    start_ms: 600,
                    end_ms: 900,
                    confidence: 0.77,
                },
            ],
        };
        let result = validate_result(
            parsed,
            1_000,
            "synthetic-model",
            "test-1",
            &model_sha256,
            4_000_000_000,
            1_000_000_000,
        )
        .unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].started_at_ns, 4_100_000_000);
        assert_eq!(result[1].ended_at_ns, 4_900_000_000);
    }

    #[test]
    fn malformed_intervals_digest_mismatch_and_excess_results_fail_closed() {
        let model_sha256 = "b".repeat(64);
        let malformed = HelperResult {
            protocol_version: 1,
            model_id: "synthetic-model".into(),
            model_version: "test-1".into(),
            model_sha256: model_sha256.clone(),
            duration_ms: 1_000,
            overlaps: vec![HelperOverlap {
                start_ms: 200,
                end_ms: 100,
                confidence: 0.5,
            }],
        };
        assert!(
            validate_result(
                malformed,
                1_000,
                "synthetic-model",
                "test-1",
                &model_sha256,
                1,
                1_000_000_000
            )
            .is_err()
        );
        let wrong_model = HelperResult {
            protocol_version: 1,
            model_id: "other".into(),
            model_version: "test-1".into(),
            model_sha256: model_sha256.clone(),
            duration_ms: 1_000,
            overlaps: Vec::new(),
        };
        assert!(
            validate_result(
                wrong_model,
                1_000,
                "synthetic-model",
                "test-1",
                &model_sha256,
                1,
                1_000_000_000
            )
            .is_err()
        );
        for confidence in [f32::NAN, f32::INFINITY, -0.01, 1.01] {
            let bad_confidence = HelperResult {
                protocol_version: 1,
                model_id: "synthetic-model".into(),
                model_version: "test-1".into(),
                model_sha256: model_sha256.clone(),
                duration_ms: 1_000,
                overlaps: vec![HelperOverlap {
                    start_ms: 100,
                    end_ms: 200,
                    confidence,
                }],
            };
            assert!(
                validate_result(
                    bad_confidence,
                    1_000,
                    "synthetic-model",
                    "test-1",
                    &model_sha256,
                    1,
                    1_000_000_000
                )
                .is_err()
            );
        }
    }

    #[test]
    fn helper_output_reader_rejects_bytes_over_configured_limit() {
        assert!(read_bounded(&b"small"[..], 8).is_ok());
        assert!(read_bounded(&b"more-than-eight"[..], 8).is_err());
    }

    #[test]
    fn empty_valid_result_is_not_detected_and_missing_backend_is_unavailable() {
        let digest = "c".repeat(64);
        let parsed = HelperResult {
            protocol_version: 1,
            model_id: "synthetic-model".into(),
            model_version: "test-1".into(),
            model_sha256: digest.clone(),
            duration_ms: 1_000,
            overlaps: Vec::new(),
        };
        assert!(
            validate_result(
                parsed,
                1_000,
                "synthetic-model",
                "test-1",
                &digest,
                1,
                1_000_000_000
            )
            .unwrap()
            .is_empty()
        );
        let unavailable = UnavailableSpeechOverlapBackend::new("helper is not installed");
        assert_eq!(
            unavailable.availability(),
            SpeechOverlapAvailability::Unavailable("helper is not installed".into())
        );
        let samples = vec![0_i16; SAMPLE_RATE as usize];
        assert_eq!(
            unavailable.analyze(request(&samples)).status,
            SpeechOverlapStatus::Unavailable
        );
    }

    #[cfg(unix)]
    #[test]
    fn configured_helper_protocol_verifies_pinned_model_and_maps_results() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("speech-overlap-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let helper = root.join("speech-overlap");
        let model = root.join("model.onnx");
        std::fs::write(&model, b"synthetic-speech-model").unwrap();
        let digest = hash_model(&model).unwrap();
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"--describe\" ]; then printf '{{\"protocolVersion\":1,\"detector\":\"speech_overlap\",\"modelId\":\"synthetic-model\",\"modelVersion\":\"test-1\",\"modelSha256\":\"{digest}\",\"sampleRate\":16000,\"channels\":1,\"maxDurationSeconds\":30,\"runtimeVersion\":\"native-test-1\"}}'; exit 0; fi\n[ \"$1\" = \"--model\" ] || exit 3\ncat >/dev/null\nprintf '{{\"protocol_version\":1,\"model_id\":\"synthetic-model\",\"model_version\":\"test-1\",\"model_sha256\":\"{digest}\",\"duration_ms\":1000,\"overlaps\":[{{\"start_ms\":120,\"end_ms\":440,\"confidence\":0.88}}]}}'\n"
        );
        std::fs::write(&helper, script).unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let backend = SpeechOverlapCliBackend::from_paths(
            helper,
            model.clone(),
            "synthetic-model",
            "test-1",
            &digest,
        )
        .unwrap();
        let samples = vec![0_i16; SAMPLE_RATE as usize];
        let result = backend.analyze(request(&samples));
        assert_eq!(result.status, SpeechOverlapStatus::Detected);
        assert_eq!(result.overlaps.len(), 1);
        assert_eq!(result.overlaps[0].started_at_ns, 1_120_000_000);
        assert_eq!(
            result.provenance.model_sha256.as_deref(),
            Some(digest.as_str())
        );

        assert!(
            SpeechOverlapCliBackend::from_paths(
                root.join("missing-helper"),
                model,
                "synthetic-model",
                "test-1",
                &"0".repeat(64)
            )
            .is_err()
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
