//! Bounded in-process ONNX Runtime speech-overlap adapter.
//!
//! Runs approved models that implement the explicit overlap-probability contract.

#[cfg(feature = "native-speech-onnx")]
use ort::value::{Tensor, TensorElementType, ValueType};
use serde::Serialize;
#[cfg(feature = "native-speech-onnx")]
use sha2::{Digest, Sha256};
#[cfg(feature = "native-speech-onnx")]
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

#[cfg(any(feature = "native-speech-onnx", test))]
const SAMPLE_RATE: u32 = 16_000;
#[cfg(any(feature = "native-speech-onnx", test))]
const MAX_WINDOW_NS: u64 = 30_000_000_000;
#[cfg(any(feature = "native-speech-onnx", test))]
const MAX_SAMPLES: usize = SAMPLE_RATE as usize * 30;
#[cfg(feature = "native-speech-onnx")]
const MAX_MODEL_BYTES: u64 = 128 * 1024 * 1024;
#[cfg(feature = "native-speech-onnx")]
const MAX_RUNTIME_BYTES: u64 = 256 * 1024 * 1024;
#[cfg(feature = "native-speech-onnx")]
const OVERLAP_CONTRACT: &str = "overlap-probability-20ms-v1";
#[cfg(feature = "native-speech-onnx")]
const FRAME_SAMPLES: usize = 320;
#[cfg(feature = "native-speech-onnx")]
const FRAME_NS: u64 = 20_000_000;
#[cfg(feature = "native-speech-onnx")]
const MAX_OVERLAPS: usize = 128;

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
    pub samples: &'a [i16],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpeechOverlapAvailability {
    Available,
    Unavailable(String),
}

pub trait NativeSpeechOverlapBackend: Send + Sync {
    fn availability(&self) -> SpeechOverlapAvailability;
    fn provenance(&self) -> Option<SpeechOverlapProvenance> {
        None
    }
    fn analyze(&self, request: SpeechOverlapRequest<'_>) -> SpeechOverlapObservation;
}

/// Runs a verified ONNX graph using the native runtime.
#[cfg(feature = "native-speech-onnx")]
pub struct OnnxSpeechOverlapBackend {
    model_id: String,
    model_version: String,
    model_sha256: String,
    runtime_version: String,
    session: std::sync::Mutex<ort::session::Session>,
}

pub struct UnavailableSpeechOverlapBackend {
    reason: String,
}

impl UnavailableSpeechOverlapBackend {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into().chars().take(256).collect(),
        }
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

// ort permits one environment per process. Keep only that environment alive
// between jobs. Models, sessions and media remain local to each discovery.
#[cfg(feature = "native-speech-onnx")]
fn runtime_environment(path: &Path, digest: &str) -> Result<ort::environment::Environment, String> {
    use std::sync::OnceLock;
    struct Runtime {
        library: PathBuf,
        digest: String,
        environment: ort::environment::Environment,
    }
    static RUNTIME: OnceLock<Result<Runtime, String>> = OnceLock::new();
    // Recheck the pin even on a cache hit. Changing the loaded library
    // requires a worker restart, including after a partial native load.
    verify_runtime_digest(path, digest)?;
    let runtime = RUNTIME
        .get_or_init(|| {
            let environment = ort::init_from(path)
                .map_err(|_| "ONNX Runtime native library could not be loaded".to_owned())?
                .build()
                .map_err(|_| "ONNX Runtime initialization failed".to_owned())?;
            Ok(Runtime {
                library: path.to_owned(),
                digest: digest.to_owned(),
                environment,
            })
        })
        .as_ref()
        .map_err(Clone::clone)?;
    if runtime.library != path || !runtime.digest.eq_ignore_ascii_case(digest) {
        return Err("ONNX Runtime library changed, restart the worker".into());
    }
    Ok(runtime.environment.clone())
}

#[cfg(feature = "native-speech-onnx")]
impl OnnxSpeechOverlapBackend {
    pub fn discover() -> Result<Self, String> {
        if required_env("PROCTORING_SPEECH_OVERLAP_MODEL_CONTRACT")? != OVERLAP_CONTRACT {
            return Err("unsupported speech-overlap ONNX tensor contract".into());
        }
        let model = std::env::var_os("PROCTORING_SPEECH_OVERLAP_MODEL_PATH")
            .map(PathBuf::from)
            .ok_or_else(|| "PROCTORING_SPEECH_OVERLAP_MODEL_PATH is not configured".to_owned())?;
        let model_id = required_env("PROCTORING_SPEECH_OVERLAP_MODEL_ID")?;
        let model_version = required_env("PROCTORING_SPEECH_OVERLAP_MODEL_VERSION")?;
        let expected = required_env("PROCTORING_SPEECH_OVERLAP_MODEL_SHA256")?.to_ascii_lowercase();
        if !valid_sha256(&expected) {
            return Err("speech-overlap model SHA-256 pin is invalid".into());
        }
        if std::fs::symlink_metadata(&model)
            .map_err(|_| "configured speech-overlap model is unavailable".to_owned())?
            .file_type()
            .is_symlink()
        {
            return Err("speech-overlap model symlinks are not allowed".into());
        }
        let bytes = read_model(&model)?;
        let digest = format!("{:x}", Sha256::digest(&bytes));
        if digest != expected {
            return Err("speech-overlap model digest does not match its configured pin".into());
        }
        let ort_path = std::env::var_os("PROCTORING_ONNXRUNTIME_LIBRARY")
            .map(PathBuf::from)
            .ok_or_else(|| "PROCTORING_ONNXRUNTIME_LIBRARY is not configured".to_owned())?;
        let ort_digest = required_env("PROCTORING_ONNXRUNTIME_LIBRARY_SHA256")?;
        let environment = runtime_environment(&ort_path, &ort_digest)?;
        let builder = ort::session::Session::builder(&environment)
            .map_err(|_| "ONNX Runtime session builder is unavailable")?;
        let model_session = builder
            .with_intra_threads(1)
            .map_err(|_| "ONNX Runtime thread limit could not be set")?
            .commit_from_memory(&bytes)
            .map_err(|_| {
                "ONNX Runtime could not open the configured speech-overlap model".to_owned()
            })?;
        let [input] = model_session.inputs() else {
            return Err("speech overlap requires exactly one waveform input".into());
        };
        let [output] = model_session.outputs() else {
            return Err("speech overlap requires exactly one probability output".into());
        };
        if input.name() != "waveform"
            || output.name() != "overlap_probability"
            || !matches!(input.dtype(), ValueType::Tensor { ty: TensorElementType::Float32, shape, .. } if &shape[..] == [1, 1, -1])
            || !matches!(output.dtype(), ValueType::Tensor { ty: TensorElementType::Float32, shape, .. } if &shape[..] == [1, -1])
        {
            return Err("speech-overlap ONNX graph does not match the selected contract".into());
        }
        Ok(Self {
            model_id,
            model_version,
            model_sha256: digest,
            runtime_version: format!("sha256:{}", ort_digest.to_ascii_lowercase()),
            session: std::sync::Mutex::new(model_session),
        })
    }

    fn provenance(&self) -> SpeechOverlapProvenance {
        SpeechOverlapProvenance {
            component_id: "proctoring.native.speech-overlap.onnxruntime",
            component_version: Some(self.runtime_version.clone()),
            model_id: Some(self.model_id.clone()),
            model_version: Some(self.model_version.clone()),
            model_sha256: Some(self.model_sha256.clone()),
            configuration_id: OVERLAP_CONTRACT,
        }
    }
}

#[cfg(feature = "native-speech-onnx")]
impl NativeSpeechOverlapBackend for OnnxSpeechOverlapBackend {
    fn availability(&self) -> SpeechOverlapAvailability {
        SpeechOverlapAvailability::Available
    }

    fn provenance(&self) -> Option<SpeechOverlapProvenance> {
        Some(self.provenance())
    }

    fn analyze(&self, request: SpeechOverlapRequest<'_>) -> SpeechOverlapObservation {
        let result = validate_request(&request).and_then(|_| {
            let frames = request.samples.len().div_ceil(FRAME_SAMPLES);
            let mut pcm: Vec<f32> = request
                .samples
                .iter()
                .map(|&sample| f32::from(sample) / 32768.0)
                .collect();
            pcm.resize(frames * FRAME_SAMPLES, 0.0);
            let waveform = Tensor::from_array(([1, 1, pcm.len()], pcm))
                .map_err(|_| "speech-overlap waveform tensor could not be created")?;
            let mut session = self
                .session
                .lock()
                .map_err(|_| "speech-overlap session is unavailable")?;
            let output = session
                .run(ort::inputs![waveform])
                .map_err(|_| "speech-overlap inference failed")?;
            let (shape, probabilities) = output
                .get("overlap_probability")
                .ok_or("speech-overlap probabilities are missing")?
                .try_extract_tensor::<f32>()
                .map_err(|_| "speech-overlap output is not a float tensor")?;
            if &shape[..] != [1, frames as i64] {
                return Err("speech-overlap output timing does not match the waveform".into());
            }
            overlap_intervals(request, probabilities)
        });
        match result {
            Ok(overlaps) => {
                let status = if overlaps.is_empty() {
                    SpeechOverlapStatus::NotDetected
                } else {
                    SpeechOverlapStatus::Detected
                };
                observation(request, status, overlaps, None, self.provenance())
            }
            Err(reason) => observation(
                request,
                SpeechOverlapStatus::Failed,
                Vec::new(),
                Some(reason),
                self.provenance(),
            ),
        }
    }
}

#[cfg(feature = "native-speech-onnx")]
fn overlap_intervals(
    request: SpeechOverlapRequest<'_>,
    probabilities: &[f32],
) -> Result<Vec<SpeechOverlapInterval>, String> {
    let sample_duration = request.samples.len() as u64 * 1_000_000_000 / u64::from(SAMPLE_RATE);
    let limit = request
        .ended_at_ns
        .min(request.started_at_ns.saturating_add(sample_duration));
    let mut overlaps: Vec<SpeechOverlapInterval> = Vec::new();
    for (index, &confidence) in probabilities.iter().enumerate() {
        if !(0.0..=1.0).contains(&confidence) {
            return Err("speech-overlap output contains an invalid probability".into());
        }
        let start = request
            .started_at_ns
            .saturating_add(index as u64 * FRAME_NS);
        if confidence < 0.5 || start >= limit {
            continue;
        }
        let end = start.saturating_add(FRAME_NS).min(limit);
        if let Some(prior) = overlaps
            .last_mut()
            .filter(|prior| prior.ended_at_ns == start)
        {
            prior.ended_at_ns = end;
            prior.confidence = prior.confidence.max(confidence);
        } else {
            if overlaps.len() == MAX_OVERLAPS {
                return Err("speech-overlap output exceeds the interval bound".into());
            }
            overlaps.push(SpeechOverlapInterval {
                started_at_ns: start,
                ended_at_ns: end,
                confidence,
            });
        }
    }
    Ok(overlaps)
}

#[cfg(any(feature = "native-speech-onnx", test))]
fn validate_request(r: &SpeechOverlapRequest<'_>) -> Result<u64, String> {
    if r.source_id.trim().is_empty()
        || r.source_id.len() > 256
        || r.source_id.chars().any(char::is_control)
    {
        return Err("speech-overlap source ID must contain 1 to 256 bytes".into());
    }
    if r.sample_rate != SAMPLE_RATE {
        return Err("speech-overlap input must be mono 16 kHz signed PCM".into());
    }
    let d = r.ended_at_ns.saturating_sub(r.started_at_ns);
    if r.started_at_ns == 0
        || r.ended_at_ns <= r.started_at_ns
        || !(500_000_000..=MAX_WINDOW_NS).contains(&d)
    {
        return Err("speech-overlap window must be between 500 ms and 30 seconds".into());
    }
    if r.samples.is_empty() || r.samples.len() > MAX_SAMPLES {
        return Err("speech-overlap sample count is outside its configured bound".into());
    }
    let sample_ns = (r.samples.len() as u128 * 1_000_000_000 / u128::from(SAMPLE_RATE)) as u64;
    if sample_ns.abs_diff(d) > 200_000_000 {
        return Err("speech-overlap samples do not match the supplied timeline interval".into());
    }
    Ok(d)
}

fn observation(
    r: SpeechOverlapRequest<'_>,
    status: SpeechOverlapStatus,
    overlaps: Vec<SpeechOverlapInterval>,
    reason: Option<String>,
    provenance: SpeechOverlapProvenance,
) -> SpeechOverlapObservation {
    SpeechOverlapObservation {
        source_id: r.source_id.to_owned(),
        started_at_ns: r.started_at_ns,
        ended_at_ns: r.ended_at_ns,
        status,
        overlaps,
        reason,
        provenance,
    }
}
fn empty_provenance() -> SpeechOverlapProvenance {
    SpeechOverlapProvenance {
        component_id: "proctoring.native.speech-overlap.onnxruntime",
        component_version: None,
        model_id: None,
        model_version: None,
        model_sha256: None,
        configuration_id: "pcm-s16le-mono-16000;max-duration=30s;max-overlaps=128",
    }
}
#[cfg(feature = "native-speech-onnx")]
fn required_env(name: &str) -> Result<String, String> {
    let s = std::env::var(name).map_err(|_| format!("{name} is not configured"))?;
    if s.trim().is_empty() || s.len() > 128 || s.chars().any(char::is_control) {
        return Err(format!("{name} is invalid"));
    }
    Ok(s)
}
#[cfg(feature = "native-speech-onnx")]
fn valid_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}
#[cfg(feature = "native-speech-onnx")]
fn verify_runtime_digest(path: &Path, expected: &str) -> Result<(), String> {
    if !path.is_absolute() || !valid_sha256(expected) {
        return Err("ONNX Runtime needs an absolute library path and valid SHA-256 pin".into());
    }
    let metadata = path
        .symlink_metadata()
        .map_err(|_| "ONNX Runtime library is unavailable")?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_RUNTIME_BYTES {
        return Err("ONNX Runtime library is not a regular file within its size bound".into());
    }
    let file = File::open(path).map_err(|_| "ONNX Runtime library could not be opened")?;
    let mut digest = Sha256::new();
    let read = std::io::copy(&mut file.take(metadata.len() + 1), &mut digest)
        .map_err(|_| "ONNX Runtime library could not be read")?;
    if read != metadata.len() || !format!("{:x}", digest.finalize()).eq_ignore_ascii_case(expected)
    {
        return Err("ONNX Runtime library digest does not match its configured pin".into());
    }
    Ok(())
}
#[cfg(feature = "native-speech-onnx")]
fn read_model(path: &std::path::Path) -> Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|_| "speech-overlap model is unavailable".to_owned())?;
    let metadata = file
        .metadata()
        .map_err(|_| "speech-overlap model metadata is unavailable".to_owned())?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_MODEL_BYTES {
        return Err("speech-overlap model file is outside its configured size bound".into());
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(metadata.len() as usize)
        .map_err(|_| "speech-overlap model buffer is unavailable".to_owned())?;
    file.take(metadata.len())
        .read_to_end(&mut bytes)
        .map_err(|_| "speech-overlap model could not be read".to_owned())?;
    if bytes.len() as u64 != metadata.len() {
        return Err("speech-overlap model changed while loading".into());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "native-speech-onnx")]
    #[test]
    fn probabilities_are_merged_clipped_and_validated() {
        let samples = [0; 1_100];
        let request = SpeechOverlapRequest {
            source_id: "microphone",
            started_at_ns: 1_000_000_000,
            ended_at_ns: 1_068_000_000,
            sample_rate: SAMPLE_RATE,
            samples: &samples,
        };
        let intervals = overlap_intervals(request, &[0.4, 0.6, 0.9, 0.7]).unwrap();
        assert_eq!(intervals.len(), 1);
        assert_eq!(intervals[0].started_at_ns, 1_020_000_000);
        assert_eq!(intervals[0].ended_at_ns, request.ended_at_ns);
        assert_eq!(intervals[0].confidence, 0.9);
        assert!(overlap_intervals(request, &[f32::NAN]).is_err());
    }

    #[cfg(feature = "native-speech-onnx")]
    #[test]
    #[ignore = "requires a pinned ONNX Runtime and a frame-mean synthetic graph"]
    fn native_onnx_contract_runs_synthetic_waveform() {
        // A queue worker drops the previous job's session before the next discovery.
        drop(OnnxSpeechOverlapBackend::discover().unwrap());
        let backend = OnnxSpeechOverlapBackend::discover().unwrap();
        let mut samples = [0; 8_000];
        samples[320..960].fill(24_576);
        let result = backend.analyze(SpeechOverlapRequest {
            source_id: "microphone",
            started_at_ns: 1_000_000_000,
            ended_at_ns: 1_500_000_000,
            sample_rate: SAMPLE_RATE,
            samples: &samples,
        });
        assert_eq!(
            result.status,
            SpeechOverlapStatus::Detected,
            "{:?}",
            result.reason
        );
        assert_eq!(result.overlaps.len(), 1);
        assert_eq!(result.overlaps[0].started_at_ns, 1_020_000_000);
        assert_eq!(result.overlaps[0].ended_at_ns, 1_060_000_000);
        assert_eq!(result.overlaps[0].confidence, 0.75);
    }

    #[cfg(feature = "native-speech-onnx")]
    #[test]
    #[ignore = "requires deliberately missing, damaged or incompatible native model fixtures"]
    fn native_onnx_rejects_invalid_inputs_without_a_detection() {
        let expected = match std::env::var("PROCTORING_FIXTURE_CASE").unwrap().as_str() {
            "disabled" => "PROCTORING_SPEECH_OVERLAP_MODEL_PATH is not configured",
            "missing" => "configured speech-overlap model is unavailable",
            "corrupt" => "speech-overlap model digest does not match its configured pin",
            "incompatible" => "speech-overlap ONNX graph does not match the selected contract",
            _ => panic!("unknown fixture"),
        };
        let reason = OnnxSpeechOverlapBackend::discover().err().unwrap();
        assert_eq!(reason, expected);
        let unavailable = UnavailableSpeechOverlapBackend::new(&reason);
        let result = unavailable.analyze(SpeechOverlapRequest {
            source_id: "microphone",
            started_at_ns: 1_000_000_000,
            ended_at_ns: 2_000_000_000,
            sample_rate: SAMPLE_RATE,
            samples: &vec![i16::MAX; SAMPLE_RATE as usize],
        });
        assert_eq!(result.status, SpeechOverlapStatus::Unavailable);
        assert!(result.overlaps.is_empty());
    }

    #[cfg(feature = "native-speech-onnx")]
    #[test]
    fn runtime_pin_checks_exact_file_bytes_before_loading() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let digest = format!("{:x}", Sha256::digest(include_bytes!("../Cargo.toml")));
        assert!(verify_runtime_digest(&path, &digest).is_ok());
        assert!(
            verify_runtime_digest(&path, &"0".repeat(64))
                .unwrap_err()
                .contains("does not match")
        );
        assert!(verify_runtime_digest(Path::new("Cargo.toml"), &digest).is_err());
    }

    #[test]
    fn bounded_aligned_windows_are_required() {
        let samples = vec![0i16; SAMPLE_RATE as usize];
        let request = SpeechOverlapRequest {
            source_id: "mic",
            started_at_ns: 1_000_000_000,
            ended_at_ns: 2_000_000_000,
            sample_rate: SAMPLE_RATE,
            samples: &samples,
        };
        assert!(validate_request(&request).is_ok());
        assert!(
            validate_request(&SpeechOverlapRequest {
                sample_rate: 48_000,
                ..request
            })
            .is_err()
        );
    }
    #[test]
    fn unavailable_backend_never_fabricates_detection() {
        let b = UnavailableSpeechOverlapBackend::new("unknown graph contract");
        let samples = vec![0i16; SAMPLE_RATE as usize];
        let r = b.analyze(SpeechOverlapRequest {
            source_id: "mic",
            started_at_ns: 1_000_000_000,
            ended_at_ns: 2_000_000_000,
            sample_rate: SAMPLE_RATE,
            samples: &samples,
        });
        assert_eq!(r.status, SpeechOverlapStatus::Unavailable);
        assert!(r.overlaps.is_empty());
    }
}
