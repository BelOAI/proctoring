//! Native OCR boundary and bounded Tesseract CLI backend.
//!
//! No executable or traineddata is bundled. The backend uses the system's
//! Tesseract runtime and records the binary version plus SHA-256 digests of the
//! configured language data. Callers must invoke `recognize` on a bounded
//! worker thread, never on a UI or async-runtime thread.

use serde::Serialize;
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

const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
const MAX_WORDS: usize = 10_000;
const MAX_IMAGE_DIMENSION: u32 = 8192;
const MAX_IMAGE_PIXELS: u64 = 32_000_000;
const PROCESS_DEADLINE: Duration = Duration::from_secs(15);
const DISCOVERY_DEADLINE: Duration = Duration::from_secs(2);
const MAX_DISCOVERY_OUTPUT: usize = 64 * 1024;
const ALLOWED_LANGUAGES: [&str; 3] = ["eng", "rus", "bel"];
static OCR_PROCESS_SLOT: Mutex<()> = Mutex::new(());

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

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OcrWord {
    pub text: String,
    pub confidence: f32,
    pub left: u32,
    pub top: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OcrOutput {
    pub source_id: String,
    pub captured_at_ms: i64,
    pub status: OcrStatus,
    pub text: String,
    pub words: Vec<OcrWord>,
    pub provenance: OcrProvenance,
    pub reason: Option<String>,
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
    executable: PathBuf,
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
    /// Discover an installed Tesseract executable and validate the requested
    /// language data. Language names are restricted to the toolkit's supported
    /// English, Russian, and Belarusian configuration.
    pub fn discover(languages: &[&str]) -> Result<Self, String> {
        if languages.is_empty()
            || languages
                .iter()
                .any(|language| !ALLOWED_LANGUAGES.contains(language))
        {
            return Err("OCR languages must be a nonempty subset of eng, rus, and bel".into());
        }
        let executable = std::env::var_os("TESSERACT_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("tesseract"));
        let version_output = run_discovery_command(&executable, &["--version"])?;
        let version_text = String::from_utf8_lossy(&version_output);
        let version = version_text
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned();
        if version.is_empty() || version.len() > 128 {
            return Err("Tesseract did not return a valid runtime version".into());
        }
        let language_output = run_discovery_command(&executable, &["--list-langs"])?;
        let listing = String::from_utf8_lossy(&language_output);
        let tessdata_dir = std::env::var_os("TESSDATA_PREFIX")
            .map(PathBuf::from)
            .or_else(|| parse_tessdata_dir(&listing))
            .ok_or_else(|| "Tesseract did not report its tessdata directory".to_owned())?;
        let listed_languages = listing.lines().map(str::trim).collect::<Vec<_>>();
        let mut hashes = Vec::with_capacity(languages.len());
        let mut selected_languages = languages
            .iter()
            .map(|value| (*value).to_owned())
            .collect::<Vec<_>>();
        selected_languages.sort();
        selected_languages.dedup();
        for language in &selected_languages {
            if !listed_languages.contains(&language.as_str()) {
                return Err(format!(
                    "Tesseract language data is unavailable for {language}"
                ));
            }
            let model_path = tessdata_dir.join(format!("{language}.traineddata"));
            if !model_path.is_file() {
                return Err(format!("traineddata file is missing for {language}"));
            }
            hashes.push(format!("{language}:{}", sha256_file(&model_path)?));
        }
        hashes.sort();
        let model_sha256 = sha256_bytes(hashes.join("\n").as_bytes());
        Ok(Self {
            executable,
            tessdata_dir,
            version,
            languages: selected_languages,
            model_sha256,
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
        let _slot = match OCR_PROCESS_SLOT.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => {
                return empty_output(
                    request,
                    OcrStatus::Unavailable,
                    "native OCR process capacity is busy".into(),
                    provenance,
                );
            }
            Err(TryLockError::Poisoned(_)) => {
                return empty_output(
                    request,
                    OcrStatus::Failed,
                    "native OCR process gate is poisoned".into(),
                    provenance,
                );
            }
        };
        if let Err(reason) = validate_request(&request) {
            return empty_output(request, OcrStatus::Failed, reason, provenance);
        }
        let dimensions = match image_dimensions(request.image) {
            Ok(dimensions) => dimensions,
            Err(reason) => return empty_output(request, OcrStatus::Failed, reason, provenance),
        };
        let language = self.languages.join("+");
        let mut child = match Command::new(&self.executable)
            .args([
                "stdin",
                "stdout",
                "-l",
                &language,
                "--psm",
                "6",
                "--tessdata-dir",
            ])
            .arg(&self.tessdata_dir)
            .arg("tsv")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                return empty_output(
                    request,
                    OcrStatus::Unavailable,
                    format!("could not start Tesseract: {error}"),
                    provenance,
                );
            }
        };
        let Some(mut stdin) = child.stdin.take() else {
            return empty_output(
                request,
                OcrStatus::Failed,
                "Tesseract stdin pipe was unavailable".into(),
                provenance,
            );
        };
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return empty_output(
                request,
                OcrStatus::Failed,
                "Tesseract stdout pipe was unavailable".into(),
                provenance,
            );
        };
        let image = request.image.to_vec();
        let writer = thread::spawn(move || stdin.write_all(&image));
        let reader = thread::spawn(move || read_limited(&mut stdout, MAX_OUTPUT_BYTES));
        let deadline = Instant::now() + PROCESS_DEADLINE;
        let process_success = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status.success()),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Some(false);
                }
            }
        };
        let write_result = writer
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("Tesseract image writer thread panicked")));
        let (output, output_overflow) = reader.join().unwrap_or_else(|_| (Vec::new(), true));
        if process_success.is_none() {
            return empty_output(
                request,
                OcrStatus::Failed,
                "Tesseract exceeded its 15-second processing deadline".into(),
                provenance,
            );
        }
        if output_overflow {
            return empty_output(
                request,
                OcrStatus::Partial,
                "Tesseract TSV output exceeded the 1-MiB result bound".into(),
                provenance,
            );
        }
        if write_result.is_err() || !process_success.unwrap_or(false) {
            return empty_output(
                request,
                OcrStatus::Failed,
                "Tesseract failed to read or process the image".into(),
                provenance,
            );
        }
        match parse_tsv(&output, request, provenance, dimensions) {
            Ok(output) => output,
            Err(reason) => empty_output(request, OcrStatus::Failed, reason, self.provenance()),
        }
    }
}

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

fn parse_tessdata_dir(listing: &str) -> Option<PathBuf> {
    let first = listing.lines().next()?;
    let path_start = first.find('"')? + 1;
    let path_end = first[path_start..].find('"')? + path_start;
    let path = PathBuf::from(&first[path_start..path_end]);
    path.is_dir().then_some(path)
}

fn run_discovery_command(executable: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let mut child = Command::new(executable)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("could not start Tesseract discovery command: {error}"))?;
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Tesseract discovery stdout pipe was unavailable".into());
    };
    let reader = thread::spawn(move || read_limited(&mut stdout, MAX_DISCOVERY_OUTPUT));
    let deadline = Instant::now() + DISCOVERY_DEADLINE;
    let success = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status.success()),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("Tesseract discovery process failed: {error}"));
            }
        }
    };
    let (output, overflow) = reader
        .join()
        .map_err(|_| "Tesseract discovery reader thread panicked".to_owned())?;
    if success.is_none() {
        return Err("Tesseract discovery exceeded its two-second deadline".into());
    }
    if overflow {
        return Err("Tesseract discovery output exceeded 64 KiB".into());
    }
    if !success.unwrap_or(false) {
        return Err("Tesseract discovery command returned a failure status".into());
    }
    Ok(output)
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

fn read_limited(reader: &mut impl Read, max: usize) -> (Vec<u8>, bool) {
    let mut retained = Vec::with_capacity(max.min(16 * 1024));
    let mut buffer = [0u8; 8192];
    let mut overflow = false;
    loop {
        match reader.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(length) => {
                let remaining = max.saturating_sub(retained.len());
                retained.extend_from_slice(&buffer[..length.min(remaining)]);
                overflow |= length > remaining;
            }
        }
    }
    (retained, overflow)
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
            executable: PathBuf::from("tesseract"),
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
    fn concurrent_recognition_returns_unavailable_without_starting_another_process() {
        let backend = TesseractOcrBackend {
            executable: PathBuf::from("this-runtime-must-not-be-launched"),
            tessdata_dir: PathBuf::from("/models"),
            version: "tesseract 5.test".into(),
            languages: vec!["eng".into()],
            model_sha256: "c".repeat(64),
        };
        let _held = OCR_PROCESS_SLOT.lock().unwrap();
        let output = backend.recognize(request(&[]));
        assert_eq!(output.status, OcrStatus::Unavailable);
        assert!(output.reason.unwrap().contains("capacity is busy"));
    }
}
