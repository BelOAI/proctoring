//! Bounded gaze-analysis API and per-recording display calibration.
//!
//! The native backend loads an approved landmark adapter and model supplied by the host.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const FRAME_WIDTH: u32 = 320;
const FRAME_HEIGHT: u32 = 320;
const FRAME_BYTES: usize = FRAME_WIDTH as usize * FRAME_HEIGHT as usize * 3;
const MAX_CALIBRATION_SAMPLES: usize = 25;
const MIN_CALIBRATION_SAMPLES: usize = 6;
const MIN_CONFIDENCE: f32 = 0.35;
const CALIBRATION_TARGET_SAMPLES: usize = 3;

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

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GazeBackendAvailability {
    pub available: bool,
    pub reason: Option<String>,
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

/// MediaPipe gaze using a provisioned native landmark adapter.
#[derive(Clone, Debug, Default)]
pub struct MediaPipeGazeBackend;

impl MediaPipeGazeBackend {
    pub fn availability() -> GazeBackendAvailability {
        let reason = Self::require_available().err();
        GazeBackendAvailability {
            available: reason.is_none(),
            reason,
        }
    }

    pub fn require_available() -> Result<(), String> {
        crate::gaze_native::configured().map(|_| ())
    }

    pub fn discover_from_env() -> Result<Self, String> {
        Self::require_available()?;
        Ok(Self)
    }
}

impl GazeBackend for MediaPipeGazeBackend {
    fn provenance(&self) -> GazeProvenance {
        if let Ok(backend) = crate::gaze_native::configured() {
            return backend.provenance();
        }
        GazeProvenance {
            component_id: "proctoring.native.gaze.mediapipe",
            component_version: env!("CARGO_PKG_VERSION").into(),
            runtime_version: None,
            model_id: None,
            model_version: None,
            model_sha256: None,
            configuration_id: None,
        }
    }

    fn estimate(&self, bgr_320x320: &[u8]) -> Result<GazeFeatures, GazeBackendError> {
        let backend = crate::gaze_native::configured().map_err(GazeBackendError::Unavailable)?;
        if bgr_320x320.len() != FRAME_BYTES {
            return Err(GazeBackendError::Failed(
                "invalid native gaze BGR frame size".into(),
            ));
        }
        backend.estimate(bgr_320x320)
    }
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

    #[test]
    fn mediapipe_backend_is_explicitly_unavailable_without_approved_inputs() {
        let availability = MediaPipeGazeBackend::availability();
        assert!(!availability.available);
        assert!(availability.reason.is_some());
        let serialized = serde_json::to_value(&availability).unwrap();
        assert_eq!(serialized["available"], false);
        assert!(serialized["reason"].as_str().is_some());
        assert!(MediaPipeGazeBackend::require_available().is_err());
        let reason = MediaPipeGazeBackend::discover_from_env().unwrap_err();
        assert!(reason.contains("approved MediaPipe native binding"));
        let backend = MediaPipeGazeBackend;
        assert!(matches!(
            backend.estimate(&vec![0; FRAME_BYTES]),
            Err(GazeBackendError::Unavailable(_))
        ));
        let provenance = backend.provenance();
        assert!(provenance.runtime_version.is_none());
        assert!(provenance.model_id.is_none());
        assert!(provenance.model_sha256.is_none());
    }

    #[test]
    #[ignore = "requires the synthetic C adapter and intentionally invalid model files"]
    fn native_gaze_rejects_bad_models_without_features() {
        let expected = match std::env::var("PROCTORING_FIXTURE_CASE").unwrap().as_str() {
            "disabled" => "approved MediaPipe native binding needs PROCTORING_GAZE_MODEL_PATH",
            "missing" => "PROCTORING_GAZE_MODEL_PATH is unavailable",
            "corrupt" => "PROCTORING_GAZE_MODEL_PATH does not match its SHA-256 pin",
            "incompatible" => "approved MediaPipe gaze model could not initialize",
            _ => panic!("unknown fixture"),
        };
        let backend = MediaPipeGazeBackend;
        assert_eq!(
            MediaPipeGazeBackend::discover_from_env().unwrap_err(),
            expected
        );
        assert!(matches!(
            backend.estimate(&vec![0; FRAME_BYTES]),
            Err(GazeBackendError::Unavailable(_))
        ));
        assert!(backend.provenance().model_sha256.is_none());
    }

    #[test]
    #[ignore = "requires the compiled synthetic C landmark adapter and pinned fixture bytes"]
    fn native_gaze_adapter_delivers_transient_features() {
        let backend = MediaPipeGazeBackend::discover_from_env().unwrap();
        let mut analyzer = GazeAnalyzer::new("camera").unwrap();
        let mut frame = vec![0; FRAME_BYTES];
        let observation = analyzer
            .analyze_with_features(1, &frame, &backend, None)
            .unwrap();
        assert_eq!(observation.observation.state, GazeState::Uncalibrated);
        assert_eq!(observation.features.unwrap().confidence, 0.75);
        assert!(observation.observation.provenance.model_sha256.is_some());
        frame[0] = 1;
        let no_face = analyzer
            .analyze_with_features(2, &frame, &backend, None)
            .unwrap();
        assert_eq!(no_face.observation.state, GazeState::Unavailable);
        assert_eq!(no_face.features, None);
    }
}
