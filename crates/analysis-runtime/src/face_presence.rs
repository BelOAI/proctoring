//! Bounded in-process face-presence analysis through a configured YuNet shim.
//!
//! This module stores only count/state/confidence, never face crops, boxes, or
//! embeddings. The ONNX artifact and OpenCV shim are external release inputs;
//! the toolkit neither downloads nor redistributes model bytes. Run `analyze`
//! on a dedicated bounded worker, never on a UI or async-runtime thread.

use libloading::Library;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    ffi::{CString, c_char, c_void},
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    ptr::NonNull,
    sync::{Mutex, TryLockError},
};

const FRAME_WIDTH: u32 = 320;
const FRAME_HEIGHT: u32 = 320;
const FRAME_BYTES: usize = FRAME_WIDTH as usize * FRAME_HEIGHT as usize * 3;
const MAX_CAPTURE_FRAME_BYTES: usize = 32 * 1024 * 1024;
const MAX_MODEL_BYTES: u64 = 64 * 1024 * 1024;
const YUNET_MODEL_ID: &str = "opencv-zoo/yunet-2026may";

static FACE_NATIVE_SLOT: Mutex<()> = Mutex::new(());

/// Convert one bounded BGRA capture frame to a 320×320 BGR detector sample.
/// Aspect ratio is preserved with black letterboxing; the source frame is
/// sampled with nearest-neighbour scaling and never retained.
pub fn bgra_frame_to_bgr_320x320(
    width: u32,
    height: u32,
    row_pitch: u32,
    pixel_format: &str,
    pixels: &[u8],
) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 || width > 8_192 || height > 8_192 || pixel_format != "BGRA8" {
        return Err("unsupported pixel format or frame dimensions".into());
    }
    let minimum_row = width
        .checked_mul(4)
        .ok_or_else(|| "camera row size overflow".to_owned())?;
    if row_pitch < minimum_row {
        return Err("camera row stride is shorter than its pixels".into());
    }
    let required = (row_pitch as usize)
        .checked_mul(height as usize)
        .filter(|size| *size <= MAX_CAPTURE_FRAME_BYTES)
        .ok_or_else(|| "camera frame exceeds the configured bound".to_owned())?;
    if pixels.len() < required || pixels.len() > MAX_CAPTURE_FRAME_BYTES {
        return Err("camera frame payload is truncated".into());
    }

    let (scaled_width, scaled_height) = if width >= height {
        (
            FRAME_WIDTH,
            (height.saturating_mul(FRAME_WIDTH) / width).max(1),
        )
    } else {
        (
            (width.saturating_mul(FRAME_HEIGHT) / height).max(1),
            FRAME_HEIGHT,
        )
    };
    let left = (FRAME_WIDTH - scaled_width) / 2;
    let top = (FRAME_HEIGHT - scaled_height) / 2;
    let mut output = vec![0u8; FRAME_BYTES];
    for target_y in 0..scaled_height {
        let source_y = (target_y as u64 * height as u64 / scaled_height as u64) as usize;
        for target_x in 0..scaled_width {
            let source_x = (target_x as u64 * width as u64 / scaled_width as u64) as usize;
            let source = source_y * row_pitch as usize + source_x * 4;
            let target =
                ((target_y + top) as usize * FRAME_WIDTH as usize + (target_x + left) as usize) * 3;
            output[target..target + 3].copy_from_slice(&pixels[source..source + 3]);
        }
    }
    Ok(output)
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FacePresenceState {
    Present,
    Multiple,
    NotDetected,
    Unavailable,
    Failed,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FacePresenceProvenance {
    pub component_id: &'static str,
    pub component_version: &'static str,
    pub model_id: Option<String>,
    pub model_version: Option<String>,
    pub model_sha256: Option<String>,
    pub configuration_id: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FacePresenceObservation {
    pub source_id: String,
    pub timeline_offset_ns: u64,
    pub frame_width: u32,
    pub frame_height: u32,
    pub state: FacePresenceState,
    /// `None` means the detector could not produce a result. Zero means a
    /// successfully processed frame contained no faces.
    pub face_count: Option<u8>,
    pub strongest_score: Option<f32>,
    pub reason: Option<String>,
    pub provenance: FacePresenceProvenance,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FacePresenceError {
    InvalidSource,
    InvalidTimestamp,
    InvalidFrame,
}

impl std::fmt::Display for FacePresenceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidSource => "face analysis source identifier is invalid",
            Self::InvalidTimestamp => "face analysis timestamps are not strictly increasing",
            Self::InvalidFrame => "face analysis frame must be bounded 320x320 BGR24 data",
        })
    }
}

impl std::error::Error for FacePresenceError {}

#[derive(Clone, Debug, PartialEq)]
pub struct FaceDetectionSummary {
    pub count: u8,
    pub strongest_score: Option<f32>,
}

pub trait FacePresenceBackend: Send + Sync {
    fn provenance(&self) -> FacePresenceProvenance;
    fn detect(&self, bgr_320x320: &[u8]) -> Result<FaceDetectionSummary, FaceBackendError>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FaceBackendError {
    Unavailable(String),
    Failed(String),
}

/// Per-camera analyzer. Keep one instance per selected camera source so
/// timestamps are checked independently and never bridged across gaps.
pub struct FacePresenceAnalyzer {
    source_id: String,
    last_timestamp_ns: Option<u64>,
}

impl FacePresenceAnalyzer {
    pub fn new(source_id: impl Into<String>) -> Result<Self, FacePresenceError> {
        let source_id = source_id.into();
        if source_id.is_empty() || source_id.len() > 128 {
            return Err(FacePresenceError::InvalidSource);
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
        backend: &dyn FacePresenceBackend,
    ) -> Result<FacePresenceObservation, FacePresenceError> {
        if timeline_offset_ns == 0
            || self
                .last_timestamp_ns
                .is_some_and(|last| timeline_offset_ns <= last)
        {
            return Err(FacePresenceError::InvalidTimestamp);
        }
        if bgr_320x320.len() != FRAME_BYTES {
            return Err(FacePresenceError::InvalidFrame);
        }
        self.last_timestamp_ns = Some(timeline_offset_ns);
        let provenance = backend.provenance();
        match backend.detect(bgr_320x320) {
            Ok(summary) => {
                if summary.count > 32
                    || summary
                        .strongest_score
                        .is_some_and(|score| !score.is_finite() || !(0.0..=1.0).contains(&score))
                    || (summary.count == 0 && summary.strongest_score.unwrap_or(0.0) != 0.0)
                {
                    return Ok(observation(
                        &self.source_id,
                        timeline_offset_ns,
                        FacePresenceState::Failed,
                        None,
                        None,
                        Some("face detector returned an invalid bounded result".into()),
                        provenance,
                    ));
                }
                let state = match summary.count {
                    0 => FacePresenceState::NotDetected,
                    1 => FacePresenceState::Present,
                    _ => FacePresenceState::Multiple,
                };
                Ok(observation(
                    &self.source_id,
                    timeline_offset_ns,
                    state,
                    Some(summary.count),
                    summary.strongest_score,
                    None,
                    provenance,
                ))
            }
            Err(FaceBackendError::Unavailable(reason)) => Ok(observation(
                &self.source_id,
                timeline_offset_ns,
                FacePresenceState::Unavailable,
                None,
                None,
                Some(sanitize_reason(reason)),
                provenance,
            )),
            Err(FaceBackendError::Failed(reason)) => Ok(observation(
                &self.source_id,
                timeline_offset_ns,
                FacePresenceState::Failed,
                None,
                None,
                Some(sanitize_reason(reason)),
                provenance,
            )),
        }
    }

    pub fn mark_unavailable(
        &mut self,
        timeline_offset_ns: u64,
        reason: &str,
    ) -> Result<FacePresenceObservation, FacePresenceError> {
        if timeline_offset_ns == 0
            || self
                .last_timestamp_ns
                .is_some_and(|last| timeline_offset_ns <= last)
            || reason.trim().is_empty()
        {
            return Err(FacePresenceError::InvalidTimestamp);
        }
        self.last_timestamp_ns = Some(timeline_offset_ns);
        Ok(observation(
            &self.source_id,
            timeline_offset_ns,
            FacePresenceState::Unavailable,
            None,
            None,
            Some(sanitize_reason(reason.to_owned())),
            FacePresenceProvenance {
                component_id: "proctoring.native.face-presence",
                component_version: env!("CARGO_PKG_VERSION"),
                model_id: None,
                model_version: None,
                model_sha256: None,
                configuration_id: None,
            },
        ))
    }
}

fn observation(
    source_id: &str,
    timeline_offset_ns: u64,
    state: FacePresenceState,
    face_count: Option<u8>,
    strongest_score: Option<f32>,
    reason: Option<String>,
    provenance: FacePresenceProvenance,
) -> FacePresenceObservation {
    FacePresenceObservation {
        source_id: source_id.to_owned(),
        timeline_offset_ns,
        frame_width: FRAME_WIDTH,
        frame_height: FRAME_HEIGHT,
        state,
        face_count,
        strongest_score,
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

pub struct YuNetNativeBackend {
    library: Library,
    detector: NonNull<c_void>,
    provenance: FacePresenceProvenance,
}

// The OpenCV handle is accessed only while FACE_NATIVE_SLOT is held.
unsafe impl Send for YuNetNativeBackend {}
unsafe impl Sync for YuNetNativeBackend {}

impl Drop for YuNetNativeBackend {
    fn drop(&mut self) {
        unsafe {
            if let Ok(destroy) = self
                .library
                .get::<unsafe extern "C" fn(*mut c_void)>(b"beloai_yunet_destroy\0")
            {
                destroy(self.detector.as_ptr());
            }
        }
    }
}

impl YuNetNativeBackend {
    /// Load the external OpenCV shim and configured model. Model bytes are
    /// never downloaded or bundled; the configured digest is checked first.
    pub fn discover_from_env() -> Result<Self, String> {
        let library = std::env::var_os("PROCTORING_FACE_NATIVE_LIBRARY_PATH")
            .map(PathBuf::from)
            .ok_or_else(|| "PROCTORING_FACE_NATIVE_LIBRARY_PATH is not configured".to_owned())?;
        let model = std::env::var_os("PROCTORING_FACE_MODEL_PATH")
            .map(PathBuf::from)
            .ok_or_else(|| "PROCTORING_FACE_MODEL_PATH is not configured".to_owned())?;
        let digest = std::env::var("PROCTORING_FACE_MODEL_SHA256")
            .map_err(|_| "PROCTORING_FACE_MODEL_SHA256 is not configured".to_owned())?;
        let version = std::env::var("PROCTORING_FACE_MODEL_VERSION")
            .map_err(|_| "PROCTORING_FACE_MODEL_VERSION is not configured".to_owned())?;
        let id =
            std::env::var("PROCTORING_FACE_MODEL_ID").unwrap_or_else(|_| YUNET_MODEL_ID.into());
        Self::discover(library, model, id, version, &digest)
    }

    pub fn discover(
        library_path: PathBuf,
        model: PathBuf,
        model_id: String,
        model_version: String,
        expected_sha256: &str,
    ) -> Result<Self, String> {
        if model_id.is_empty()
            || model_id.len() > 128
            || model_version.is_empty()
            || model_version.len() > 64
        {
            return Err("face model identity configuration is invalid".into());
        }
        if expected_sha256.len() != 64 || !expected_sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("face model SHA-256 configuration is invalid".into());
        }
        let metadata = std::fs::metadata(&model)
            .map_err(|_| "configured face model is unavailable".to_owned())?;
        if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_MODEL_BYTES {
            return Err("configured face model exceeds its bounded size".into());
        }
        let model_sha256 = sha256_file(&model, metadata.len())?;
        if model_sha256 != expected_sha256.to_ascii_lowercase() {
            return Err("configured face model digest does not match".into());
        }
        let library = unsafe { Library::new(library_path) }
            .map_err(|_| "configured face native library is unavailable".to_owned())?;
        let create = unsafe {
            library.get::<unsafe extern "C" fn(*const c_char, *mut *mut c_void) -> i32>(
                b"beloai_yunet_create\0",
            )
        }
        .map_err(|_| "configured face native library is incompatible".to_owned())?;
        let model_path = CString::new(model.as_os_str().to_string_lossy().as_bytes())
            .map_err(|_| "configured face model path is invalid".to_owned())?;
        let mut detector = std::ptr::null_mut();
        if unsafe { create(model_path.as_ptr(), &mut detector) } != 0 {
            return Err("configured face model could not initialize".into());
        }
        drop(create);
        let detector = NonNull::new(detector)
            .ok_or_else(|| "configured face model could not initialize".to_owned())?;
        Ok(Self {
            library,
            detector,
            provenance: FacePresenceProvenance {
                component_id: "proctoring.native.face-presence.opencv-yunet",
                component_version: "1",
                model_id: Some(model_id),
                model_version: Some(model_version),
                model_sha256: Some(model_sha256),
                configuration_id: Some("yu-net-320-bgr-score-0.60-nms-0.30".into()),
            },
        })
    }
}

impl FacePresenceBackend for YuNetNativeBackend {
    fn provenance(&self) -> FacePresenceProvenance {
        self.provenance.clone()
    }

    fn detect(&self, frame: &[u8]) -> Result<FaceDetectionSummary, FaceBackendError> {
        if frame.len() != FRAME_BYTES {
            return Err(FaceBackendError::Failed("invalid BGR frame size".into()));
        }
        let _slot = match FACE_NATIVE_SLOT.try_lock() {
            Ok(slot) => slot,
            Err(TryLockError::WouldBlock | TryLockError::Poisoned(_)) => {
                return Err(FaceBackendError::Unavailable(
                    "face detector capacity is busy".into(),
                ));
            }
        };
        let detect = unsafe {
            self.library.get::<unsafe extern "C" fn(
                *mut c_void,
                *const u8,
                usize,
                *mut u8,
                *mut f32,
            ) -> i32>(b"beloai_yunet_detect\0")
        }
        .map_err(|_| FaceBackendError::Unavailable("face native library is incompatible".into()))?;
        let mut count = 0u8;
        let mut strongest = 0.0f32;
        let status = unsafe {
            detect(
                self.detector.as_ptr(),
                frame.as_ptr(),
                frame.len(),
                &mut count,
                &mut strongest,
            )
        };
        if status != 0
            || count > 32
            || !strongest.is_finite()
            || !(0.0..=1.0).contains(&strongest)
            || (count == 0 && strongest != 0.0)
        {
            return Err(FaceBackendError::Failed(
                "face native detector returned an invalid result".into(),
            ));
        }
        Ok(FaceDetectionSummary {
            count,
            strongest_score: (count > 0).then_some(strongest),
        })
    }
}

fn sha256_file(path: &Path, expected_size: u64) -> Result<String, String> {
    let mut file =
        File::open(path).map_err(|_| "configured face model is unavailable".to_owned())?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|_| "could not hash face model".to_owned())?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if total > MAX_MODEL_BYTES || total > expected_size {
            return Err("configured face model exceeds its bounded size".into());
        }
        hasher.update(&buffer[..read]);
    }
    if total != expected_size {
        return Err("configured face model changed while hashing".into());
    }
    Ok(format!("{:x}", hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_bgra_camera_frames_with_padding_and_aspect_preservation() {
        let pixels = [
            1, 2, 3, 255, 4, 5, 6, 255, // two source pixels
            99, 99, 99, 99, // source row padding
        ];
        let sample = bgra_frame_to_bgr_320x320(2, 1, 12, "BGRA8", &pixels).unwrap();
        assert_eq!(sample.len(), FRAME_BYTES);
        assert!(
            sample[..80 * FRAME_WIDTH as usize * 3]
                .iter()
                .all(|value| *value == 0)
        );
        let row = 80 * FRAME_WIDTH as usize * 3;
        assert_eq!(&sample[row..row + 3], &[1, 2, 3]);
        assert_eq!(
            &sample[row + (FRAME_WIDTH as usize - 1) * 3..row + FRAME_WIDTH as usize * 3],
            &[4, 5, 6]
        );
        let bottom_row = 240 * FRAME_WIDTH as usize * 3;
        assert!(sample[bottom_row..].iter().all(|value| *value == 0));
    }

    #[test]
    fn rejects_invalid_or_oversized_camera_frames_before_sampling() {
        assert!(bgra_frame_to_bgr_320x320(1, 1, 4, "RGBA8", &[0; 4]).is_err());
        assert!(bgra_frame_to_bgr_320x320(1, 1, 3, "BGRA8", &[0; 4]).is_err());
        assert!(bgra_frame_to_bgr_320x320(8_193, 1, 32_772, "BGRA8", &[]).is_err());
        assert!(bgra_frame_to_bgr_320x320(2, 2, 8, "BGRA8", &[0; 12]).is_err());
    }
    use std::sync::atomic::{AtomicU8, Ordering};

    struct FakeBackend {
        result: Result<FaceDetectionSummary, FaceBackendError>,
        calls: AtomicU8,
    }

    impl FacePresenceBackend for FakeBackend {
        fn provenance(&self) -> FacePresenceProvenance {
            FacePresenceProvenance {
                component_id: "test.face-detector",
                component_version: "test",
                model_id: Some("synthetic".into()),
                model_version: Some("1".into()),
                model_sha256: Some("a".repeat(64)),
                configuration_id: Some("synthetic".into()),
            }
        }

        fn detect(&self, frame: &[u8]) -> Result<FaceDetectionSummary, FaceBackendError> {
            assert_eq!(frame.len(), FRAME_BYTES);
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.result.clone()
        }
    }

    #[test]
    fn reports_presence_multiple_faces_and_no_detection_with_provenance() {
        for (count, state) in [
            (0, FacePresenceState::NotDetected),
            (1, FacePresenceState::Present),
            (3, FacePresenceState::Multiple),
        ] {
            let backend = FakeBackend {
                result: Ok(FaceDetectionSummary {
                    count,
                    strongest_score: (count > 0).then_some(0.91),
                }),
                calls: AtomicU8::new(0),
            };
            let mut analyzer = FacePresenceAnalyzer::new("camera:primary").unwrap();
            let event = analyzer
                .analyze(1_000, &vec![0; FRAME_BYTES], &backend)
                .unwrap();
            assert_eq!(event.state, state);
            assert_eq!(event.face_count, Some(count));
            let expected_digest = "a".repeat(64);
            assert_eq!(
                event.provenance.model_sha256.as_deref(),
                Some(expected_digest.as_str())
            );
        }
    }

    #[test]
    fn distinguishes_backend_unavailable_and_failure_from_absence() {
        for (error, expected) in [
            (
                FaceBackendError::Unavailable("model missing".into()),
                FacePresenceState::Unavailable,
            ),
            (
                FaceBackendError::Failed("invalid output".into()),
                FacePresenceState::Failed,
            ),
        ] {
            let backend = FakeBackend {
                result: Err(error),
                calls: AtomicU8::new(0),
            };
            let mut analyzer = FacePresenceAnalyzer::new("camera:primary").unwrap();
            let event = analyzer
                .analyze(10, &vec![0; FRAME_BYTES], &backend)
                .unwrap();
            assert_eq!(event.state, expected);
            assert_eq!(event.face_count, None);
            assert!(event.reason.is_some());
        }
    }

    #[test]
    fn invalid_frames_and_non_monotonic_samples_are_rejected_before_inference() {
        let backend = FakeBackend {
            result: Ok(FaceDetectionSummary {
                count: 0,
                strongest_score: None,
            }),
            calls: AtomicU8::new(0),
        };
        let mut analyzer = FacePresenceAnalyzer::new("camera:primary").unwrap();
        assert_eq!(
            analyzer.analyze(1, &[0; 3], &backend).unwrap_err(),
            FacePresenceError::InvalidFrame
        );
        analyzer
            .analyze(2, &vec![0; FRAME_BYTES], &backend)
            .unwrap();
        assert_eq!(
            analyzer
                .analyze(2, &vec![0; FRAME_BYTES], &backend)
                .unwrap_err(),
            FacePresenceError::InvalidTimestamp
        );
        assert_eq!(backend.calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn model_digest_and_size_are_checked_before_native_library_load() {
        let directory =
            std::env::temp_dir().join(format!("face-native-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let model = directory.join("model.onnx");
        std::fs::write(&model, b"synthetic-model-artifact").unwrap();
        let result = YuNetNativeBackend::discover(
            directory.join("missing-native-library"),
            model.clone(),
            YUNET_MODEL_ID.into(),
            "1.0.0".into(),
            &"0".repeat(64),
        );
        assert!(
            result
                .err()
                .is_some_and(|error| error == "configured face model digest does not match")
        );
        let _ = std::fs::remove_dir_all(directory);
    }
}
