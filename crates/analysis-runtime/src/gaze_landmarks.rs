//! Model-free extraction of normalized camera-relative eye features from
//! refined MediaPipe FaceLandmarker landmarks.
//!
//! This module does not infer gaze direction or make a backend available. It
//! requires the refined 478-point result, which includes the iris landmarks.
//! Indexes below follow Google's FaceLandmarker connection graph and refined
//! landmark mapping, rather than a guessed face-mesh layout:
//! Index source: <https://github.com/google-ai-edge/mediapipe/blob/master/mediapipe/tasks/web/vision/face_landmarker/face_landmarks_connections.ts>
//! The 478-point refined output contract is defined in
//! <https://github.com/google-ai-edge/mediapipe/blob/master/mediapipe/modules/face_landmark/tensors_to_face_landmarks_with_attention.pbtxt>.

use crate::gaze::GazeFeatures;

/// Refined FaceLandmarker output size. The non-refined 468-point result has no
/// iris landmarks and cannot be processed by this extractor.
pub const REFINED_FACE_LANDMARK_COUNT: usize = 478;

/// Coordinates from a MediaPipe `NormalizedLandmark`, plus optional landmark
/// quality values when the caller's binding exposes them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NormalizedFaceLandmark {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub visibility: Option<f32>,
    pub presence: Option<f32>,
}

impl NormalizedFaceLandmark {
    /// Construct from normalized position when the MediaPipe binding does not
    /// expose optional visibility or presence scores.
    pub const fn new(x: f32, y: f32, z: f32) -> Self {
        Self {
            x,
            y,
            z,
            visibility: None,
            presence: None,
        }
    }
}

#[derive(Clone, Copy)]
struct EyeGeometry {
    contour: &'static [usize],
    iris_ring: &'static [usize],
}

// These are the two eye contours exported by Google's official FaceLandmarker
// connection graph. The iris groups are its corresponding four-point circles;
// their centroid avoids relying on an undocumented or inferred center index.
const EYES: [EyeGeometry; 2] = [
    EyeGeometry {
        contour: &[
            263, 249, 390, 373, 374, 380, 381, 382, 362, 466, 388, 387, 386, 385, 384, 398,
        ],
        iris_ring: &[474, 475, 476, 477],
    },
    EyeGeometry {
        contour: &[
            33, 7, 163, 144, 145, 153, 154, 155, 133, 246, 161, 160, 159, 158, 157, 173,
        ],
        iris_ring: &[469, 470, 471, 472],
    },
];

const MIN_EYE_WIDTH: f32 = 0.005;
const MIN_EYE_HEIGHT: f32 = 0.001;
const MIN_LANDMARK_SCORE: f32 = 0.35;

/// Per-eye landmark quality, derived only from supplied MediaPipe scores.
///
/// `landmark_quality` is the minimum of visibility and presence values on the
/// eye contour and iris ring, and is `None` if any of those landmarks has no
/// score. Geometric usability is reported separately by extraction success;
/// it is never converted into a confidence score.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EyeFeatureQuality {
    pub landmark_quality: Option<f32>,
}

/// Whole-face landmark quality is available only if each of the 478 source
/// landmarks has at least one supplied visibility or presence value. It does
/// not imply that head pose or face orientation has been corrected.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FaceFeatureQuality {
    pub landmark_quality: Option<f32>,
}

/// Normalized, camera-relative eye features.
///
/// Each eye maps the iris centroid to its axis-aligned contour bounds:
/// `x = 2 * (iris_x - min_x) / (max_x - min_x) - 1`, likewise for `y`.
/// The two per-eye values are averaged. These values are inputs to the
/// existing user/display calibration; they are not screen coordinates or a
/// standalone physical gaze estimate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CameraRelativeEyeFeatures {
    pub x: f32,
    pub y: f32,
    /// Minimum measured eye/iris landmark score per eye, if fully supplied.
    pub eyes: [EyeFeatureQuality; 2],
    /// Minimum measured score over the entire 478-point face, if fully supplied.
    pub face: FaceFeatureQuality,
    /// Minimum of both eye scores, retained as a convenient aggregate.
    /// `None` when either eye score is incomplete.
    pub landmark_quality: Option<f32>,
}

impl CameraRelativeEyeFeatures {
    /// Convert to the existing calibration input using an explicit, validated
    /// score supplied by the caller. The caller must provide a measured score;
    /// normalized eye geometry alone is not confidence.
    pub fn into_gaze_features(self, confidence: f32) -> Result<GazeFeatures, GazeLandmarkError> {
        if !self.x.is_finite()
            || !self.y.is_finite()
            || !(-1.0..=1.0).contains(&self.x)
            || !(-1.0..=1.0).contains(&self.y)
        {
            return Err(GazeLandmarkError::InvalidNormalizedFeatures);
        }
        if !confidence.is_finite() || !(0.0..=1.0).contains(&confidence) {
            return Err(GazeLandmarkError::InvalidConfidenceScore);
        }
        Ok(GazeFeatures {
            x: self.x,
            y: self.y,
            confidence,
        })
    }
}

/// Extract eye-relative iris coordinates in `[-1, 1]`.
///
/// Each eye's iris-ring centroid is normalized against that eye's documented
/// contour bounds; the two eye estimates are averaged. No confidence is
/// inferred when the source landmarks lack quality scores. This helper makes
/// no screen-coordinate claim and is not a gaze backend.
pub fn extract_eye_features(
    landmarks: &[NormalizedFaceLandmark],
) -> Result<CameraRelativeEyeFeatures, GazeLandmarkError> {
    if landmarks.len() != REFINED_FACE_LANDMARK_COUNT {
        return Err(GazeLandmarkError::InvalidLandmarkCount);
    }

    let mut eye_features = [(0.0_f32, 0.0_f32); 2];
    let mut eye_quality = [None; 2];
    let mut eye_has_low_score = false;
    let mut face_min_score = 1.0_f32;
    let mut face_all_scored = true;

    // Face-level quality is explicitly measured across all source landmarks.
    // It remains unknown unless every landmark carries a measured score.
    for landmark in landmarks {
        let score = landmark_score(*landmark)?;
        match score {
            Some(score) => face_min_score = face_min_score.min(score),
            None => face_all_scored = false,
        }
    }

    for (eye_index, eye) in EYES.iter().enumerate() {
        let mut min_x = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;

        let mut eye_min_score = 1.0_f32;
        let mut eye_all_scored = true;
        for &index in eye.contour.iter().chain(eye.iris_ring) {
            let landmark = landmarks[index];
            validate_landmark(landmark)?;
            if let Some(score) = landmark_score(landmark)? {
                eye_min_score = eye_min_score.min(score);
                eye_has_low_score |= score < MIN_LANDMARK_SCORE;
            } else {
                eye_all_scored = false;
            }
        }

        for &index in eye.contour {
            let landmark = landmarks[index];
            min_x = min_x.min(landmark.x);
            max_x = max_x.max(landmark.x);
            min_y = min_y.min(landmark.y);
            max_y = max_y.max(landmark.y);
        }

        let width = max_x - min_x;
        let height = max_y - min_y;
        if width < MIN_EYE_WIDTH || height < MIN_EYE_HEIGHT {
            return Err(GazeLandmarkError::OccludedOrUnusableEye);
        }

        let iris_count = eye.iris_ring.len() as f32;
        let iris_x = eye.iris_ring.iter().map(|&i| landmarks[i].x).sum::<f32>() / iris_count;
        let iris_y = eye.iris_ring.iter().map(|&i| landmarks[i].y).sum::<f32>() / iris_count;
        let relative_x = (iris_x - min_x) / width;
        let relative_y = (iris_y - min_y) / height;

        // Reject displaced or occluded iris geometry. Clamping here would
        // fabricate an edge-looking feature from an invalid landmark result.
        if !(0.0..=1.0).contains(&relative_x) || !(0.0..=1.0).contains(&relative_y) {
            return Err(GazeLandmarkError::OccludedOrUnusableEye);
        }
        eye_features[eye_index] = (relative_x.mul_add(2.0, -1.0), relative_y.mul_add(2.0, -1.0));
        eye_quality[eye_index] = eye_all_scored.then_some(eye_min_score);
    }

    if eye_has_low_score {
        return Err(GazeLandmarkError::OccludedOrUnusableEye);
    }

    let features = CameraRelativeEyeFeatures {
        x: (eye_features[0].0 + eye_features[1].0) * 0.5,
        y: (eye_features[0].1 + eye_features[1].1) * 0.5,
        eyes: eye_quality.map(|landmark_quality| EyeFeatureQuality { landmark_quality }),
        face: FaceFeatureQuality {
            landmark_quality: face_all_scored.then_some(face_min_score),
        },
        landmark_quality: eye_quality[0].zip(eye_quality[1]).map(|(a, b)| a.min(b)),
    };
    if !(-1.0..=1.0).contains(&features.x) || !(-1.0..=1.0).contains(&features.y) {
        return Err(GazeLandmarkError::OccludedOrUnusableEye);
    }
    Ok(features)
}

fn landmark_score(landmark: NormalizedFaceLandmark) -> Result<Option<f32>, GazeLandmarkError> {
    let score = [landmark.visibility, landmark.presence]
        .into_iter()
        .flatten()
        .reduce(f32::min);
    if score.is_some_and(|score| !score.is_finite() || !(0.0..=1.0).contains(&score)) {
        return Err(GazeLandmarkError::InvalidLandmarkScore);
    }
    Ok(score)
}

fn validate_landmark(landmark: NormalizedFaceLandmark) -> Result<(), GazeLandmarkError> {
    if !landmark.x.is_finite() || !landmark.y.is_finite() || !landmark.z.is_finite() {
        return Err(GazeLandmarkError::NonFiniteLandmark);
    }
    if !(0.0..=1.0).contains(&landmark.x) || !(0.0..=1.0).contains(&landmark.y) {
        return Err(GazeLandmarkError::OutOfRangeLandmark);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GazeLandmarkError {
    InvalidLandmarkCount,
    NonFiniteLandmark,
    OutOfRangeLandmark,
    InvalidLandmarkScore,
    InvalidConfidenceScore,
    InvalidNormalizedFeatures,
    OccludedOrUnusableEye,
}

impl std::fmt::Display for GazeLandmarkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidLandmarkCount => {
                "refined FaceLandmarker result must contain 478 landmarks"
            }
            Self::NonFiniteLandmark => "eye or iris landmark contains a non-finite coordinate",
            Self::OutOfRangeLandmark => "normalized eye or iris coordinate is outside [0, 1]",
            Self::InvalidLandmarkScore => "eye or iris landmark quality score is outside [0, 1]",
            Self::InvalidConfidenceScore => "caller-supplied gaze confidence is outside [0, 1]",
            Self::InvalidNormalizedFeatures => "camera-relative eye features are outside [-1, 1]",
            Self::OccludedOrUnusableEye => {
                "eye or iris landmarks are occluded or geometrically unusable"
            }
        })
    }
}

impl std::error::Error for GazeLandmarkError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> Vec<NormalizedFaceLandmark> {
        let mut landmarks =
            vec![NormalizedFaceLandmark::new(0.5, 0.5, 0.0); REFINED_FACE_LANDMARK_COUNT];
        for eye in EYES {
            // A rectangular, open eye contour with its iris centered.
            for &index in eye.contour {
                landmarks[index] = NormalizedFaceLandmark::new(0.2, 0.4, 0.0);
            }
            let bounds = match eye.iris_ring[0] {
                474 => (0.6, 0.8),
                _ => (0.2, 0.4),
            };
            for (offset, &index) in eye.contour.iter().enumerate() {
                let (x, y) = match offset % 4 {
                    0 => (bounds.0, 0.4),
                    1 => (bounds.1, 0.4),
                    2 => (bounds.0, 0.6),
                    _ => (bounds.1, 0.6),
                };
                landmarks[index] = NormalizedFaceLandmark::new(x, y, 0.0);
            }
            let (left, right) = bounds;
            for (offset, &index) in eye.iris_ring.iter().enumerate() {
                let (x, y) = match offset {
                    0 => (left + (right - left) * 0.5, 0.48),
                    1 => (left + (right - left) * 0.6, 0.5),
                    2 => (left + (right - left) * 0.5, 0.52),
                    _ => (left + (right - left) * 0.4, 0.5),
                };
                landmarks[index] = NormalizedFaceLandmark::new(x, y, 0.0);
            }
        }
        landmarks
    }

    #[test]
    fn rejects_non_refined_landmark_counts() {
        let landmarks = fixture();
        assert_eq!(
            extract_eye_features(&landmarks[..468]),
            Err(GazeLandmarkError::InvalidLandmarkCount)
        );
        let mut too_many = landmarks;
        too_many.push(NormalizedFaceLandmark::new(0.5, 0.5, 0.0));
        assert_eq!(
            extract_eye_features(&too_many),
            Err(GazeLandmarkError::InvalidLandmarkCount)
        );
    }

    #[test]
    fn rejects_non_finite_and_out_of_range_eye_landmarks() {
        let mut landmarks = fixture();
        landmarks[474].x = f32::NAN;
        assert_eq!(
            extract_eye_features(&landmarks),
            Err(GazeLandmarkError::NonFiniteLandmark)
        );
        let mut landmarks = fixture();
        landmarks[469].x = 1.01;
        assert_eq!(
            extract_eye_features(&landmarks),
            Err(GazeLandmarkError::OutOfRangeLandmark)
        );
    }

    #[test]
    fn rejects_low_quality_or_closed_eye_landmarks() {
        let mut landmarks = fixture();
        landmarks[474].visibility = Some(0.2);
        assert_eq!(
            extract_eye_features(&landmarks),
            Err(GazeLandmarkError::OccludedOrUnusableEye)
        );
        let mut landmarks = fixture();
        for &index in EYES[0].contour {
            landmarks[index].y = 0.5;
        }
        assert_eq!(
            extract_eye_features(&landmarks),
            Err(GazeLandmarkError::OccludedOrUnusableEye)
        );
    }

    #[test]
    fn returns_normalized_features_without_inventing_quality() {
        let features = extract_eye_features(&fixture()).unwrap();
        assert!(features.x.is_finite() && (-1.0..=1.0).contains(&features.x));
        assert!(features.y.is_finite() && (-1.0..=1.0).contains(&features.y));
        assert_eq!(features.landmark_quality, None);
        assert_eq!(features.eyes[0].landmark_quality, None);
        assert_eq!(features.eyes[1].landmark_quality, None);
        assert_eq!(features.face.landmark_quality, None);
        assert!(features.x.abs() < 0.1);
        assert!(features.y.abs() < 0.1);
    }

    #[test]
    fn maps_iris_centroid_linearly_to_each_eye_contour_bounds() {
        let mut landmarks = fixture();
        for eye in EYES {
            let min_x = eye
                .contour
                .iter()
                .map(|&i| landmarks[i].x)
                .fold(f32::INFINITY, f32::min);
            let max_x = eye
                .contour
                .iter()
                .map(|&i| landmarks[i].x)
                .fold(f32::NEG_INFINITY, f32::max);
            let min_y = eye
                .contour
                .iter()
                .map(|&i| landmarks[i].y)
                .fold(f32::INFINITY, f32::min);
            let max_y = eye
                .contour
                .iter()
                .map(|&i| landmarks[i].y)
                .fold(f32::NEG_INFINITY, f32::max);
            for &index in eye.iris_ring {
                landmarks[index].x = min_x + (max_x - min_x) * 0.75;
                landmarks[index].y = min_y + (max_y - min_y) * 0.7;
            }
        }
        let features = extract_eye_features(&landmarks).unwrap();
        assert!((features.x - 0.5).abs() < 1e-5);
        assert!((features.y - 0.4).abs() < 1e-5);
    }

    #[test]
    fn reports_quality_only_when_every_used_landmark_has_a_score() {
        let mut landmarks = fixture();
        for eye in EYES {
            for &index in eye.contour.iter().chain(eye.iris_ring) {
                landmarks[index].visibility = Some(0.8);
            }
        }
        assert_eq!(
            extract_eye_features(&landmarks).unwrap().landmark_quality,
            Some(0.8)
        );
        assert_eq!(
            extract_eye_features(&landmarks)
                .unwrap()
                .face
                .landmark_quality,
            None
        );
        landmarks[EYES[0].iris_ring[0]].visibility = None;
        assert_eq!(
            extract_eye_features(&landmarks).unwrap().landmark_quality,
            None
        );
        assert_eq!(
            extract_eye_features(&landmarks).unwrap().eyes[0].landmark_quality,
            None
        );
        assert_eq!(
            extract_eye_features(&landmarks).unwrap().eyes[1].landmark_quality,
            Some(0.8)
        );
    }

    #[test]
    fn reports_face_quality_only_from_complete_measured_scores() {
        let mut landmarks = fixture();
        for landmark in &mut landmarks {
            landmark.presence = Some(0.9);
        }
        landmarks[0].presence = Some(0.6);
        let features = extract_eye_features(&landmarks).unwrap();
        assert_eq!(features.face.landmark_quality, Some(0.6));
        assert_eq!(features.landmark_quality, Some(0.9));
    }

    #[test]
    fn rejects_any_measured_low_eye_score_even_if_other_scores_are_missing() {
        let mut landmarks = fixture();
        landmarks[EYES[0].iris_ring[0]].visibility = Some(0.2);
        landmarks[EYES[0].iris_ring[1]].visibility = None;
        assert_eq!(
            extract_eye_features(&landmarks),
            Err(GazeLandmarkError::OccludedOrUnusableEye)
        );
    }

    #[test]
    fn conversion_uses_only_an_explicit_validated_confidence() {
        let features = extract_eye_features(&fixture()).unwrap();
        assert_eq!(features.landmark_quality, None);
        let gaze = features.into_gaze_features(0.7).unwrap();
        assert_eq!(gaze.confidence, 0.7);
        assert_eq!(
            features.into_gaze_features(f32::NAN),
            Err(GazeLandmarkError::InvalidConfidenceScore)
        );
        assert_eq!(
            features.into_gaze_features(1.1),
            Err(GazeLandmarkError::InvalidConfidenceScore)
        );
    }
}
