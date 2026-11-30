//! Bounded gaze-estimation and per-recording calibration through an external
//! native helper. The model and helper are provisioned by a branded release;
//! this crate neither downloads nor redistributes either artifact.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Mutex, TryLockError},
    thread,
    time::{Duration, Instant},
};

const FRAME_WIDTH: u32 = 320;
const FRAME_HEIGHT: u32 = 320;
const FRAME_BYTES: usize = FRAME_WIDTH as usize * FRAME_HEIGHT as usize * 3;
const MAX_MODEL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_HELPER_OUTPUT: usize = 4096;
const HELPER_DEADLINE: Duration = Duration::from_secs(5);
const DISCOVERY_DEADLINE: Duration = Duration::from_secs(2);
const MAX_CALIBRATION_SAMPLES: usize = 25;
const MIN_CALIBRATION_SAMPLES: usize = 6;
const MIN_CONFIDENCE: f32 = 0.35;
const CALIBRATION_TARGET_SAMPLES: usize = 3;
const DEFAULT_MODEL_ID: &str = "beloai-proctoring-face-landmarker";

static GAZE_PROCESS_SLOT: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GazeState {
    Calibrated,
    Uncalibrated,
    LowConfidence,
    Unavailable,
    Failed,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GazeProvenance {
    pub component_id: &'static str,
    pub component_version: String,
    pub runtime_version: Option<String>,
    pub model_id: Option<String>,
    pub model_version: Option<String>,
    pub model_sha256: Option<String>,
    pub configuration_id: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GazeObservation {
    pub source_id: String,
    pub timeline_offset_ns: u64,
    pub state: GazeState,
    /// Normalized screen coordinates in the calibrated display rectangle.
    /// They are absent when calibration or confidence is insufficient.
    pub screen_x: Option<f32>,
    pub screen_y: Option<f32>,
    pub confidence: Option<f32>,
    pub calibration_id: Option<String>,
    pub reason: Option<String>,
    pub provenance: GazeProvenance,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GazeError {
    InvalidSource,
    InvalidTimestamp,
    InvalidFrame,
    InvalidFeatures,
    InvalidCalibration,
    LowConfidenceCalibrationSample,
}

impl std::fmt::Display for GazeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidSource => "gaze source identifier is invalid",
            Self::InvalidTimestamp => "gaze timestamps are not strictly increasing",
            Self::InvalidFrame => "gaze input must be a bounded 320x320 BGR24 frame",
            Self::InvalidFeatures => "gaze helper returned invalid normalized features",
            Self::InvalidCalibration => "gaze calibration is incomplete or ill-conditioned",
            Self::LowConfidenceCalibrationSample => {
                "gaze calibration sample confidence is below threshold"
            }
        })
    }
}

impl std::error::Error for GazeError {}

/// A helper output in camera-relative normalized coordinates. These transient
/// features are used for calibration and are never included in observations.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GazeFeatures {
    pub x: f32,
    pub y: f32,
    pub confidence: f32,
}

impl GazeFeatures {
    fn validate(self) -> Result<Self, GazeError> {
        if !self.x.is_finite()
            || !self.y.is_finite()
            || !self.confidence.is_finite()
            || !(-1.0..=1.0).contains(&self.x)
            || !(-1.0..=1.0).contains(&self.y)
            || !(0.0..=1.0).contains(&self.confidence)
        {
            return Err(GazeError::InvalidFeatures);
        }
        Ok(self)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CalibrationSample {
    pub features: GazeFeatures,
    /// Normalized target position on the selected display, in [0, 1].
    pub target_x: f32,
    pub target_y: f32,
}

/// A normalized 3x3 calibration target, ordered from the top-left across each
/// row. The inset avoids asking the participant to fixate directly on display
/// edges, where camera geometry and physical bezels can make observations less
/// stable.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CalibrationTarget {
    TopLeft,
    TopCenter,
    TopRight,
    MiddleLeft,
    Center,
    MiddleRight,
    BottomLeft,
    BottomCenter,
    BottomRight,
}

impl CalibrationTarget {
    pub const ALL: [Self; 9] = [
        Self::TopLeft,
        Self::TopCenter,
        Self::TopRight,
        Self::MiddleLeft,
        Self::Center,
        Self::MiddleRight,
        Self::BottomLeft,
        Self::BottomCenter,
        Self::BottomRight,
    ];

    pub fn normalized_position(self) -> (f32, f32) {
        let columns = match self {
            Self::TopLeft | Self::MiddleLeft | Self::BottomLeft => 0.05,
            Self::TopCenter | Self::Center | Self::BottomCenter => 0.5,
            Self::TopRight | Self::MiddleRight | Self::BottomRight => 0.95,
        };
        let rows = match self {
            Self::TopLeft | Self::TopCenter | Self::TopRight => 0.05,
            Self::MiddleLeft | Self::Center | Self::MiddleRight => 0.5,
            Self::BottomLeft | Self::BottomCenter | Self::BottomRight => 0.95,
        };
        (columns, rows)
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GazeCalibrationProgress {
    pub next_target: Option<CalibrationTarget>,
    pub completed_targets: usize,
    pub total_targets: usize,
    pub samples_per_target: [usize; 9],
    pub required_samples_per_target: usize,
}

/// In-memory participant calibration workflow. Camera-relative features are
/// retained only until `finish`, which consumes this collector and returns the
/// coefficient-only calibration. Raw frames and feature samples must not be
/// persisted by the caller.
#[derive(Default)]
pub struct GazeCalibrationCollector {
    samples: [Vec<GazeFeatures>; 9],
}

impl GazeCalibrationCollector {
    pub fn progress(&self) -> GazeCalibrationProgress {
        let samples_per_target = std::array::from_fn(|index| self.samples[index].len());
        let completed_targets = samples_per_target
            .iter()
            .filter(|count| **count >= CALIBRATION_TARGET_SAMPLES)
            .count();
        let next_target = CalibrationTarget::ALL
            .iter()
            .enumerate()
            .find(|(index, _)| self.samples[*index].len() < CALIBRATION_TARGET_SAMPLES)
            .map(|(_, target)| *target);
        GazeCalibrationProgress {
            next_target,
            completed_targets,
            total_targets: CalibrationTarget::ALL.len(),
            samples_per_target,
            required_samples_per_target: CALIBRATION_TARGET_SAMPLES,
        }
    }

    /// Add one camera feature estimate for the currently displayed target.
    /// The caller should only submit a sample after the participant has fixated
    /// the requested target for its UI-defined settling interval.
    pub fn record(
        &mut self,
        target: CalibrationTarget,
        features: GazeFeatures,
    ) -> Result<bool, GazeError> {
        let features = features.validate()?;
        if features.confidence < MIN_CONFIDENCE {
            return Err(GazeError::LowConfidenceCalibrationSample);
        }
        let index = CalibrationTarget::ALL
            .iter()
            .position(|candidate| *candidate == target)
            .expect("calibration target belongs to the fixed target set");
        if self.progress().next_target != Some(target) {
            return Err(GazeError::InvalidCalibration);
        }
        self.samples[index].push(features);
        Ok(self.samples[index].len() == CALIBRATION_TARGET_SAMPLES)
    }

    /// Finish only after all nine targets have the required number of valid
    /// samples. The fitted result contains no raw features or frames.
    pub fn finish(self) -> Result<GazeCalibration, GazeError> {
        if self
            .samples
            .iter()
            .any(|samples| samples.len() < CALIBRATION_TARGET_SAMPLES)
        {
            return Err(GazeError::InvalidCalibration);
        }
        let calibration_samples: Vec<_> = CalibrationTarget::ALL
            .iter()
            .enumerate()
            .map(|(index, target)| {
                let features = &self.samples[index];
                let count = features.len() as f32;
                let average = GazeFeatures {
                    x: features.iter().map(|sample| sample.x).sum::<f32>() / count,
                    y: features.iter().map(|sample| sample.y).sum::<f32>() / count,
                    confidence: features.iter().map(|sample| sample.confidence).sum::<f32>()
                        / count,
                };
                let (target_x, target_y) = target.normalized_position();
                CalibrationSample {
                    features: average,
                    target_x,
                    target_y,
                }
            })
            .collect();
        GazeCalibration::fit(&calibration_samples)
    }
}

/// Two affine least-squares maps from camera-relative gaze features to screen
/// coordinates. It contains no face landmarks or raw image data.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GazeCalibration {
    x_coefficients: [f64; 3],
    y_coefficients: [f64; 3],
    calibration_id: String,
    sample_count: usize,
}

impl GazeCalibration {
    /// Restore coefficient-only calibration state from the OS credential store.
    /// Stored calibration is rejected unless its dimensions, coefficients, and
    /// identifier satisfy the same constraints as a newly fitted result.
    pub fn validate(&self) -> Result<(), GazeError> {
        if self.sample_count < MIN_CALIBRATION_SAMPLES
            || self.sample_count > MAX_CALIBRATION_SAMPLES
            || self.calibration_id.len() != 25
            || !self.calibration_id.starts_with("gaze-cal-")
            || !self.calibration_id[9..]
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
            || self
                .x_coefficients
                .iter()
                .chain(self.y_coefficients.iter())
                .any(|value| !value.is_finite() || value.abs() > 10.0)
        {
            return Err(GazeError::InvalidCalibration);
        }
        Ok(())
    }

    pub fn fit(samples: &[CalibrationSample]) -> Result<Self, GazeError> {
        if !(MIN_CALIBRATION_SAMPLES..=MAX_CALIBRATION_SAMPLES).contains(&samples.len()) {
            return Err(GazeError::InvalidCalibration);
        }
        let mut gram = [[0.0f64; 3]; 3];
        let mut x_rhs = [0.0f64; 3];
        let mut y_rhs = [0.0f64; 3];
        let mut targets = Vec::with_capacity(samples.len());
        let mut min_target_x = 1.0f32;
        let mut max_target_x = 0.0f32;
        let mut min_target_y = 1.0f32;
        let mut max_target_y = 0.0f32;
        let mut digest = Sha256::new();
        digest.update(b"proctoring.gaze-calibration.v1\0");
        for sample in samples {
            let features = sample.features.validate()?;
            if features.confidence < MIN_CONFIDENCE {
                return Err(GazeError::InvalidCalibration);
            }
            if !sample.target_x.is_finite()
                || !sample.target_y.is_finite()
                || !(0.0..=1.0).contains(&sample.target_x)
                || !(0.0..=1.0).contains(&sample.target_y)
            {
                return Err(GazeError::InvalidCalibration);
            }
            min_target_x = min_target_x.min(sample.target_x);
            max_target_x = max_target_x.max(sample.target_x);
            min_target_y = min_target_y.min(sample.target_y);
            max_target_y = max_target_y.max(sample.target_y);
            let row = [features.x as f64, features.y as f64, 1.0];
            for i in 0..3 {
                for j in 0..3 {
                    gram[i][j] += row[i] * row[j];
                }
                x_rhs[i] += row[i] * sample.target_x as f64;
                y_rhs[i] += row[i] * sample.target_y as f64;
            }
            digest.update(features.x.to_bits().to_le_bytes());
            digest.update(features.y.to_bits().to_le_bytes());
            digest.update(features.confidence.to_bits().to_le_bytes());
            digest.update(sample.target_x.to_bits().to_le_bytes());
            digest.update(sample.target_y.to_bits().to_le_bytes());
            targets.push((sample.target_x, sample.target_y));
        }
        // Require at least four distinct targets, preventing a repeated-target
        // set from masquerading as a usable calibration.
        targets.sort_by(|left, right| {
            left.1
                .total_cmp(&right.1)
                .then_with(|| left.0.total_cmp(&right.0))
        });
        targets.dedup_by(|left, right| {
            (left.0 - right.0).abs() < 0.02 && (left.1 - right.1).abs() < 0.02
        });
        if targets.len() < 4
            || max_target_x - min_target_x < 0.5
            || max_target_y - min_target_y < 0.5
        {
            return Err(GazeError::InvalidCalibration);
        }
        let target_mean_x =
            targets.iter().map(|target| target.0 as f64).sum::<f64>() / targets.len() as f64;
        let target_mean_y =
            targets.iter().map(|target| target.1 as f64).sum::<f64>() / targets.len() as f64;
        let mut target_x_variance = 0.0;
        let mut target_y_variance = 0.0;
        let mut target_covariance = 0.0;
        for (target_x, target_y) in &targets {
            let x = *target_x as f64 - target_mean_x;
            let y = *target_y as f64 - target_mean_y;
            target_x_variance += x * x;
            target_y_variance += y * y;
            target_covariance += x * y;
        }
        if target_x_variance * target_y_variance - target_covariance.powi(2) < 1e-4 {
            return Err(GazeError::InvalidCalibration);
        }
        let x_coefficients = solve_3x3(gram, x_rhs).ok_or(GazeError::InvalidCalibration)?;
        let y_coefficients = solve_3x3(gram, y_rhs).ok_or(GazeError::InvalidCalibration)?;
        Ok(Self {
            x_coefficients,
            y_coefficients,
            calibration_id: format!("gaze-cal-{}", &hex_digest(digest.finalize())[..16]),
            sample_count: samples.len(),
        })
    }

    pub fn calibration_id(&self) -> &str {
        &self.calibration_id
    }

    pub fn sample_count(&self) -> usize {
        self.sample_count
    }

    pub fn map(&self, features: GazeFeatures) -> Result<(f32, f32), GazeError> {
        self.validate()?;
        let features = features.validate()?;
        let row = [features.x as f64, features.y as f64, 1.0];
        let x = dot(row, self.x_coefficients);
        let y = dot(row, self.y_coefficients);
        if !x.is_finite()
            || !y.is_finite()
            || !(-0.1..=1.1).contains(&x)
            || !(-0.1..=1.1).contains(&y)
        {
            return Err(GazeError::InvalidFeatures);
        }
        Ok((x.clamp(0.0, 1.0) as f32, y.clamp(0.0, 1.0) as f32))
    }
}

fn solve_3x3(mut matrix: [[f64; 3]; 3], mut rhs: [f64; 3]) -> Option<[f64; 3]> {
    for pivot in 0..3 {
        let best = (pivot..3).max_by(|left, right| {
            matrix[*left][pivot]
                .abs()
                .total_cmp(&matrix[*right][pivot].abs())
        })?;
        if matrix[best][pivot].abs() < 1e-8 {
            return None;
        }
        if best != pivot {
            matrix.swap(best, pivot);
            rhs.swap(best, pivot);
        }
        let divisor = matrix[pivot][pivot];
        for column in pivot..3 {
            matrix[pivot][column] /= divisor;
        }
        rhs[pivot] /= divisor;
        for row in 0..3 {
            if row == pivot {
                continue;
            }
            let factor = matrix[row][pivot];
            for column in pivot..3 {
                matrix[row][column] -= factor * matrix[pivot][column];
            }
            rhs[row] -= factor * rhs[pivot];
        }
    }
    rhs.iter().all(|value| value.is_finite()).then_some(rhs)
}

fn dot(left: [f64; 3], right: [f64; 3]) -> f64 {
    left[0] * right[0] + left[1] * right[1] + left[2] * right[2]
}

fn hex_digest(bytes: impl AsRef<[u8]>) -> String {
    bytes
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn valid_pin(value: &str, max_len: usize) -> bool {
    !value.trim().is_empty()
        && value.len() <= max_len
        && !value.eq_ignore_ascii_case("latest")
        && !value.contains('*')
        && !value.chars().any(char::is_whitespace)
}

pub trait GazeBackend: Send + Sync {
    fn provenance(&self) -> GazeProvenance;
    fn estimate(&self, bgr_320x320: &[u8]) -> Result<GazeFeatures, GazeBackendError>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GazeBackendError {
    Unavailable(String),
    Failed(String),
}

pub struct GazeAnalyzer {
    source_id: String,
    last_timestamp_ns: Option<u64>,
}

/// One helper evaluation plus its public observation and an ephemeral feature
/// value for the in-process calibration collector. Callers must never persist
/// or serialize `features`.
pub struct GazeAnalysis {
    pub observation: GazeObservation,
    pub features: Option<GazeFeatures>,
}

impl GazeAnalyzer {
    pub fn new(source_id: impl Into<String>) -> Result<Self, GazeError> {
        let source_id = source_id.into();
        if source_id.is_empty() || source_id.len() > 128 {
            return Err(GazeError::InvalidSource);
        }
        Ok(Self {
            source_id,
            last_timestamp_ns: None,
        })
    }

    pub fn analyze(
        &mut self,
        timeline_offset_ns: u64,
        bgr_320x320: &[u8],
        backend: &dyn GazeBackend,
        calibration: Option<&GazeCalibration>,
    ) -> Result<GazeObservation, GazeError> {
        self.analyze_with_features(timeline_offset_ns, bgr_320x320, backend, calibration)
            .map(|analysis| analysis.observation)
    }

    pub fn analyze_with_features(
        &mut self,
        timeline_offset_ns: u64,
        bgr_320x320: &[u8],
        backend: &dyn GazeBackend,
        calibration: Option<&GazeCalibration>,
    ) -> Result<GazeAnalysis, GazeError> {
        self.validate_timestamp(timeline_offset_ns)?;
        if bgr_320x320.len() != FRAME_BYTES {
            return Err(GazeError::InvalidFrame);
        }
        self.last_timestamp_ns = Some(timeline_offset_ns);
        let provenance = backend.provenance();
        match backend.estimate(bgr_320x320) {
            Ok(features) => {
                let features = match features.validate() {
                    Ok(features) => features,
                    Err(_) => {
                        return Ok(GazeAnalysis {
                            observation: observation(
                                &self.source_id,
                                timeline_offset_ns,
                                GazeState::Failed,
                                None,
                                None,
                                None,
                                Some("gaze helper returned invalid features".into()),
                                provenance,
                            ),
                            features: None,
                        });
                    }
                };
                let transient_features = Some(features);
                let Some(calibration) = calibration else {
                    return Ok(GazeAnalysis {
                        observation: observation(
                            &self.source_id,
                            timeline_offset_ns,
                            GazeState::Uncalibrated,
                            None,
                            None,
                            Some(features.confidence),
                            Some("display calibration is not available".into()),
                            provenance,
                        ),
                        features: transient_features,
                    });
                };
                if features.confidence < MIN_CONFIDENCE {
                    return Ok(GazeAnalysis {
                        observation: observation(
                            &self.source_id,
                            timeline_offset_ns,
                            GazeState::LowConfidence,
                            None,
                            None,
                            Some(features.confidence),
                            Some("gaze estimate confidence is below threshold".into()),
                            provenance,
                        ),
                        features: transient_features,
                    });
                }
                match calibration.map(features) {
                    Ok((screen_x, screen_y)) => Ok(GazeAnalysis {
                        observation: observation(
                            &self.source_id,
                            timeline_offset_ns,
                            GazeState::Calibrated,
                            Some(screen_x),
                            Some(screen_y),
                            Some(features.confidence),
                            None,
                            GazeProvenance {
                                configuration_id: Some(calibration.calibration_id.clone()),
                                ..provenance
                            },
                        ),
                        features: transient_features,
                    }),
                    Err(_) => Ok(GazeAnalysis {
                        observation: observation(
                            &self.source_id,
                            timeline_offset_ns,
                            GazeState::Failed,
                            None,
                            None,
                            Some(features.confidence),
                            Some("gaze calibration rejected the estimate".into()),
                            provenance,
                        ),
                        features: transient_features,
                    }),
                }
            }
            Err(GazeBackendError::Unavailable(reason)) => Ok(GazeAnalysis {
                observation: observation(
                    &self.source_id,
                    timeline_offset_ns,
                    GazeState::Unavailable,
                    None,
                    None,
                    None,
                    Some(sanitize_reason(reason)),
                    provenance,
                ),
                features: None,
            }),
            Err(GazeBackendError::Failed(reason)) => Ok(GazeAnalysis {
                observation: observation(
                    &self.source_id,
                    timeline_offset_ns,
                    GazeState::Failed,
                    None,
                    None,
                    None,
                    Some(sanitize_reason(reason)),
                    provenance,
                ),
                features: None,
            }),
        }
    }

    pub fn mark_unavailable(
        &mut self,
        timeline_offset_ns: u64,
        reason: &str,
    ) -> Result<GazeObservation, GazeError> {
        self.validate_timestamp(timeline_offset_ns)?;
        if reason.trim().is_empty() {
            return Err(GazeError::InvalidTimestamp);
        }
        self.last_timestamp_ns = Some(timeline_offset_ns);
        Ok(observation(
            &self.source_id,
            timeline_offset_ns,
            GazeState::Unavailable,
            None,
            None,
            None,
            Some(sanitize_reason(reason.to_owned())),
            GazeProvenance {
                component_id: "proctoring.native.gaze",
                component_version: env!("CARGO_PKG_VERSION").into(),
                runtime_version: None,
                model_id: None,
                model_version: None,
                model_sha256: None,
                configuration_id: None,
            },
        ))
    }

    fn validate_timestamp(&self, timestamp_ns: u64) -> Result<(), GazeError> {
        if timestamp_ns == 0
            || self
                .last_timestamp_ns
                .is_some_and(|last| timestamp_ns <= last)
        {
            Err(GazeError::InvalidTimestamp)
        } else {
            Ok(())
        }
    }
}

fn observation(
    source_id: &str,
    timeline_offset_ns: u64,
    state: GazeState,
    screen_x: Option<f32>,
    screen_y: Option<f32>,
    confidence: Option<f32>,
    reason: Option<String>,
    provenance: GazeProvenance,
) -> GazeObservation {
    let calibration_id = (state == GazeState::Calibrated)
        .then(|| provenance.configuration_id.clone())
        .flatten();
    GazeObservation {
        source_id: source_id.to_owned(),
        timeline_offset_ns,
        state,
        screen_x,
        screen_y,
        confidence,
        calibration_id,
        reason,
        provenance,
    }
}

fn sanitize_reason(reason: String) -> String {
    reason
        .chars()
        .filter(|character| !character.is_control())
        .take(256)
        .collect()
}

#[derive(Clone, Debug)]
pub struct MediaPipeGazeCliBackend {
    helper: PathBuf,
    model: PathBuf,
    provenance: GazeProvenance,
}

#[derive(Clone, Debug)]
pub struct GazeRuntimePins {
    pub helper_version: String,
    pub runtime_version: String,
    pub model_id: String,
    pub model_version: String,
    pub model_sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HelperDescription {
    protocol_version: u32,
    detector: String,
    model_id: String,
    helper_version: String,
    runtime_version: String,
    model_version: String,
    model_sha256: String,
    input_width: u32,
    input_height: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HelperResult {
    version: u32,
    feature_x: f32,
    feature_y: f32,
    confidence: f32,
    qualified: bool,
}

impl MediaPipeGazeCliBackend {
    pub fn discover_from_env() -> Result<Self, String> {
        let helper = std::env::var_os("PROCTORING_GAZE_HELPER_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("beloai-gaze"));
        let model = std::env::var_os("PROCTORING_GAZE_MODEL_PATH")
            .map(PathBuf::from)
            .ok_or_else(|| "PROCTORING_GAZE_MODEL_PATH is not configured".to_owned())?;
        let expected_sha256 = std::env::var("PROCTORING_GAZE_MODEL_SHA256")
            .map_err(|_| "PROCTORING_GAZE_MODEL_SHA256 is not configured".to_owned())?;
        let helper_version = std::env::var("PROCTORING_GAZE_HELPER_VERSION")
            .map_err(|_| "PROCTORING_GAZE_HELPER_VERSION is not configured".to_owned())?;
        let runtime_version = std::env::var("PROCTORING_GAZE_RUNTIME_VERSION")
            .map_err(|_| "PROCTORING_GAZE_RUNTIME_VERSION is not configured".to_owned())?;
        let model_version = std::env::var("PROCTORING_GAZE_MODEL_VERSION")
            .map_err(|_| "PROCTORING_GAZE_MODEL_VERSION is not configured".to_owned())?;
        let model_id = std::env::var("PROCTORING_GAZE_MODEL_ID")
            .unwrap_or_else(|_| DEFAULT_MODEL_ID.to_owned());
        Self::discover(
            helper,
            model,
            GazeRuntimePins {
                helper_version,
                runtime_version,
                model_id,
                model_version,
                model_sha256: expected_sha256,
            },
        )
    }

    pub fn discover(
        helper: PathBuf,
        model: PathBuf,
        pins: GazeRuntimePins,
    ) -> Result<Self, String> {
        if !valid_pin(&pins.helper_version, 64)
            || !valid_pin(&pins.runtime_version, 64)
            || !valid_pin(&pins.model_id, 128)
            || !valid_pin(&pins.model_version, 64)
        {
            return Err("gaze helper, runtime, or model version pin is invalid".into());
        }
        if pins.model_sha256.len() != 64
            || !pins
                .model_sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
        {
            return Err("gaze model SHA-256 configuration is invalid".into());
        }
        let metadata = std::fs::symlink_metadata(&model)
            .map_err(|_| "configured gaze model is unavailable".to_owned())?;
        if metadata.file_type().is_symlink() {
            return Err("configured gaze model may not be a symbolic link".into());
        }
        if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_MODEL_BYTES {
            return Err("configured gaze model exceeds its bounded size".into());
        }
        let digest = sha256_file(&model, metadata.len())?;
        if digest != pins.model_sha256.to_ascii_lowercase() {
            return Err("configured gaze model digest does not match".into());
        }
        let description = describe_helper(&helper)?;
        if description.protocol_version != 1
            || description.detector != "gaze_features"
            || description.model_id != pins.model_id
            || description.helper_version != pins.helper_version
            || description.runtime_version != pins.runtime_version
            || description.model_version != pins.model_version
            || description.model_sha256.to_ascii_lowercase() != digest
            || description.input_width != FRAME_WIDTH
            || description.input_height != FRAME_HEIGHT
        {
            return Err("configured gaze helper is incompatible".into());
        }
        Ok(Self {
            helper,
            model,
            provenance: GazeProvenance {
                component_id: "proctoring.native.gaze.mediapipe-helper",
                component_version: pins.helper_version,
                runtime_version: Some(pins.runtime_version),
                model_id: Some(pins.model_id),
                model_version: Some(pins.model_version),
                model_sha256: Some(digest),
                configuration_id: Some("affine-calibration-2d-v1".into()),
            },
        })
    }
}

impl GazeBackend for MediaPipeGazeCliBackend {
    fn provenance(&self) -> GazeProvenance {
        self.provenance.clone()
    }

    fn estimate(&self, bgr_320x320: &[u8]) -> Result<GazeFeatures, GazeBackendError> {
        if bgr_320x320.len() != FRAME_BYTES {
            return Err(GazeBackendError::Failed("invalid BGR frame size".into()));
        }
        let _slot = match GAZE_PROCESS_SLOT.try_lock() {
            Ok(slot) => slot,
            Err(TryLockError::WouldBlock | TryLockError::Poisoned(_)) => {
                return Err(GazeBackendError::Unavailable(
                    "gaze detector capacity is busy".into(),
                ));
            }
        };
        let mut command = Command::new(&self.helper);
        command
            .arg(&self.model)
            .arg("-")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output =
            run_helper(&mut command, Some(bgr_320x320), HELPER_DEADLINE).map_err(|error| {
                match error {
                    HelperError::Unavailable(reason) => GazeBackendError::Unavailable(reason),
                    HelperError::Failed(reason) => GazeBackendError::Failed(reason),
                }
            })?;
        if !output.status.success() {
            return Err(GazeBackendError::Unavailable(
                "gaze helper inference failed".into(),
            ));
        }
        let result: HelperResult = serde_json::from_slice(&output.stdout)
            .map_err(|_| GazeBackendError::Failed("gaze helper output is malformed".into()))?;
        if result.version != 1 || result.qualified {
            return Err(GazeBackendError::Failed(
                "gaze helper output is incompatible".into(),
            ));
        }
        GazeFeatures {
            x: result.feature_x,
            y: result.feature_y,
            confidence: result.confidence,
        }
        .validate()
        .map_err(|_| GazeBackendError::Failed("gaze helper output is out of bounds".into()))
    }
}

#[derive(Debug)]
struct HelperOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
}

#[derive(Debug)]
enum HelperError {
    Unavailable(String),
    Failed(String),
}

fn sha256_file(path: &Path, expected_size: u64) -> Result<String, String> {
    let mut file =
        File::open(path).map_err(|_| "configured gaze model is unavailable".to_owned())?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|_| "could not hash gaze model".to_owned())?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if total > MAX_MODEL_BYTES || total > expected_size {
            return Err("configured gaze model exceeds its bounded size".into());
        }
        hasher.update(&buffer[..read]);
    }
    if total != expected_size {
        return Err("configured gaze model changed while hashing".into());
    }
    Ok(hex_digest(hasher.finalize()))
}

fn describe_helper(helper: &Path) -> Result<HelperDescription, String> {
    let mut command = Command::new(helper);
    command
        .arg("--describe")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = run_helper(&mut command, None, DISCOVERY_DEADLINE)
        .map_err(|_| "configured gaze helper is unavailable".to_owned())?;
    if !output.status.success() {
        return Err("configured gaze helper is unavailable".into());
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|_| "configured gaze helper description is invalid".to_owned())
}

fn run_helper(
    command: &mut Command,
    input: Option<&[u8]>,
    timeout: Duration,
) -> Result<HelperOutput, HelperError> {
    let mut child = command
        .spawn()
        .map_err(|_| HelperError::Unavailable("gaze helper could not be started".into()))?;
    let stdin = child.stdin.take();
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| HelperError::Failed("gaze helper stdout is unavailable".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| HelperError::Failed("gaze helper stderr is unavailable".into()))?;
    let input = input.map(<[u8]>::to_vec);
    let writer = thread::spawn(move || -> io::Result<()> {
        if let (Some(mut stdin), Some(input)) = (stdin, input) {
            stdin.write_all(&input)?;
        }
        Ok(())
    });
    let reader = thread::spawn(move || read_limited(stdout, MAX_HELPER_OUTPUT));
    let error_reader = thread::spawn(move || read_limited(stderr, MAX_HELPER_OUTPUT));
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < timeout => thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                join_pipe_workers(writer, reader, error_reader);
                return Err(HelperError::Unavailable(
                    "gaze helper exceeded its time limit".into(),
                ));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                join_pipe_workers(writer, reader, error_reader);
                return Err(HelperError::Unavailable(
                    "gaze helper process failed".into(),
                ));
            }
        }
    };
    let writer_result = writer.join();
    let stdout_result = reader.join();
    let stderr_result = error_reader.join();
    if !matches!(writer_result, Ok(Ok(()))) {
        return Err(HelperError::Failed(
            "gaze helper could not consume the complete input".into(),
        ));
    }
    let stdout = stdout_result
        .map_err(|_| HelperError::Failed("gaze helper output worker stopped".into()))?
        .map_err(|_| HelperError::Failed("gaze helper output exceeded its bound".into()))?;
    let _stderr = stderr_result
        .map_err(|_| HelperError::Failed("gaze helper error worker stopped".into()))?
        .map_err(|_| HelperError::Failed("gaze helper error output exceeded its bound".into()))?;
    Ok(HelperOutput { status, stdout })
}

fn join_pipe_workers(
    writer: thread::JoinHandle<io::Result<()>>,
    reader: thread::JoinHandle<io::Result<Vec<u8>>>,
    error_reader: thread::JoinHandle<io::Result<Vec<u8>>>,
) {
    let _ = writer.join();
    let _ = reader.join();
    let _ = error_reader.join();
}

fn read_limited(mut reader: impl Read, max_bytes: usize) -> io::Result<Vec<u8>> {
    let mut output = Vec::with_capacity(max_bytes.min(4096));
    let mut buffer = [0u8; 2048];
    loop {
        let remaining = max_bytes.saturating_add(1).saturating_sub(output.len());
        if remaining == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "output limit exceeded",
            ));
        }
        let read_size = remaining.min(buffer.len());
        let read = reader.read(&mut buffer[..read_size])?;
        if read == 0 {
            break;
        }
        output.extend_from_slice(&buffer[..read]);
        if output.len() > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "output limit exceeded",
            ));
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeBackend(Result<GazeFeatures, GazeBackendError>);

    impl GazeBackend for FakeBackend {
        fn provenance(&self) -> GazeProvenance {
            GazeProvenance {
                component_id: "test.gaze",
                component_version: "test".into(),
                runtime_version: Some("test-runtime".into()),
                model_id: Some("synthetic".into()),
                model_version: Some("1".into()),
                model_sha256: Some("a".repeat(64)),
                configuration_id: Some("test".into()),
            }
        }

        fn estimate(&self, frame: &[u8]) -> Result<GazeFeatures, GazeBackendError> {
            assert_eq!(frame.len(), FRAME_BYTES);
            self.0.clone()
        }
    }

    fn calibration_samples() -> Vec<CalibrationSample> {
        let mut samples = Vec::new();
        for (fx, fy) in [
            (-0.9, -0.8),
            (-0.1, -0.9),
            (0.8, -0.7),
            (-0.8, 0.0),
            (0.0, 0.1),
            (0.9, 0.0),
            (-0.9, 0.8),
            (0.1, 0.9),
            (0.8, 0.8),
        ] {
            samples.push(CalibrationSample {
                features: GazeFeatures {
                    x: fx,
                    y: fy,
                    confidence: 0.9,
                },
                target_x: ((fx + 1.0) / 2.0).clamp(0.0, 1.0),
                target_y: ((fy + 1.0) / 2.0).clamp(0.0, 1.0),
            });
        }
        samples
    }

    #[test]
    fn affine_calibration_maps_features_to_screen_and_is_stable() {
        let samples = calibration_samples();
        let calibration = GazeCalibration::fit(&samples).unwrap();
        assert_eq!(calibration.sample_count(), 9);
        let mapped = calibration
            .map(GazeFeatures {
                x: 0.0,
                y: 0.0,
                confidence: 0.9,
            })
            .unwrap();
        assert!((mapped.0 - 0.5).abs() < 0.03);
        assert!((mapped.1 - 0.5).abs() < 0.03);
        assert_eq!(
            calibration.calibration_id(),
            GazeCalibration::fit(&samples).unwrap().calibration_id()
        );
    }

    #[test]
    fn guided_calibration_requires_three_confident_samples_at_each_target() {
        let mut collector = GazeCalibrationCollector::default();
        assert_eq!(
            collector.progress().next_target,
            Some(CalibrationTarget::TopLeft)
        );
        assert_eq!(collector.progress().completed_targets, 0);

        assert_eq!(
            collector.record(
                CalibrationTarget::TopLeft,
                GazeFeatures {
                    x: -0.9,
                    y: -0.9,
                    confidence: 0.2,
                }
            ),
            Err(GazeError::LowConfidenceCalibrationSample)
        );
        assert_eq!(collector.progress().samples_per_target[0], 0);

        let mut target_features = Vec::new();
        for target in CalibrationTarget::ALL {
            let (target_x, target_y) = target.normalized_position();
            let features = GazeFeatures {
                x: (target_x - 0.5) * 2.0,
                y: (target_y - 0.5) * 2.0,
                confidence: 0.9,
            };
            target_features.push(features);
            for sample_index in 0..CALIBRATION_TARGET_SAMPLES {
                let completed = collector.record(target, features).unwrap();
                assert_eq!(completed, sample_index + 1 == CALIBRATION_TARGET_SAMPLES);
            }
        }
        assert_eq!(collector.progress().completed_targets, 9);
        assert_eq!(collector.progress().next_target, None);

        let calibration = collector.finish().unwrap();
        assert_eq!(calibration.sample_count(), 9);
        let mapped = calibration
            .map(GazeFeatures {
                x: 0.0,
                y: 0.0,
                confidence: 0.9,
            })
            .unwrap();
        assert!((mapped.0 - 0.5).abs() < 0.03);
        assert!((mapped.1 - 0.5).abs() < 0.03);
    }

    #[test]
    fn guided_calibration_rejects_out_of_order_targets_and_incomplete_finish() {
        let mut collector = GazeCalibrationCollector::default();
        let features = GazeFeatures {
            x: -0.9,
            y: -0.9,
            confidence: 0.9,
        };
        assert_eq!(
            collector.record(CalibrationTarget::Center, features),
            Err(GazeError::InvalidCalibration)
        );
        assert_eq!(
            collector.finish().unwrap_err(),
            GazeError::InvalidCalibration
        );
    }

    #[test]
    fn rejects_degenerate_calibration_and_bad_feature_values() {
        let mut samples = calibration_samples();
        samples.truncate(5);
        assert_eq!(
            GazeCalibration::fit(&samples).unwrap_err(),
            GazeError::InvalidCalibration
        );
        let same_target: Vec<_> = calibration_samples()
            .into_iter()
            .map(|mut sample| {
                sample.target_x = 0.5;
                sample.target_y = 0.5;
                sample
            })
            .collect();
        assert_eq!(
            GazeCalibration::fit(&same_target).unwrap_err(),
            GazeError::InvalidCalibration
        );
        let horizontal_targets: Vec<_> = calibration_samples()
            .into_iter()
            .enumerate()
            .map(|(index, mut sample)| {
                sample.target_x = index as f32 / 8.0;
                sample.target_y = 0.5;
                sample
            })
            .collect();
        assert_eq!(
            GazeCalibration::fit(&horizontal_targets).unwrap_err(),
            GazeError::InvalidCalibration
        );
        let diagonal_targets: Vec<_> = calibration_samples()
            .into_iter()
            .enumerate()
            .map(|(index, mut sample)| {
                sample.target_x = index as f32 / 8.0;
                sample.target_y = index as f32 / 8.0;
                sample
            })
            .collect();
        assert_eq!(
            GazeCalibration::fit(&diagonal_targets).unwrap_err(),
            GazeError::InvalidCalibration
        );
        let mut low_confidence = calibration_samples();
        low_confidence[0].features.confidence = 0.2;
        assert_eq!(
            GazeCalibration::fit(&low_confidence).unwrap_err(),
            GazeError::InvalidCalibration
        );
        assert_eq!(
            GazeFeatures {
                x: f32::NAN,
                y: 0.0,
                confidence: 1.0
            }
            .validate(),
            Err(GazeError::InvalidFeatures)
        );
    }

    #[test]
    fn reports_uncalibrated_low_confidence_and_unavailable_states() {
        let frame = vec![0; FRAME_BYTES];
        let backend = FakeBackend(Ok(GazeFeatures {
            x: 0.1,
            y: -0.1,
            confidence: 0.9,
        }));
        let mut analyzer = GazeAnalyzer::new("camera:primary").unwrap();
        let uncalibrated = analyzer.analyze(1, &frame, &backend, None).unwrap();
        assert_eq!(uncalibrated.state, GazeState::Uncalibrated);
        assert!(uncalibrated.screen_x.is_none());

        let low_backend = FakeBackend(Ok(GazeFeatures {
            x: 0.1,
            y: -0.1,
            confidence: 0.2,
        }));
        let calibration = GazeCalibration::fit(&calibration_samples()).unwrap();
        let low = analyzer
            .analyze(2, &frame, &low_backend, Some(&calibration))
            .unwrap();
        assert_eq!(low.state, GazeState::LowConfidence);
        assert!(low.calibration_id.is_none());

        let unavailable = FakeBackend(Err(GazeBackendError::Unavailable("model missing".into())));
        let event = analyzer
            .analyze(3, &frame, &unavailable, Some(&calibration))
            .unwrap();
        assert_eq!(event.state, GazeState::Unavailable);
        assert!(event.reason.unwrap().contains("model missing"));
    }

    #[test]
    fn restores_only_valid_coefficient_calibration_and_exposes_features_ephemerally() {
        let calibration = GazeCalibration::fit(&calibration_samples()).unwrap();
        let serialized = serde_json::to_string(&calibration).unwrap();
        assert!(!serialized.contains("feature"));
        let restored: GazeCalibration = serde_json::from_str(&serialized).unwrap();
        restored.validate().unwrap();
        assert_eq!(restored.calibration_id(), calibration.calibration_id());

        let mut forged =
            serde_json::from_value::<serde_json::Value>(serde_json::to_value(&restored).unwrap())
                .unwrap();
        forged["xCoefficients"][0] = serde_json::json!(11.0);
        let restored: GazeCalibration = serde_json::from_value(forged).unwrap();
        assert_eq!(restored.validate(), Err(GazeError::InvalidCalibration));

        let backend = FakeBackend(Ok(GazeFeatures {
            x: 0.1,
            y: -0.1,
            confidence: 0.9,
        }));
        let mut analyzer = GazeAnalyzer::new("camera:primary").unwrap();
        let analysis = analyzer
            .analyze_with_features(1, &vec![0; FRAME_BYTES], &backend, None)
            .unwrap();
        assert_eq!(analysis.observation.state, GazeState::Uncalibrated);
        assert!(analysis.observation.screen_x.is_none());
        assert_eq!(
            analysis.features,
            Some(GazeFeatures {
                x: 0.1,
                y: -0.1,
                confidence: 0.9
            })
        );
    }

    #[cfg(unix)]
    fn helper_script(
        helper_version: &str,
        runtime_version: &str,
        model_id: &str,
        model_version: &str,
        model_sha256: &str,
    ) -> String {
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"--describe\" ]; then echo '{{\"protocol_version\":1,\"detector\":\"gaze_features\",\"model_id\":\"{model_id}\",\"helper_version\":\"{helper_version}\",\"runtime_version\":\"{runtime_version}\",\"model_version\":\"{model_version}\",\"model_sha256\":\"{model_sha256}\",\"input_width\":320,\"input_height\":320}}'; exit 0; fi\n[ \"$(wc -c)\" -eq 307200 ] || exit 3\necho '{{\"version\":1,\"feature_x\":0.25,\"feature_y\":-0.1,\"confidence\":0.8,\"qualified\":false}}'\n"
        )
    }

    #[cfg(unix)]
    #[test]
    fn helper_protocol_attests_exact_helper_runtime_and_model_pins() {
        use std::os::unix::fs::PermissionsExt;
        let directory =
            std::env::temp_dir().join(format!("gaze-helper-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let helper = directory.join("beloai-gaze");
        let model = directory.join("model.task");
        std::fs::write(&model, b"synthetic-model").unwrap();
        let digest = hex_digest(Sha256::digest(b"synthetic-model"));
        let pins = GazeRuntimePins {
            helper_version: "1.2.3".into(),
            runtime_version: "0.10.32".into(),
            model_id: DEFAULT_MODEL_ID.into(),
            model_version: "1.0.0".into(),
            model_sha256: digest.clone(),
        };
        let write_helper = |helper_version: &str,
                            runtime_version: &str,
                            model_id: &str,
                            model_version: &str,
                            model_sha256: &str| {
            std::fs::write(
                &helper,
                helper_script(
                    helper_version,
                    runtime_version,
                    model_id,
                    model_version,
                    model_sha256,
                ),
            )
            .unwrap();
            std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        write_helper("1.2.3", "0.10.32", DEFAULT_MODEL_ID, "1.0.0", &digest);
        let backend =
            MediaPipeGazeCliBackend::discover(helper.clone(), model.clone(), pins.clone()).unwrap();
        let features = backend.estimate(&vec![0; FRAME_BYTES]).unwrap();
        assert_eq!(features.x, 0.25);
        assert_eq!(features.y, -0.1);

        let bad_digest = "b".repeat(64);
        let mismatches = [
            (
                "9.9.9",
                "0.10.32",
                DEFAULT_MODEL_ID,
                "1.0.0",
                digest.as_str(),
            ),
            ("1.2.3", "9.9.9", DEFAULT_MODEL_ID, "1.0.0", digest.as_str()),
            (
                "1.2.3",
                "0.10.32",
                DEFAULT_MODEL_ID,
                "9.9.9",
                digest.as_str(),
            ),
            (
                "1.2.3",
                "0.10.32",
                "another-model",
                "1.0.0",
                digest.as_str(),
            ),
            (
                "1.2.3",
                "0.10.32",
                DEFAULT_MODEL_ID,
                "1.0.0",
                bad_digest.as_str(),
            ),
        ];
        for (helper_version, runtime_version, model_id, model_version, model_sha256) in mismatches {
            write_helper(
                helper_version,
                runtime_version,
                model_id,
                model_version,
                model_sha256,
            );
            assert!(
                MediaPipeGazeCliBackend::discover(helper.clone(), model.clone(), pins.clone())
                    .is_err()
            );
        }
        let _ = std::fs::remove_dir_all(directory);
    }

    #[cfg(unix)]
    #[test]
    fn model_symlinks_are_rejected_before_helper_discovery() {
        use std::os::unix::fs::symlink;
        let directory =
            std::env::temp_dir().join(format!("gaze-symlink-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let target = directory.join("real.task");
        let link = directory.join("model.task");
        std::fs::write(&target, b"synthetic-model").unwrap();
        symlink(&target, &link).unwrap();
        let error = MediaPipeGazeCliBackend::discover(
            directory.join("missing-helper"),
            link,
            GazeRuntimePins {
                helper_version: "1.2.3".into(),
                runtime_version: "0.10.32".into(),
                model_id: DEFAULT_MODEL_ID.into(),
                model_version: "1.0.0".into(),
                model_sha256: "a".repeat(64),
            },
        )
        .unwrap_err();
        assert!(error.contains("symbolic link"));
        let _ = std::fs::remove_dir_all(directory);
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_child_and_joins_all_pipe_workers() {
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg("while :; do :; done")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let started = Instant::now();
        let error = run_helper(
            &mut command,
            Some(&vec![0; FRAME_BYTES]),
            Duration::from_millis(50),
        )
        .unwrap_err();
        assert!(matches!(error, HelperError::Unavailable(_)));
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
