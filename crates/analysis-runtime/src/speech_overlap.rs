//! Bounded in-process ONNX Runtime speech-overlap adapter.
//!
//! The repository does not currently contain an evidenced tensor contract for
//! its pinned pyannote export. We load the provisioned ONNX Runtime and model
//! natively, inspect the graph through the ORT API, and fail closed until that
//! contract is reviewed and implemented. No subprocess protocol is used.

use serde::Serialize;
#[cfg(feature = "native-speech-onnx")]
use sha2::{Digest, Sha256};
#[cfg(feature = "native-speech-onnx")]
use std::{fs::File, io::Read, path::PathBuf};

#[cfg(any(feature = "native-speech-onnx", test))]
const SAMPLE_RATE: u32 = 16_000;
#[cfg(any(feature = "native-speech-onnx", test))]
const MAX_WINDOW_NS: u64 = 30_000_000_000;
#[cfg(any(feature = "native-speech-onnx", test))]
const MAX_SAMPLES: usize = SAMPLE_RATE as usize * 30;
#[cfg(feature = "native-speech-onnx")]
const MAX_MODEL_BYTES: u64 = 128 * 1024 * 1024;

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

/// Uses the ONNX Runtime C API in-process (`ort`'s load-dynamic backend).
/// The pinned export's input/output contract is not in this repository, so a
/// successfully opened session remains unavailable rather than guessed at.
#[cfg(feature = "native-speech-onnx")]
pub struct OnnxSpeechOverlapBackend {
    model_id: String,
    model_version: String,
    model_sha256: String,
    runtime_version: String,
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

#[cfg(feature = "native-speech-onnx")]
impl OnnxSpeechOverlapBackend {
    pub fn discover() -> Result<Self, String> {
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
        // This creates a native ORT session and reads its graph metadata. We do
        // not infer semantics from tensor names or dimensions: the export
        // recipe and contract are explicitly unverified in docs/reference/analysis-capabilities.md.
        let environment = ort::init_from(ort_path)
            .map_err(|_| "ONNX Runtime native library could not be loaded".to_owned())?
            .build()
            .map_err(|_| "ONNX Runtime initialization failed".to_owned())?;
        let model_session = ort::session::Session::builder(&environment)
            .and_then(|mut b| b.commit_from_memory(&bytes))
            .map_err(|_| {
                "ONNX Runtime could not open the configured speech-overlap model".to_owned()
            })?;
        let graph_signature = format!(
            "inputs={};outputs={}",
            model_session.inputs().len(),
            model_session.outputs().len()
        );
        drop(model_session);
        drop(environment);
        Ok(Self {
            model_id,
            model_version,
            model_sha256: digest,
            runtime_version: format!(
                "{};{graph_signature}",
                ort::info().chars().take(96).collect::<String>()
            ),
        })
    }

    fn provenance(&self) -> SpeechOverlapProvenance {
        SpeechOverlapProvenance {
            component_id: "proctoring.native.speech-overlap.onnxruntime",
            component_version: Some(self.runtime_version.clone()),
            model_id: Some(self.model_id.clone()),
            model_version: Some(self.model_version.clone()),
            model_sha256: Some(self.model_sha256.clone()),
            configuration_id: "pcm-s16le-mono-16000;max-duration=30s;max-overlaps=128",
        }
    }
}

#[cfg(feature = "native-speech-onnx")]
impl NativeSpeechOverlapBackend for OnnxSpeechOverlapBackend {
    fn availability(&self) -> SpeechOverlapAvailability {
        SpeechOverlapAvailability::Unavailable(
            "speech-overlap ONNX tensor contract is unavailable".into(),
        )
    }

    fn provenance(&self) -> Option<SpeechOverlapProvenance> {
        Some(self.provenance())
    }

    fn analyze(&self, request: SpeechOverlapRequest<'_>) -> SpeechOverlapObservation {
        let (status, reason) = match validate_request(&request) {
            Ok(_) => (
                SpeechOverlapStatus::Unavailable,
                "speech-overlap ONNX tensor contract is unavailable".into(),
            ),
            Err(reason) => (SpeechOverlapStatus::Failed, reason),
        };
        observation(request, status, Vec::new(), Some(reason), self.provenance())
    }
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
