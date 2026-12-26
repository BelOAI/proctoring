//! Native OCR boundary and bounded Tesseract C API backend.
//!
//! No runtime library or traineddata is bundled. The backend dynamically loads
//! the system Tesseract runtime and records its version plus SHA-256 digests of the
//! configured language data. Callers must invoke `recognize` on a bounded
//! worker thread, never on a UI or async-runtime thread.

use libloading::Library;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    ffi::{CStr, CString},
    fs::File,
    io::Read,
    os::raw::{c_char, c_int, c_void},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_WORDS: usize = 10_000;
const MAX_IMAGE_DIMENSION: u32 = 8192;
const MAX_IMAGE_PIXELS: u64 = 32_000_000;
const NATIVE_DEADLINE: Duration = Duration::from_secs(15);
const ALLOWED_LANGUAGES: [&str; 3] = ["eng", "rus", "bel"];
static OCR_API_BUSY: AtomicBool = AtomicBool::new(false);

/// A single permit covers the full lifetime of a native call, including the
/// period after the caller's deadline has elapsed. This prevents timed-out
/// requests from spawning an unbounded number of replacement threads while
/// Tesseract is still working.
struct OcrNativePermit;

impl OcrNativePermit {
    fn try_acquire() -> Option<Self> {
        OCR_API_BUSY
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Self)
    }
}

impl Drop for OcrNativePermit {
    fn drop(&mut self) {
        OCR_API_BUSY.store(false, Ordering::Release);
    }
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OcrStatus {
    Complete,
    Partial,
    Unavailable,
    Failed,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OcrProvenance {
    pub component_id: &'static str,
    pub component_version: Option<String>,
    pub model_id: Option<String>,
    pub model_sha256: Option<String>,
    pub config_id: String,
}

#[derive(Clone)]
pub struct OcrWord {
    pub text: String,
    pub confidence: f32,
    pub left: u32,
    pub top: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone)]
pub struct OcrOutput {
    pub source_id: String,
    pub captured_at_ms: i64,
    pub status: OcrStatus,
    pub text: String,
    pub words: Vec<OcrWord>,
    pub provenance: OcrProvenance,
    pub reason: Option<String>,
}

// Deployment rules contain one numeric ID and a single Unicode word per
// line. Exact token matching avoids substring hits such as "cat" in "catalog".
pub struct KeywordRules(Vec<(u32, String)>);
impl KeywordRules {
    pub fn parse(input: &str) -> Result<Self, &'static str> {
        let mut rules = std::collections::BTreeMap::new();
        if input.len() > 8192 {
            return Err("oversized OCR keyword configuration");
        }
        for line in input.lines().filter(|l| !l.trim().is_empty()) {
            let (id, word) = line.split_once('=').ok_or("invalid OCR keyword")?;
            let id = id.parse::<u32>().map_err(|_| "invalid OCR rule ID")?;
            if word.is_empty()
                || word.len() > 96
                || !word.chars().all(char::is_alphanumeric)
                || rules.len() >= 64
                || rules.insert(id, word.to_lowercase()).is_some()
            {
                return Err("invalid or duplicate OCR rule");
            }
        }
        Ok(Self(rules.into_iter().collect()))
    }
    pub fn matches(&self, text: &str) -> Vec<u32> {
        if self.0.is_empty() {
            return Vec::new();
        }
        let words: std::collections::HashSet<_> = text
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty() && w.len() <= 96)
            .map(str::to_lowercase)
            .collect();
        self.0
            .iter()
            .filter_map(|(id, word)| words.contains(word).then_some(*id))
            .collect()
    }
}

impl OcrOutput {
    pub fn rule_ids(&self) -> Vec<u32> {
        static RULES: std::sync::OnceLock<KeywordRules> = std::sync::OnceLock::new();
        RULES
            .get_or_init(|| {
                KeywordRules::parse(&std::env::var("PROCTORING_OCR_RULES").unwrap_or_default())
                    .unwrap_or_else(|_| KeywordRules(Vec::new()))
            })
            .matches(&self.text)
    }
}

#[test]
fn exact_keyword_ids_are_sorted_bounded_and_language_aware() {
    let rules = KeywordRules::parse("20=cat\n4=Сакрэт").unwrap();
    assert_eq!(rules.matches("САКРЭТ catalog Сакрэт"), vec![4]);
    assert_eq!(rules.matches("cat. сакрэт!"), vec![4, 20]);
    for bad in ["1=a\n1=b", "bad=a", "42=", "1=two words"] {
        assert!(KeywordRules::parse(bad).is_err());
    }
}

// Raw recognition stays in the worker. No derived serialization or Debug
// implementation may accidentally expose text, words, or a backend error.
impl Serialize for OcrOutput {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut out = serializer.serialize_struct("OcrSummary", 6)?;
        out.serialize_field("sourceId", &self.source_id)?;
        out.serialize_field("capturedAtMs", &self.captured_at_ms)?;
        out.serialize_field("status", &self.status)?;
        out.serialize_field("wordCount", &self.words.len())?;
        out.serialize_field("ruleIds", &self.rule_ids())?;
        out.serialize_field("modelSha256", &self.provenance.model_sha256)?;
        out.end()
    }
}

impl std::fmt::Debug for OcrOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OcrOutput")
            .field("status", &self.status)
            .field("word_count", &self.words.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy)]
pub struct OcrRequest<'a> {
    pub source_id: &'a str,
    pub captured_at_ms: i64,
    /// Encoded PNG, JPEG, or PPM bytes; raw pixels and decoded images are not exposed
    /// to the webview or copied into OCR result payloads.
    pub image: &'a [u8],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OcrAvailability {
    Available,
    Unavailable(String),
}

/// Pluggable native OCR interface. Implementations must bound input size,
/// execution time, output size, and concurrency, and identify their runtime and
/// model provenance on every result.
pub trait NativeOcrBackend: Send + Sync {
    fn availability(&self) -> OcrAvailability;
    fn recognize(&self, request: OcrRequest<'_>) -> OcrOutput;
}

#[derive(Clone, Debug)]
pub struct TesseractOcrBackend {
    library: PathBuf,
    tessdata_dir: PathBuf,
    version: String,
    languages: Vec<String>,
    model_sha256: String,
}

#[derive(Clone, Debug)]
pub struct UnavailableOcrBackend {
    reason: String,
}

impl UnavailableOcrBackend {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl NativeOcrBackend for UnavailableOcrBackend {
    fn availability(&self) -> OcrAvailability {
        OcrAvailability::Unavailable(self.reason.clone())
    }

    fn recognize(&self, request: OcrRequest<'_>) -> OcrOutput {
        empty_output(
            request,
            OcrStatus::Unavailable,
            self.reason.clone(),
            OcrProvenance {
                component_id: "proctoring.native.ocr.tesseract",
                component_version: None,
                model_id: None,
                model_sha256: None,
                config_id: "png-jpeg-ppm;lang=unconfigured;psm6".into(),
            },
        )
    }
}

impl TesseractOcrBackend {
    /// Discover a system Tesseract shared library and validate external language data.
    pub fn discover(languages: &[&str]) -> Result<Self, String> {
        if languages.is_empty()
            || languages
                .iter()
                .any(|language| !ALLOWED_LANGUAGES.contains(language))
        {
            return Err("OCR languages must be a nonempty subset of eng, rus, and bel".into());
        }
        let library = discover_library()?;
        let version = unsafe {
            let lib = Library::new(&library)
                .map_err(|e| format!("could not load Tesseract library: {e}"))?;
            let get_version: libloading::Symbol<unsafe extern "C" fn() -> *const c_char> = lib
                .get(b"TessVersion\0")
                .map_err(|e| format!("Tesseract library is missing TessVersion: {e}"))?;
            let ptr = get_version();
            if ptr.is_null() {
                return Err("Tesseract returned no runtime version".into());
            }
            CStr::from_ptr(ptr).to_string_lossy().into_owned()
        };
        if version.is_empty() || version.len() > 128 {
            return Err("Tesseract did not return a valid runtime version".into());
        }
        let tessdata_dir = discover_tessdata_dir().ok_or_else(|| {
            "Tesseract traineddata directory was not found; set TESSDATA_PREFIX".to_owned()
        })?;
        let mut selected_languages = languages
            .iter()
            .map(|v| (*v).to_owned())
            .collect::<Vec<_>>();
        selected_languages.sort();
        selected_languages.dedup();
        let mut hashes = Vec::new();
        for language in &selected_languages {
            let model_path = tessdata_dir.join(format!("{language}.traineddata"));
            if !model_path.is_file() {
                return Err(format!("traineddata file is missing for {language}"));
            }
            hashes.push(format!("{language}:{}", sha256_file(&model_path)?));
        }
        hashes.sort();
        Ok(Self {
            library,
            tessdata_dir,
            version,
            languages: selected_languages,
            model_sha256: sha256_bytes(hashes.join("\n").as_bytes()),
        })
    }

    fn provenance(&self) -> OcrProvenance {
        OcrProvenance {
            component_id: "proctoring.native.ocr.tesseract",
            component_version: Some(self.version.clone()),
            model_id: Some(format!("tessdata:{}", self.languages.join("+"))),
            model_sha256: Some(self.model_sha256.clone()),
            config_id: format!("png-jpeg-ppm;lang={};psm6", self.languages.join("+")),
        }
    }
}

/// Return an explicit unavailable backend instead of leaving OCR capability
/// implicit when the executable or traineddata is missing.
pub fn discover_or_unavailable(languages: &[&str]) -> Box<dyn NativeOcrBackend> {
    match TesseractOcrBackend::discover(languages) {
        Ok(backend) => Box::new(backend),
        Err(reason) => Box::new(UnavailableOcrBackend::new(reason)),
    }
}

impl NativeOcrBackend for TesseractOcrBackend {
    fn availability(&self) -> OcrAvailability {
        OcrAvailability::Available
    }
    fn recognize(&self, request: OcrRequest<'_>) -> OcrOutput {
        let provenance = self.provenance();
        if let Err(reason) = validate_request(&request) {
            return empty_output(request, OcrStatus::Failed, reason, provenance);
        }
        let Some(permit) = OcrNativePermit::try_acquire() else {
            return empty_output(
                request,
                OcrStatus::Unavailable,
                "native OCR API capacity is busy".into(),
                provenance,
            );
        };
        let backend = self.clone();
        let source_id = request.source_id.to_owned();
        let captured_at_ms = request.captured_at_ms;
        let image = request.image.to_vec();
        let (sender, receiver) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("tesseract-api".into())
            .spawn(move || {
                let _permit = permit;
                let worker_request = OcrRequest {
                    source_id: &source_id,
                    captured_at_ms,
                    image: &image,
                };
                let output = recognize_with_backend(&backend, worker_request);
                let _ = sender.send(output);
            });
        if let Err(error) = worker {
            return empty_output(
                request,
                OcrStatus::Unavailable,
                format!("could not start native OCR worker: {error}"),
                provenance,
            );
        }
        match receiver.recv_timeout(NATIVE_DEADLINE) {
            Ok(output) => output,
            Err(mpsc::RecvTimeoutError::Timeout) => empty_output(
                request,
                OcrStatus::Failed,
                "Tesseract exceeded its 15-second native inference deadline".into(),
                provenance,
            ),
            Err(mpsc::RecvTimeoutError::Disconnected) => empty_output(
                request,
                OcrStatus::Failed,
                "native OCR worker terminated unexpectedly".into(),
                provenance,
            ),
        }
    }
}

fn recognize_with_backend(backend: &TesseractOcrBackend, request: OcrRequest<'_>) -> OcrOutput {
    let provenance = backend.provenance();
    if let Err(reason) = validate_request(&request) {
        return empty_output(request, OcrStatus::Failed, reason, provenance);
    }
    match recognize_native(backend, request, provenance.clone()) {
        Ok(result) => result,
        Err((status, reason)) => empty_output(request, status, reason, provenance),
    }
}

/// Calls the stable Tesseract C API. All symbols are dynamically resolved so builds
/// do not require Tesseract headers or link-time installation on desktop targets.
fn recognize_native(
    backend: &TesseractOcrBackend,
    request: OcrRequest<'_>,
    provenance: OcrProvenance,
) -> Result<OcrOutput, (OcrStatus, String)> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(request.image))
        .with_guessed_format()
        .map_err(|e| {
            (
                OcrStatus::Failed,
                format!("OCR image format could not be detected: {e}"),
            )
        })?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_IMAGE_DIMENSION);
    limits.max_alloc = Some(MAX_IMAGE_PIXELS * 4);
    reader.limits(limits);
    let decoded = reader
        .decode()
        .map_err(|e| {
            (
                OcrStatus::Failed,
                format!("OCR image could not be decoded within configured bounds: {e}"),
            )
        })?
        .to_rgb8();
    let (width, height) = decoded.dimensions();
    if width == 0
        || height == 0
        || width > MAX_IMAGE_DIMENSION
        || height > MAX_IMAGE_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS
    {
        return Err((
            OcrStatus::Failed,
            "OCR image dimensions exceed the 8192-pixel or 32-megapixel bounds".into(),
        ));
    }
    unsafe {
        type Create = unsafe extern "C" fn() -> *mut c_void;
        type Init3 = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int;
        type SetPageSeg = unsafe extern "C" fn(*mut c_void, c_int);
        type SetImage = unsafe extern "C" fn(*mut c_void, *const u8, c_int, c_int, c_int, c_int);
        type Recognize = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
        type GetIterator = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
        type GetText = unsafe extern "C" fn(*mut c_void, c_int) -> *mut c_char;
        type Confidence = unsafe extern "C" fn(*mut c_void, c_int) -> f32;
        type BoundingBox = unsafe extern "C" fn(
            *mut c_void,
            c_int,
            *mut c_int,
            *mut c_int,
            *mut c_int,
            *mut c_int,
        ) -> bool;
        type DeleteText = unsafe extern "C" fn(*mut c_char);
        type IteratorDelete = unsafe extern "C" fn(*mut c_void);
        type End = unsafe extern "C" fn(*mut c_void);
        type Delete = unsafe extern "C" fn(*mut c_void);
        type Next = unsafe extern "C" fn(*mut c_void, c_int) -> bool;
        let lib = Library::new(&backend.library).map_err(|e| {
            (
                OcrStatus::Unavailable,
                format!("could not load Tesseract runtime: {e}"),
            )
        })?;
        macro_rules! sym {
            ($n:literal, $t:ty) => {
                *lib.get::<$t>(concat!($n, "\0").as_bytes()).map_err(|e| {
                    (
                        OcrStatus::Unavailable,
                        format!("Tesseract C API symbol {} unavailable: {e}", $n),
                    )
                })?
            };
        }
        let create = sym!("TessBaseAPICreate", Create);
        let init = sym!("TessBaseAPIInit3", Init3);
        let set_psm = sym!("TessBaseAPISetPageSegMode", SetPageSeg);
        let set_image = sym!("TessBaseAPISetImage", SetImage);
        let recognize = sym!("TessBaseAPIRecognize", Recognize);
        let get_iter = sym!("TessBaseAPIGetIterator", GetIterator);
        let get_text = sym!("TessResultIteratorGetUTF8Text", GetText);
        let confidence = sym!("TessResultIteratorConfidence", Confidence);
        let bbox = sym!("TessPageIteratorBoundingBox", BoundingBox);
        let delete_text = sym!("TessDeleteText", DeleteText);
        let iter_delete = sym!("TessResultIteratorDelete", IteratorDelete);
        let end = sym!("TessBaseAPIEnd", End);
        let delete = sym!("TessBaseAPIDelete", Delete);
        let next = sym!("TessResultIteratorNext", Next);
        let api = create();
        if api.is_null() {
            return Err((OcrStatus::Failed, "Tesseract API allocation failed".into()));
        }
        let datapath = CString::new(backend.tessdata_dir.to_string_lossy().as_bytes())
            .map_err(|_| (OcrStatus::Failed, "invalid tessdata path".into()))?;
        let language =
            CString::new(backend.languages.join("+")).expect("validated language identifiers");
        if init(api, datapath.as_ptr(), language.as_ptr()) != 0 {
            delete(api);
            return Err((
                OcrStatus::Unavailable,
                "Tesseract could not initialize the selected traineddata".into(),
            ));
        }
        set_psm(api, 6);
        let stride = i32::try_from(width as usize * 3)
            .map_err(|_| (OcrStatus::Failed, "OCR image row size overflow".into()))?;
        set_image(
            api,
            decoded.as_ptr(),
            width as c_int,
            height as c_int,
            3,
            stride,
        );
        if recognize(api, std::ptr::null_mut()) != 0 {
            end(api);
            delete(api);
            return Err((OcrStatus::Failed, "Tesseract recognition failed".into()));
        }
        let iterator = get_iter(api);
        if iterator.is_null() {
            end(api);
            delete(api);
            return Err((
                OcrStatus::Failed,
                "Tesseract returned no result iterator".into(),
            ));
        }
        let mut words = Vec::new();
        let mut partial = false;
        loop {
            let text_ptr = get_text(iterator, 3);
            if !text_ptr.is_null() {
                let word = CStr::from_ptr(text_ptr).to_string_lossy().trim().to_owned();
                delete_text(text_ptr);
                if !word.is_empty() {
                    if words.len() >= MAX_WORDS {
                        partial = true;
                        break;
                    }
                    let (mut l, mut t, mut r, mut b) = (0, 0, 0, 0);
                    if bbox(iterator, 3, &mut l, &mut t, &mut r, &mut b)
                        && l >= 0
                        && t >= 0
                        && r >= l
                        && b >= t
                        && r as u32 <= width
                        && b as u32 <= height
                    {
                        words.push(OcrWord {
                            text: word,
                            confidence: confidence(iterator, 3).clamp(0.0, 100.0),
                            left: l as u32,
                            top: t as u32,
                            width: (r - l) as u32,
                            height: (b - t) as u32,
                        });
                    } else {
                        partial = true;
                    }
                }
            }
            if !next(iterator, 3) {
                break;
            }
        }
        iter_delete(iterator);
        end(api);
        delete(api);
        let mut joined = String::new();
        for word in &words {
            let extra = word.text.len() + usize::from(!joined.is_empty());
            if joined.len().saturating_add(extra) > 48 * 1024 {
                partial = true;
                break;
            }
            if !joined.is_empty() {
                joined.push(' ');
            }
            joined.push_str(&word.text);
        }
        return Ok(OcrOutput {
            source_id: request.source_id.to_owned(),
            captured_at_ms: request.captured_at_ms,
            status: if partial {
                OcrStatus::Partial
            } else {
                OcrStatus::Complete
            },
            text: joined,
            words,
            provenance,
            reason: partial.then(|| "OCR output was clipped or contained invalid boxes".into()),
        });
    }
}

#[cfg(test)]
fn parse_tsv(
    tsv: &[u8],
    request: OcrRequest<'_>,
    provenance: OcrProvenance,
    dimensions: (u32, u32),
) -> Result<OcrOutput, String> {
    let text =
        std::str::from_utf8(tsv).map_err(|_| "Tesseract TSV output was not UTF-8".to_owned())?;
    let mut words = Vec::new();
    let mut partial = false;
    for line in text.lines().skip(1) {
        let columns = line.splitn(12, '\t').collect::<Vec<_>>();
        if columns.len() != 12 || columns[0] != "5" || columns[11].trim().is_empty() {
            continue;
        }
        if words.len() >= MAX_WORDS {
            partial = true;
            break;
        }
        let confidence = columns[10]
            .parse::<f32>()
            .map_err(|_| "Tesseract returned an invalid word confidence".to_owned())?;
        if !confidence.is_finite() {
            return Err("Tesseract returned a non-finite word confidence".into());
        }
        let left = parse_nonnegative(columns[6])?;
        let top = parse_nonnegative(columns[7])?;
        let width = parse_nonnegative(columns[8])?;
        let height = parse_nonnegative(columns[9])?;
        if left.saturating_add(width) > dimensions.0 || top.saturating_add(height) > dimensions.1 {
            partial = true;
            continue;
        }
        words.push(OcrWord {
            text: columns[11].to_owned(),
            confidence: confidence.clamp(0.0, 100.0),
            left,
            top,
            width,
            height,
        });
    }
    let mut joined = String::new();
    for word in &words {
        let extra = word.text.len() + usize::from(!joined.is_empty());
        if joined.len().saturating_add(extra) > 48 * 1024 {
            partial = true;
            break;
        }
        if !joined.is_empty() {
            joined.push(' ');
        }
        joined.push_str(&word.text);
    }
    Ok(OcrOutput {
        source_id: request.source_id.to_owned(),
        captured_at_ms: request.captured_at_ms,
        status: if partial {
            OcrStatus::Partial
        } else {
            OcrStatus::Complete
        },
        text: joined,
        words,
        provenance,
        reason: partial.then(|| "OCR output was clipped to its configured bound".into()),
    })
}

#[cfg(test)]
fn parse_nonnegative(value: &str) -> Result<u32, String> {
    value
        .parse::<i64>()
        .ok()
        .filter(|number| *number >= 0 && *number <= u32::MAX as i64)
        .map(|number| number as u32)
        .ok_or_else(|| "Tesseract returned an invalid bounding box".into())
}

fn validate_request(request: &OcrRequest<'_>) -> Result<(), String> {
    if request.source_id.is_empty() || request.source_id.len() > 128 || request.captured_at_ms <= 0
    {
        return Err("OCR source ID and capture timestamp are required".into());
    }
    if request.image.is_empty() || request.image.len() > MAX_IMAGE_BYTES {
        return Err("OCR image must be between 1 byte and 16 MiB".into());
    }
    Ok(())
}

/// Convert a bounded native RGB/BGR capture frame into PPM for the optional
/// Tesseract backend. At most 2.1 megapixels and 16 MiB are accepted so callers
/// can cheaply reject oversized frames before copying them to the OCR queue.
pub fn rgb_frame_to_ppm(
    width: u32,
    height: u32,
    row_stride: usize,
    pixel_format: &str,
    pixels: &[u8],
) -> Result<Vec<u8>, String> {
    const MAX_FRAME_PIXELS: u64 = 2_100_000;
    const MAX_PPM_BYTES: usize = 16 * 1024 * 1024;
    let pixel_count = u64::from(width).saturating_mul(u64::from(height));
    if width == 0 || height == 0 || pixel_count > MAX_FRAME_PIXELS {
        return Err("OCR frame exceeds the 2.1-megapixel sample bound".into());
    }
    let (channels, order) = match pixel_format.to_ascii_lowercase().as_str() {
        "bgra" | "bgrx" | "bgr_4" => (4, [2, 1, 0]),
        "rgba" | "rgbx" | "rgb_4" => (4, [0, 1, 2]),
        "bgr" | "bgr24" => (3, [2, 1, 0]),
        "rgb" | "rgb24" => (3, [0, 1, 2]),
        _ => return Err(format!("unsupported OCR frame pixel format {pixel_format}")),
    };
    let row_bytes = (width as usize)
        .checked_mul(channels)
        .ok_or_else(|| "OCR frame row size overflowed".to_owned())?;
    if row_stride < row_bytes {
        return Err("OCR frame row stride is shorter than its pixels".into());
    }
    let needed = row_stride
        .checked_mul(height as usize)
        .ok_or_else(|| "OCR frame size overflowed".to_owned())?;
    if pixels.len() < needed {
        return Err("OCR frame pixel buffer is truncated".into());
    }
    let header = format!("P6\n{width} {height}\n255\n");
    let output_len = header
        .len()
        .checked_add((pixel_count as usize).saturating_mul(3))
        .ok_or_else(|| "OCR PPM output size overflowed".to_owned())?;
    if output_len > MAX_PPM_BYTES {
        return Err("OCR PPM output exceeds the 16-MiB bound".into());
    }
    let mut output = Vec::with_capacity(output_len);
    output.extend_from_slice(header.as_bytes());
    for y in 0..height as usize {
        let row = &pixels[y * row_stride..y * row_stride + row_bytes];
        for pixel in row.chunks_exact(channels) {
            output.extend_from_slice(&[pixel[order[0]], pixel[order[1]], pixel[order[2]]]);
        }
    }
    Ok(output)
}

#[cfg(test)]
fn image_dimensions(image: &[u8]) -> Result<(u32, u32), String> {
    let dimensions = if image.starts_with(b"\x89PNG\r\n\x1a\n")
        && image.len() >= 24
        && image[12..16] == *b"IHDR"
    {
        (
            u32::from_be_bytes(image[16..20].try_into().unwrap()),
            u32::from_be_bytes(image[20..24].try_into().unwrap()),
        )
    } else if image.starts_with(b"\xff\xd8") {
        jpeg_dimensions(image)
            .ok_or_else(|| "JPEG image dimensions could not be read".to_owned())?
    } else if image.starts_with(b"P6\n") {
        ppm_dimensions(image).ok_or_else(|| "PPM image dimensions could not be read".to_owned())?
    } else {
        return Err("OCR accepts PNG, JPEG, or binary PPM images only".into());
    };
    let pixels = u64::from(dimensions.0).saturating_mul(u64::from(dimensions.1));
    if dimensions.0 == 0
        || dimensions.1 == 0
        || dimensions.0 > MAX_IMAGE_DIMENSION
        || dimensions.1 > MAX_IMAGE_DIMENSION
        || pixels > MAX_IMAGE_PIXELS
    {
        return Err("OCR image dimensions exceed the 8192-pixel or 32-megapixel bounds".into());
    }
    Ok(dimensions)
}

#[cfg(test)]
fn ppm_dimensions(image: &[u8]) -> Option<(u32, u32)> {
    let mut cursor = 0;
    let mut tokens = Vec::with_capacity(4);
    while tokens.len() < 4 {
        while image.get(cursor).is_some_and(u8::is_ascii_whitespace) {
            cursor += 1;
        }
        if image.get(cursor) == Some(&b'#') {
            while image.get(cursor).is_some_and(|byte| *byte != b'\n') {
                cursor += 1;
            }
            continue;
        }
        let start = cursor;
        while image
            .get(cursor)
            .is_some_and(|byte| !byte.is_ascii_whitespace())
        {
            cursor += 1;
        }
        if start == cursor {
            return None;
        }
        tokens.push(std::str::from_utf8(&image[start..cursor]).ok()?);
    }
    if tokens[0] != "P6" || tokens[3] != "255" {
        return None;
    }
    Some((tokens[1].parse().ok()?, tokens[2].parse().ok()?))
}

#[cfg(test)]
fn jpeg_dimensions(image: &[u8]) -> Option<(u32, u32)> {
    let mut offset = 2;
    while offset + 4 <= image.len() {
        while offset < image.len() && image[offset] != 0xff {
            offset += 1;
        }
        while offset < image.len() && image[offset] == 0xff {
            offset += 1;
        }
        let marker = *image.get(offset)?;
        offset += 1;
        if marker == 0xd9 || marker == 0xda {
            return None;
        }
        if marker == 0x01 || (0xd0..=0xd7).contains(&marker) {
            continue;
        }
        let length = u16::from_be_bytes([*image.get(offset)?, *image.get(offset + 1)?]) as usize;
        if length < 2 || offset + length > image.len() {
            return None;
        }
        if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
            if length < 7 {
                return None;
            }
            let height = u16::from_be_bytes([image[offset + 3], image[offset + 4]]) as u32;
            let width = u16::from_be_bytes([image[offset + 5], image[offset + 6]]) as u32;
            return Some((width, height));
        }
        offset += length;
    }
    None
}

fn discover_library() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("TESSERACT_LIBRARY").map(PathBuf::from) {
        return path
            .is_file()
            .then_some(path)
            .ok_or_else(|| "TESSERACT_LIBRARY does not name a file".into());
    }
    #[cfg(target_os = "windows")]
    let names = ["tesseract55.dll", "tesseract54.dll", "tesseract.dll"];
    #[cfg(target_os = "macos")]
    let names = ["libtesseract.dylib", "libtesseract.5.dylib"];
    #[cfg(target_os = "linux")]
    let names = ["libtesseract.so.5", "libtesseract.so"];
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    let names: [&str; 0] = [];
    for name in names {
        if unsafe { Library::new(name) }.is_ok() {
            return Ok(PathBuf::from(name));
        }
    }
    Err("Tesseract shared library unavailable; set TESSERACT_LIBRARY to its path".into())
}
fn discover_tessdata_dir() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("TESSDATA_PREFIX").map(PathBuf::from) {
        candidates.push(path.clone());
        candidates.push(path.join("tessdata"));
    }
    candidates.extend([
        PathBuf::from("/usr/share/tesseract-ocr/5/tessdata"),
        PathBuf::from("/usr/share/tessdata"),
        PathBuf::from("/opt/homebrew/share/tessdata"),
        PathBuf::from("/usr/local/share/tessdata"),
    ]);
    candidates
        .into_iter()
        .find(|p| p.join("eng.traineddata").is_file())
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file =
        File::open(path).map_err(|error| format!("could not open OCR model data: {error}"))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("could not read OCR model data: {error}"))?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if total > 256 * 1024 * 1024 {
            return Err("OCR model data exceeds the 256-MiB provenance hashing bound".into());
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex(&hasher.finalize()))
}

fn sha256_bytes(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(DIGITS[(byte >> 4) as usize] as char);
        output.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    output
}

fn empty_output(
    request: OcrRequest<'_>,
    status: OcrStatus,
    reason: String,
    provenance: OcrProvenance,
) -> OcrOutput {
    OcrOutput {
        source_id: request.source_id.to_owned(),
        captured_at_ms: request.captured_at_ms,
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

    fn request<'a>(image: &'a [u8]) -> OcrRequest<'a> {
        OcrRequest {
            source_id: "display:1",
            captured_at_ms: 1_234,
            image,
        }
    }

    fn provenance() -> OcrProvenance {
        OcrProvenance {
            component_id: "proctoring.native.ocr.tesseract",
            component_version: Some("tesseract 5.test".into()),
            model_id: Some("tessdata:eng".into()),
            model_sha256: Some("a".repeat(64)),
            config_id: "png-jpeg-ppm;lang=eng;psm6".into(),
        }
    }

    #[test]
    fn parses_word_boxes_and_preserves_component_provenance() {
        let image = [0u8; 1];
        let tsv = b"level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n5\t1\t1\t1\t1\t1\t10\t12\t20\t8\t97.5\tHello\n";
        let output = parse_tsv(tsv, request(&image), provenance(), (100, 80)).unwrap();
        assert_eq!(output.status, OcrStatus::Complete);
        assert_eq!(output.text, "Hello");
        let serialized = serde_json::to_value(&output).unwrap();
        assert_eq!(serialized["wordCount"], 1);
        assert!(serialized.get("words").is_none() && serialized.get("text").is_none());
        assert!(!serialized.to_string().contains("Hello"));
        assert!(!format!("{output:?}").contains("Hello"));
        assert_eq!(output.words.len(), 1);
        assert_eq!(output.words[0].left, 10);
        assert_eq!(output.words[0].confidence, 97.5);
        assert_eq!(
            output.provenance.component_version.as_deref(),
            Some("tesseract 5.test")
        );
        assert_eq!(
            output.provenance.model_sha256.as_deref(),
            Some("a".repeat(64).as_str())
        );
    }

    #[test]
    fn out_of_bounds_boxes_produce_partial_without_false_text() {
        let image = [0u8; 1];
        let tsv = b"level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n5\t1\t1\t1\t1\t1\t90\t12\t20\t8\t81\toutside\n";
        let output = parse_tsv(tsv, request(&image), provenance(), (100, 80)).unwrap();
        assert_eq!(output.status, OcrStatus::Partial);
        assert!(output.text.is_empty());
        assert!(output.words.is_empty());
        assert!(output.reason.is_some());
    }

    #[test]
    fn missing_runtime_is_explicitly_unavailable_with_component_identity() {
        let backend = UnavailableOcrBackend::new("Tesseract and traineddata are not packaged");
        assert_eq!(
            backend.availability(),
            OcrAvailability::Unavailable("Tesseract and traineddata are not packaged".into())
        );
        let output = backend.recognize(request(&[]));
        assert_eq!(output.status, OcrStatus::Unavailable);
        assert!(output.text.is_empty());
        assert_eq!(
            output.provenance.component_id,
            "proctoring.native.ocr.tesseract"
        );
        assert!(output.provenance.component_version.is_none());
    }

    #[test]
    fn rejects_oversized_dimensions_and_non_png_jpeg_inputs() {
        let mut png = vec![0u8; 24];
        png[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        png[12..16].copy_from_slice(b"IHDR");
        png[16..20].copy_from_slice(&8193u32.to_be_bytes());
        png[20..24].copy_from_slice(&10u32.to_be_bytes());
        assert!(
            image_dimensions(&png)
                .unwrap_err()
                .contains("dimensions exceed")
        );
        assert!(
            image_dimensions(b"GIF89a")
                .unwrap_err()
                .contains("PNG, JPEG, or binary PPM")
        );
    }

    #[test]
    fn missing_language_runtime_is_a_first_class_unavailable_state() {
        let backend = discover_or_unavailable(&["unsupported"]);
        assert!(matches!(
            backend.availability(),
            OcrAvailability::Unavailable(_)
        ));
        let output = backend.recognize(request(&[]));
        assert_eq!(output.status, OcrStatus::Unavailable);
        assert!(
            output
                .reason
                .as_deref()
                .unwrap()
                .contains("eng, rus, and bel")
        );
        assert_eq!(
            output.provenance.config_id,
            "png-jpeg-ppm;lang=unconfigured;psm6"
        );
    }

    #[test]
    fn provenance_tracks_the_selected_language_data_and_digest() {
        let backend = TesseractOcrBackend {
            library: PathBuf::from("libtesseract.dylib"),
            tessdata_dir: PathBuf::from("/models"),
            version: "tesseract 5.test".into(),
            languages: vec!["rus".into()],
            model_sha256: "b".repeat(64),
        };
        let provenance = backend.provenance();
        assert_eq!(provenance.model_id.as_deref(), Some("tessdata:rus"));
        assert_eq!(
            provenance.model_sha256.as_deref(),
            Some("b".repeat(64).as_str())
        );
        assert_eq!(provenance.config_id, "png-jpeg-ppm;lang=rus;psm6");
    }

    #[test]
    fn converts_bgra_frames_to_bounded_rgb_ppm_with_row_padding() {
        let frame = [3, 2, 1, 255, 6, 5, 4, 255, 9, 8, 7, 255, 0, 0, 0, 0];
        let ppm = rgb_frame_to_ppm(1, 2, 8, "BGRA", &frame).unwrap();
        assert!(ppm.starts_with(b"P6\n1 2\n255\n"));
        assert_eq!(ppm_dimensions(&ppm), Some((1, 2)));
        assert_eq!(&ppm[b"P6\n1 2\n255\n".len()..], &[1, 2, 3, 7, 8, 9]);
        assert_eq!(image_dimensions(&ppm), Ok((1, 2)));
        let decoded = image::load_from_memory(&ppm).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (1, 2));
    }

    #[test]
    fn rejects_oversized_or_malformed_native_frames_before_copying() {
        assert!(
            rgb_frame_to_ppm(3000, 1000, 9000, "RGB", &[])
                .unwrap_err()
                .contains("2.1-megapixel")
        );
        assert!(
            rgb_frame_to_ppm(1, 1, 2, "RGB", &[1, 2, 3])
                .unwrap_err()
                .contains("row stride")
        );
        assert!(
            rgb_frame_to_ppm(1, 1, 3, "YUV", &[1, 2, 3])
                .unwrap_err()
                .contains("pixel format")
        );
    }

    #[test]
    fn concurrent_recognition_returns_unavailable_without_using_the_api_slot() {
        let backend = TesseractOcrBackend {
            library: PathBuf::from("libtesseract.dylib"),
            tessdata_dir: PathBuf::from("/models"),
            version: "tesseract 5.test".into(),
            languages: vec!["eng".into()],
            model_sha256: "c".repeat(64),
        };
        let held = OcrNativePermit::try_acquire().expect("test should reserve OCR worker slot");
        let mut png = vec![0u8; 24];
        png[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        png[12..16].copy_from_slice(b"IHDR");
        png[16..20].copy_from_slice(&1u32.to_be_bytes());
        png[20..24].copy_from_slice(&1u32.to_be_bytes());
        let output = backend.recognize(request(&png));
        assert_eq!(output.status, OcrStatus::Unavailable);
        assert!(output.reason.unwrap().contains("capacity is busy"));
        drop(held);
        assert!(OcrNativePermit::try_acquire().is_some());
    }
}
