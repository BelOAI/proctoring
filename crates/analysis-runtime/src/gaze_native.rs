use crate::gaze::{GazeBackendError, GazeFeatures, GazeProvenance};
use crate::gaze_landmarks::{
    NormalizedFaceLandmark, REFINED_FACE_LANDMARK_COUNT, extract_eye_features,
};
use libloading::Library;
use sha2::{Digest, Sha256};
use std::{
    ffi::c_void,
    fs::File,
    io::Read,
    path::PathBuf,
    ptr::NonNull,
    sync::{Mutex, OnceLock, TryLockError},
};

const MAX_ASSET_BYTES: u64 = 256 * 1024 * 1024;
const LANDMARK_FLOATS: usize = REFINED_FACE_LANDMARK_COUNT * 3;
type Create = unsafe extern "C" fn(*const u8, usize, *mut *mut c_void) -> i32;
type Estimate =
    unsafe extern "C" fn(*mut c_void, *const u8, usize, *mut f32, usize, *mut f32) -> i32;
type Destroy = unsafe extern "C" fn(*mut c_void);

pub(crate) struct NativeGaze {
    handle: Mutex<Detector>,
    estimate: Estimate,
    provenance: GazeProvenance,
    _library: Library,
}

struct Detector {
    pointer: NonNull<c_void>,
    destroy: Destroy,
}

// The adapter ABI permits moving the handle across threads. Calls are serialized by the mutex.
unsafe impl Send for Detector {}

impl Drop for Detector {
    fn drop(&mut self) {
        unsafe { (self.destroy)(self.pointer.as_ptr()) };
    }
}

pub(crate) fn configured() -> Result<&'static NativeGaze, String> {
    static BACKEND: OnceLock<Result<NativeGaze, String>> = OnceLock::new();
    BACKEND
        .get_or_init(NativeGaze::discover)
        .as_ref()
        .map_err(Clone::clone)
}

impl NativeGaze {
    fn discover() -> Result<Self, String> {
        let runtime = Asset::configured(
            "PROCTORING_GAZE_LIBRARY_PATH",
            "PROCTORING_GAZE_LIBRARY_SHA256",
        )?;
        drop(runtime.bytes);
        let model =
            Asset::configured("PROCTORING_GAZE_MODEL_PATH", "PROCTORING_GAZE_MODEL_SHA256")?;
        let model_id = config("PROCTORING_GAZE_MODEL_ID")?;
        let model_version = config("PROCTORING_GAZE_MODEL_VERSION")?;
        let library = unsafe { Library::new(&runtime.path) }
            .map_err(|_| "approved MediaPipe native binding could not be loaded")?;
        let (create, estimate, destroy) = unsafe {
            let create = library.get::<Create>(b"proctoring_gaze_v1_create\0");
            let estimate = library.get::<Estimate>(b"proctoring_gaze_v1_landmarks\0");
            let destroy = library.get::<Destroy>(b"proctoring_gaze_v1_destroy\0");
            match (create, estimate, destroy) {
                (Ok(create), Ok(estimate), Ok(destroy)) => (*create, *estimate, *destroy),
                _ => return Err("approved MediaPipe native binding has an incompatible ABI".into()),
            }
        };
        let mut pointer = std::ptr::null_mut();
        if unsafe { create(model.bytes.as_ptr(), model.bytes.len(), &mut pointer) } != 0 {
            return Err("approved MediaPipe gaze model could not initialize".into());
        }
        let pointer =
            NonNull::new(pointer).ok_or("approved MediaPipe adapter returned no handle")?;
        Ok(Self {
            handle: Mutex::new(Detector { pointer, destroy }),
            estimate,
            provenance: GazeProvenance {
                component_id: "proctoring.native.gaze.mediapipe",
                component_version: env!("CARGO_PKG_VERSION").into(),
                runtime_version: Some(format!("sha256:{}", runtime.digest)),
                model_id: Some(model_id),
                model_version: Some(model_version),
                model_sha256: Some(model.digest),
                configuration_id: Some("proctoring-gaze-landmarks-v1".into()),
            },
            _library: library,
        })
    }

    pub(crate) fn provenance(&self) -> GazeProvenance {
        self.provenance.clone()
    }

    pub(crate) fn estimate(&self, frame: &[u8]) -> Result<GazeFeatures, GazeBackendError> {
        let handle = match self.handle.try_lock() {
            Ok(handle) => handle,
            Err(TryLockError::WouldBlock | TryLockError::Poisoned(_)) => {
                return Err(GazeBackendError::Unavailable(
                    "native gaze capacity is unavailable".into(),
                ));
            }
        };
        let mut coordinates = [f32::NAN; LANDMARK_FLOATS];
        let mut confidence = f32::NAN;
        let status = unsafe {
            (self.estimate)(
                handle.pointer.as_ptr(),
                frame.as_ptr(),
                frame.len(),
                coordinates.as_mut_ptr(),
                coordinates.len(),
                &mut confidence,
            )
        };
        match status {
            0 => {}
            1 => {
                return Err(GazeBackendError::Unavailable(
                    "no usable face landmarks".into(),
                ));
            }
            _ => {
                return Err(GazeBackendError::Failed(
                    "native gaze inference failed".into(),
                ));
            }
        }
        let landmarks = std::array::from_fn::<_, REFINED_FACE_LANDMARK_COUNT, _>(|index| {
            let start = index * 3;
            NormalizedFaceLandmark::new(
                coordinates[start],
                coordinates[start + 1],
                coordinates[start + 2],
            )
        });
        extract_eye_features(&landmarks)
            .and_then(|features| features.into_gaze_features(confidence))
            .map_err(|error| GazeBackendError::Failed(error.to_string()))
    }
}

struct Asset {
    path: PathBuf,
    bytes: Vec<u8>,
    digest: String,
}

impl Asset {
    fn configured(path_key: &str, digest_key: &str) -> Result<Self, String> {
        let path = std::env::var_os(path_key)
            .map(PathBuf::from)
            .ok_or_else(|| format!("approved MediaPipe native binding needs {path_key}"))?;
        let expected = config(digest_key)?;
        if !path.is_absolute()
            || expected.len() != 64
            || !expected.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(format!(
                "{path_key} requires an absolute path and valid SHA-256 pin"
            ));
        }
        let metadata = path
            .symlink_metadata()
            .map_err(|_| format!("{path_key} is unavailable"))?;
        if !metadata.is_file() || !(1..=MAX_ASSET_BYTES).contains(&metadata.len()) {
            return Err(format!("{path_key} is outside its regular-file size bound"));
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(metadata.len() as usize + 1)
            .map_err(|_| format!("{path_key} buffer is unavailable"))?;
        File::open(&path)
            .and_then(|file| file.take(metadata.len() + 1).read_to_end(&mut bytes))
            .map_err(|_| format!("{path_key} could not be read"))?;
        let digest = format!("{:x}", Sha256::digest(&bytes));
        if bytes.len() as u64 != metadata.len() || !digest.eq_ignore_ascii_case(&expected) {
            return Err(format!("{path_key} does not match its SHA-256 pin"));
        }
        Ok(Self {
            path,
            bytes,
            digest,
        })
    }
}

fn config(key: &str) -> Result<String, String> {
    let value = std::env::var(key).map_err(|_| format!("{key} is not configured"))?;
    if value.trim().is_empty() || value.len() > 128 || value.chars().any(char::is_control) {
        return Err(format!("{key} is invalid"));
    }
    Ok(value)
}
