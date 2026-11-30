//! Bounded native transcription through an explicitly configured whisper.cpp CLI.
//!
//! Runtime binaries and model weights are not bundled. Call `transcribe` from
//! a bounded worker thread. The backend accepts only short mono 16 kHz PCM WAV
//! windows, limits process time/output/concurrency, and stamps model segments
//! onto the caller's monotonic recording timeline.

use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Mutex, TryLockError,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const MAX_WAV_BYTES: usize = 1_000_128;
const MAX_AUDIO_NS: u64 = Duration::from_secs(30).as_nanos() as u64;
const MAX_STDOUT_BYTES: usize = 512 * 1024;
const MAX_SEGMENTS: usize = 1_000;
const MAX_TRANSCRIPT_BYTES: usize = 64 * 1024;
const MAX_SEGMENT_TEXT_BYTES: usize = 8 * 1024;
const MAX_MODEL_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const DISCOVERY_DEADLINE: Duration = Duration::from_secs(3);
const PROCESS_DEADLINE: Duration = Duration::from_secs(45);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
static PROCESS_SLOT: Mutex<()> = Mutex::new(());
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptStatus {
    Complete,
    Partial,
    Unavailable,
    Failed,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptProvenance {
    pub component_id: &'static str,
    pub component_version: Option<String>,
    pub model_id: String,
    pub model_sha256: String,
    pub configuration: &'static str,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptWord {
    pub text: String,
    pub started_at_ns: u64,
    pub ended_at_ns: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptionOutput {
    pub source_id: String,
    pub started_at_ns: u64,
    pub ended_at_ns: u64,
    pub status: TranscriptStatus,
    pub text: String,
    pub words: Vec<TranscriptWord>,
    pub provenance: TranscriptProvenance,
    pub reason: Option<String>,
}

struct ParsedCliOutput {
    words: Vec<TranscriptWord>,
    partial: bool,
}

#[derive(Clone, Copy)]
pub struct TranscriptionRequest<'a> {
    pub source_id: &'a str,
    pub started_at_ns: u64,
    pub ended_at_ns: u64,
    /// A mono, 16 kHz, 16-bit PCM RIFF/WAVE segment no longer than 30 seconds.
    pub audio_wav: &'a [u8],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranscriptionAvailability {
    Available,
    Unavailable(String),
}

/// Implementations must bound input, runtime, output, and concurrency, and
/// include runtime/model provenance on every result.
pub trait NativeTranscriptionBackend: Send + Sync {
    fn availability(&self) -> TranscriptionAvailability;
    fn transcribe(&self, request: TranscriptionRequest<'_>) -> TranscriptionOutput;
}

#[derive(Clone, Debug)]
pub struct WhisperCppBackend {
    executable: PathBuf,
    model: PathBuf,
    model_id: String,
    model_sha256: String,
    runtime_version: String,
    temp_dir: PathBuf,
}

#[derive(Clone, Debug)]
pub struct UnavailableTranscriptionBackend {
    reason: String,
}

impl UnavailableTranscriptionBackend {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

impl NativeTranscriptionBackend for UnavailableTranscriptionBackend {
    fn availability(&self) -> TranscriptionAvailability {
        TranscriptionAvailability::Unavailable(self.reason.clone())
    }

    fn transcribe(&self, request: TranscriptionRequest<'_>) -> TranscriptionOutput {
        empty_output(
            request,
            TranscriptStatus::Unavailable,
            self.reason.clone(),
            empty_provenance(),
        )
    }
}

impl WhisperCppBackend {
    /// Discover the explicitly selected whisper.cpp runtime and model. No
    /// model is downloaded or selected implicitly.
    pub fn discover() -> Result<Self, String> {
        let executable = std::env::var_os("PROCTORING_WHISPER_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("whisper-cli"));
        let model = std::env::var_os("PROCTORING_WHISPER_MODEL_PATH")
            .map(PathBuf::from)
            .ok_or_else(|| "PROCTORING_WHISPER_MODEL_PATH is not configured".to_owned())?;
        let model_id = std::env::var("PROCTORING_WHISPER_MODEL_ID")
            .map_err(|_| "PROCTORING_WHISPER_MODEL_ID is not configured".to_owned())?;
        let temp_dir = std::env::var_os("PROCTORING_TRANSCRIPTION_TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        Self::from_paths(executable, model, model_id, temp_dir)
    }

    /// Construct and validate a backend from pinned local artifacts. The
    /// computed model digest is included in every result.
    pub fn from_paths(
        executable: PathBuf,
        model: PathBuf,
        model_id: impl Into<String>,
        temp_dir: PathBuf,
    ) -> Result<Self, String> {
        let model_id = model_id.into();
        if model_id.trim().is_empty() || model_id.len() > 128 {
            return Err("transcription model ID must contain 1 to 128 bytes".into());
        }
        let model_sha256 = hash_model(&model)?;
        let version_bytes = run_bounded_command(&executable, &["--version"], DISCOVERY_DEADLINE)?;
        let runtime_version = String::from_utf8_lossy(&version_bytes)
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned();
        if runtime_version.is_empty() || runtime_version.len() > 128 {
            return Err("whisper.cpp did not report a valid runtime version".into());
        }
        fs::create_dir_all(&temp_dir)
            .map_err(|_| "transcription temporary directory is unavailable".to_owned())?;
        let metadata = fs::metadata(&temp_dir)
            .map_err(|_| "transcription temporary directory is unavailable".to_owned())?;
        if !metadata.is_dir() {
            return Err("transcription temporary path is not a directory".into());
        }
        Ok(Self {
            executable,
            model,
            model_id,
            model_sha256,
            runtime_version,
            temp_dir,
        })
    }

    fn provenance(&self) -> TranscriptProvenance {
        TranscriptProvenance {
            component_id: "proctoring.native.transcription.whisper-cpp",
            component_version: Some(self.runtime_version.clone()),
            model_id: self.model_id.clone(),
            model_sha256: self.model_sha256.clone(),
            configuration: "mono-pcm-s16le-16000;max_duration=30s;threads=2;word_timestamps",
        }
    }

    /// Stable identifiers for queue keys and persisted analysis provenance.
    pub fn model_id(&self) -> &str {
        &self.model_id
    }

    pub fn model_sha256(&self) -> &str {
        &self.model_sha256
    }

    pub fn runtime_version(&self) -> &str {
        &self.runtime_version
    }
}

impl NativeTranscriptionBackend for WhisperCppBackend {
    fn availability(&self) -> TranscriptionAvailability {
        if self.executable.is_file() && self.model.is_file() {
            TranscriptionAvailability::Available
        } else {
            TranscriptionAvailability::Unavailable(
                "configured whisper.cpp runtime or model is no longer available".into(),
            )
        }
    }

    fn transcribe(&self, request: TranscriptionRequest<'_>) -> TranscriptionOutput {
        let provenance = self.provenance();
        if let Err(reason) = validate_request(&request) {
            return empty_output(request, TranscriptStatus::Failed, reason, provenance);
        }
        let _guard = match PROCESS_SLOT.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) => {
                return empty_output(
                    request,
                    TranscriptStatus::Unavailable,
                    "another transcription is using the bounded native worker".into(),
                    provenance,
                );
            }
            Err(TryLockError::Poisoned(_)) => {
                return empty_output(
                    request,
                    TranscriptStatus::Failed,
                    "transcription worker state is unavailable".into(),
                    provenance,
                );
            }
        };
        self.transcribe_locked(request, provenance)
    }
}

impl WhisperCppBackend {
    fn transcribe_locked(
        &self,
        request: TranscriptionRequest<'_>,
        provenance: TranscriptProvenance,
    ) -> TranscriptionOutput {
        let wav_path = match TempWav::create(&self.temp_dir, request.audio_wav) {
            Ok(path) => path,
            Err(reason) => {
                return empty_output(request, TranscriptStatus::Failed, reason, provenance);
            }
        };
        let mut child = match Command::new(&self.executable)
            .arg("-m")
            .arg(&self.model)
            .arg("-f")
            .arg(&wav_path.0)
            .arg("-t")
            .arg("2")
            .arg("-ml")
            .arg("1")
            .arg("-np")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(_) => {
                return empty_output(
                    request,
                    TranscriptStatus::Unavailable,
                    "whisper.cpp could not be started".into(),
                    provenance,
                );
            }
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return empty_output(
                request,
                TranscriptStatus::Failed,
                "whisper.cpp output stream could not be opened".into(),
                provenance,
            );
        };
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let reader = thread::Builder::new()
            .name("proctoring-whisper-output".into())
            .spawn(move || {
                let mut stdout = stdout;
                let mut output = Vec::with_capacity(16 * 1024);
                let mut buffer = [0_u8; 4096];
                let mut overflow = false;
                loop {
                    match stdout.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(count) => {
                            let available = MAX_STDOUT_BYTES.saturating_sub(output.len());
                            let keep = count.min(available);
                            output.extend_from_slice(&buffer[..keep]);
                            overflow |= keep != count;
                        }
                        Err(_) => break,
                    }
                }
                let _ = tx.send((output, overflow));
            });
        let Ok(reader) = reader else {
            let _ = child.kill();
            let _ = child.wait();
            return empty_output(
                request,
                TranscriptStatus::Failed,
                "whisper.cpp output worker could not be started".into(),
                provenance,
            );
        };

        let started = Instant::now();
        let exit = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status.success()),
                Ok(None) if started.elapsed() < PROCESS_DEADLINE => thread::sleep(POLL_INTERVAL),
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
        let reader_joined = reader.join().is_ok();
        if !reader_joined {
            return empty_output(
                request,
                TranscriptStatus::Failed,
                "whisper.cpp output worker stopped unexpectedly".into(),
                provenance,
            );
        }
        let Ok((stdout, overflow)) = rx.recv() else {
            return empty_output(
                request,
                TranscriptStatus::Failed,
                "whisper.cpp output could not be collected".into(),
                provenance,
            );
        };
        if exit.is_none() {
            return empty_output(
                request,
                TranscriptStatus::Failed,
                "whisper.cpp exceeded the 45-second processing deadline".into(),
                provenance,
            );
        }
        if exit != Some(true) {
            return empty_output(
                request,
                TranscriptStatus::Failed,
                "whisper.cpp reported a processing failure".into(),
                provenance,
            );
        }
        match parse_cli_output(
            &stdout,
            request.started_at_ns,
            request.ended_at_ns,
            overflow,
        ) {
            Ok(parsed) => {
                let text = parsed
                    .words
                    .iter()
                    .map(|word| word.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                let partial = overflow || parsed.partial;
                let reason = match (overflow, parsed.partial) {
                    (true, true) => Some(
                        "whisper.cpp output and transcript exceeded configured bounds; valid prefix retained".into(),
                    ),
                    (true, false) => Some(
                        "whisper.cpp output exceeded the configured size limit; valid prefix retained".into(),
                    ),
                    (false, true) => Some(
                        "transcript exceeded configured result bounds; valid prefix retained".into(),
                    ),
                    (false, false) => None,
                };
                TranscriptionOutput {
                    source_id: request.source_id.to_owned(),
                    started_at_ns: request.started_at_ns,
                    ended_at_ns: request.ended_at_ns,
                    status: if partial {
                        TranscriptStatus::Partial
                    } else {
                        TranscriptStatus::Complete
                    },
                    text,
                    words: parsed.words,
                    provenance,
                    reason,
                }
            }
            Err(reason) => empty_output(request, TranscriptStatus::Failed, reason, provenance),
        }
    }
}

fn validate_request(request: &TranscriptionRequest<'_>) -> Result<(), String> {
    if request.source_id.is_empty() || request.source_id.len() > 128 {
        return Err("transcription source identifier is invalid".into());
    }
    let duration = request.ended_at_ns.saturating_sub(request.started_at_ns);
    if request.started_at_ns == 0 || request.ended_at_ns <= request.started_at_ns {
        return Err("transcription timeline interval is invalid".into());
    }
    if duration > MAX_AUDIO_NS {
        return Err("transcription audio interval exceeds 30 seconds".into());
    }
    let wav_duration = validate_wav(request.audio_wav)?;
    if wav_duration.abs_diff(duration) > Duration::from_millis(200).as_nanos() as u64 {
        return Err("WAV duration does not match its recording timeline interval".into());
    }
    Ok(())
}

fn validate_wav(wav: &[u8]) -> Result<u64, String> {
    if wav.len() < 44 || wav.len() > MAX_WAV_BYTES || &wav[..4] != b"RIFF" || &wav[8..12] != b"WAVE"
    {
        return Err("transcription input must be a bounded RIFF/WAVE PCM file".into());
    }
    let riff_end = u32::from_le_bytes(wav[4..8].try_into().expect("four-byte field")) as usize + 8;
    if riff_end != wav.len() {
        return Err("WAV RIFF length does not match the supplied input".into());
    }
    let mut offset = 12_usize;
    let mut format = None;
    let mut data_bytes = None;
    while offset + 8 <= riff_end {
        let chunk_id = &wav[offset..offset + 4];
        let chunk_size = u32::from_le_bytes(
            wav[offset + 4..offset + 8]
                .try_into()
                .expect("four-byte field"),
        ) as usize;
        let body_start = offset + 8;
        let body_end = body_start
            .checked_add(chunk_size)
            .filter(|end| *end <= riff_end)
            .ok_or_else(|| "WAV chunk extends beyond the supplied input".to_owned())?;
        if chunk_id == b"fmt " {
            if chunk_size < 16 {
                return Err("WAV format header is incomplete".into());
            }
            format = Some((
                u16::from_le_bytes(wav[body_start..body_start + 2].try_into().unwrap()),
                u16::from_le_bytes(wav[body_start + 2..body_start + 4].try_into().unwrap()),
                u32::from_le_bytes(wav[body_start + 4..body_start + 8].try_into().unwrap()),
                u32::from_le_bytes(wav[body_start + 8..body_start + 12].try_into().unwrap()),
                u16::from_le_bytes(wav[body_start + 12..body_start + 14].try_into().unwrap()),
                u16::from_le_bytes(wav[body_start + 14..body_start + 16].try_into().unwrap()),
            ));
        } else if chunk_id == b"data" {
            data_bytes = Some(chunk_size);
        }
        offset = body_end + (chunk_size & 1);
    }
    let Some((encoding, channels, sample_rate, byte_rate, block_align, bits)) = format else {
        return Err("WAV format chunk is missing".into());
    };
    let data_bytes = data_bytes.ok_or_else(|| "WAV data chunk is missing".to_owned())?;
    if encoding != 1
        || channels != 1
        || sample_rate != 16_000
        || byte_rate != 32_000
        || block_align != 2
        || bits != 16
        || data_bytes == 0
        || data_bytes % 2 != 0
    {
        return Err("WAV must be mono, 16 kHz, signed 16-bit PCM".into());
    }
    let duration_ns = (data_bytes as u64)
        .checked_mul(1_000_000_000)
        .and_then(|value| value.checked_div(32_000))
        .ok_or_else(|| "WAV duration is invalid".to_owned())?;
    if duration_ns == 0 || duration_ns > MAX_AUDIO_NS {
        return Err("WAV duration must be between 0 and 30 seconds".into());
    }
    Ok(duration_ns)
}

fn parse_cli_output(
    output: &[u8],
    timeline_start_ns: u64,
    timeline_end_ns: u64,
    output_truncated: bool,
) -> Result<ParsedCliOutput, String> {
    let (mut text, incomplete_utf8_tail) = match std::str::from_utf8(output) {
        Ok(text) => (text, false),
        Err(error) if output_truncated && error.error_len().is_none() => (
            std::str::from_utf8(&output[..error.valid_up_to()])
                .map_err(|_| "whisper.cpp returned non-UTF-8 output".to_owned())?,
            true,
        ),
        Err(_) => return Err("whisper.cpp returned non-UTF-8 output".into()),
    };
    // The reader deliberately drains excess output but retains only a prefix.
    // When that prefix ends mid-line, discard the unterminated final segment
    // rather than reporting model text that may have been clipped in flight.
    if output_truncated && !text.ends_with('\n') {
        text = text.rsplit_once('\n').map_or("", |(complete, _)| complete);
    }
    let mut words = Vec::new();
    let mut transcript_bytes = 0_usize;
    let mut partial = output_truncated || incomplete_utf8_tail;
    for line in text.lines() {
        let Some((bounds, body)) = line
            .trim()
            .strip_prefix('[')
            .and_then(|rest| rest.split_once(']'))
        else {
            continue;
        };
        let Some((start, end)) = bounds.split_once(" --> ") else {
            continue;
        };
        let start_ns = parse_timestamp_ns(start)?;
        let end_ns = parse_timestamp_ns(end)?;
        let word = body.trim();
        if word.is_empty() {
            continue;
        }
        if word.len() > MAX_SEGMENT_TEXT_BYTES {
            partial = true;
            break;
        }
        if start_ns >= end_ns || end_ns > timeline_end_ns.saturating_sub(timeline_start_ns) {
            return Err("whisper.cpp returned a timestamp outside the audio interval".into());
        }
        transcript_bytes =
            transcript_bytes.saturating_add(word.len() + usize::from(!words.is_empty()));
        if transcript_bytes > MAX_TRANSCRIPT_BYTES || words.len() >= MAX_SEGMENTS {
            partial = true;
            break;
        }
        words.push(TranscriptWord {
            text: word.to_owned(),
            started_at_ns: timeline_start_ns.saturating_add(start_ns),
            ended_at_ns: timeline_start_ns.saturating_add(end_ns),
        });
    }
    Ok(ParsedCliOutput { words, partial })
}

fn parse_timestamp_ns(timestamp: &str) -> Result<u64, String> {
    let parts = timestamp.split(':').collect::<Vec<_>>();
    if parts.len() != 3 {
        return Err("whisper.cpp returned an invalid timestamp".into());
    }
    let hours = parts[0]
        .parse::<u64>()
        .map_err(|_| "whisper.cpp returned an invalid timestamp".to_owned())?;
    let minutes = parts[1]
        .parse::<u64>()
        .map_err(|_| "whisper.cpp returned an invalid timestamp".to_owned())?;
    let seconds = parts[2]
        .split_once('.')
        .ok_or_else(|| "whisper.cpp returned an invalid timestamp".to_owned())?;
    let whole_seconds = seconds
        .0
        .parse::<u64>()
        .map_err(|_| "whisper.cpp returned an invalid timestamp".to_owned())?;
    if minutes >= 60 || whole_seconds >= 60 || seconds.1.len() != 3 {
        return Err("whisper.cpp returned an invalid timestamp".into());
    }
    let millis = seconds
        .1
        .parse::<u64>()
        .map_err(|_| "whisper.cpp returned an invalid timestamp".to_owned())?;
    if millis >= 1_000 {
        return Err("whisper.cpp returned an invalid timestamp".into());
    }
    Ok(hours
        .saturating_mul(3_600)
        .saturating_add(minutes.saturating_mul(60))
        .saturating_add(whole_seconds)
        .saturating_mul(1_000_000_000)
        .saturating_add(millis.saturating_mul(1_000_000)))
}

fn hash_model(model: &Path) -> Result<String, String> {
    let mut file =
        File::open(model).map_err(|_| "transcription model file is unavailable".to_owned())?;
    let size = file
        .metadata()
        .map_err(|_| "transcription model metadata is unavailable".to_owned())?
        .len();
    if size == 0 || size > MAX_MODEL_BYTES {
        return Err("transcription model size is outside the supported bound".into());
    }
    let mut hash = Sha256::new();
    let mut limited = (&mut file).take(size);
    let mut buffer = [0_u8; 256 * 1024];
    let mut total = 0_u64;
    loop {
        let count = limited
            .read(&mut buffer)
            .map_err(|_| "transcription model could not be read".to_owned())?;
        if count == 0 {
            break;
        }
        total += count as u64;
        hash.update(&buffer[..count]);
    }
    drop(limited);
    if total != size
        || file
            .metadata()
            .map_err(|_| "transcription model metadata is unavailable".to_owned())?
            .len()
            != size
    {
        return Err("transcription model changed while its digest was computed".into());
    }
    Ok(hex_digest(hash.finalize().as_slice()))
}

fn run_bounded_command(
    executable: &Path,
    args: &[&str],
    deadline: Duration,
) -> Result<Vec<u8>, String> {
    let mut child = Command::new(executable)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "configured whisper.cpp runtime is unavailable".to_owned())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "whisper.cpp output stream could not be opened".to_owned())?;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let reader = thread::Builder::new()
        .name("proctoring-whisper-discovery".into())
        .spawn(move || {
            let mut stdout = stdout;
            let mut output = Vec::with_capacity(1024);
            let mut limited = (&mut stdout).take(MAX_STDOUT_BYTES as u64 + 1);
            let result = limited.read_to_end(&mut output);
            let _ = tx.send((output, result.is_ok()));
        })
        .map_err(|_| {
            let _ = child.kill();
            let _ = child.wait();
            "whisper.cpp discovery worker could not be started".to_owned()
        })?;
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status.success()),
            Ok(None) if started.elapsed() < deadline => thread::sleep(POLL_INTERVAL),
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    if reader.join().is_err() {
        return Err("whisper.cpp discovery output worker failed".into());
    }
    let (output, readable) = rx
        .recv()
        .map_err(|_| "whisper.cpp discovery output could not be collected".to_owned())?;
    if status != Some(true) || !readable || output.len() > MAX_STDOUT_BYTES {
        return Err("whisper.cpp discovery did not complete within its bounds".into());
    }
    Ok(output)
}

struct TempWav(PathBuf);

impl TempWav {
    fn create(directory: &Path, bytes: &[u8]) -> Result<Self, String> {
        for _ in 0..8 {
            let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = directory.join(format!(
                "proctoring-transcript-{}-{sequence}.wav",
                std::process::id()
            ));
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&path) {
                Ok(mut file) => {
                    if file.write_all(bytes).is_err() {
                        let _ = fs::remove_file(&path);
                        return Err("transcription audio could not be staged".into());
                    }
                    return Ok(Self(path));
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return Err("transcription temporary storage is unavailable".into()),
            }
        }
        Err("transcription temporary file could not be allocated".into())
    }
}

impl Drop for TempWav {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn empty_provenance() -> TranscriptProvenance {
    TranscriptProvenance {
        component_id: "proctoring.native.transcription.whisper-cpp",
        component_version: None,
        model_id: "unavailable".into(),
        model_sha256: String::new(),
        configuration: "mono-pcm-s16le-16000;max_duration=30s;threads=2;word_timestamps",
    }
}

fn empty_output(
    request: TranscriptionRequest<'_>,
    status: TranscriptStatus,
    reason: String,
    provenance: TranscriptProvenance,
) -> TranscriptionOutput {
    TranscriptionOutput {
        source_id: request.source_id.to_owned(),
        started_at_ns: request.started_at_ns,
        ended_at_ns: request.ended_at_ns,
        status,
        text: String::new(),
        words: Vec::new(),
        provenance,
        reason: Some(reason),
    }
}

fn hex_digest(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "proctoring-transcription-test-{label}-{}-{}",
            std::process::id(),
            TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ))
    }

    fn wav(duration_ms: u32) -> Vec<u8> {
        let samples = duration_ms as usize * 16;
        let data_bytes = (samples * 2) as u32;
        let mut bytes = Vec::with_capacity(44 + data_bytes as usize);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16_u32.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.extend_from_slice(&16_000_u32.to_le_bytes());
        bytes.extend_from_slice(&32_000_u32.to_le_bytes());
        bytes.extend_from_slice(&2_u16.to_le_bytes());
        bytes.extend_from_slice(&16_u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_bytes.to_le_bytes());
        bytes.resize(44 + data_bytes as usize, 0);
        bytes
    }

    fn request<'a>(audio_wav: &'a [u8]) -> TranscriptionRequest<'a> {
        TranscriptionRequest {
            source_id: "audio:microphone:selected",
            started_at_ns: 3_000_000_000,
            ended_at_ns: 4_000_000_000,
            audio_wav,
        }
    }

    #[test]
    fn validates_and_bounds_mono_pcm_wav_and_timeline() {
        let audio = wav(1000);
        assert_eq!(validate_wav(&audio).unwrap(), 1_000_000_000);
        assert!(validate_request(&request(&audio)).is_ok());
        assert!(validate_wav(&wav(30_001)).is_err());
        assert!(validate_wav(b"not audio").is_err());
        let mut mismatch = request(&audio);
        mismatch.ended_at_ns += 400_000_000;
        assert!(validate_request(&mismatch).is_err());
    }

    #[test]
    fn parses_word_timestamps_and_adds_session_timeline_offset() {
        let output =
            b"[00:00:00.100 --> 00:00:00.350] Hello\n[00:00:00.400 --> 00:00:00.800] world.\n";
        let parsed = parse_cli_output(output, 5_000_000_000, 6_000_000_000, false).unwrap();
        assert!(!parsed.partial);
        let words = parsed.words;
        assert_eq!(words.len(), 2);
        assert_eq!(words[0].started_at_ns, 5_100_000_000);
        assert_eq!(words[1].ended_at_ns, 5_800_000_000);
        assert!(
            parse_cli_output(
                b"[00:00:01.000 --> 00:00:01.100] outside\n",
                5_000_000_000,
                6_000_000_000,
                false,
            )
            .is_err()
        );
    }

    #[test]
    fn transcript_result_bound_preserves_a_valid_prefix_as_partial() {
        let segment = "x".repeat(MAX_SEGMENT_TEXT_BYTES);
        let output = (0..10)
            .map(|_| format!("[00:00:00.000 --> 00:00:00.100] {segment}\n"))
            .collect::<String>();
        let parsed =
            parse_cli_output(output.as_bytes(), 5_000_000_000, 6_000_000_000, false).unwrap();
        assert!(parsed.partial);
        assert!(!parsed.words.is_empty());
        assert!(parsed.words.len() < 10);
        assert!(
            parsed
                .words
                .iter()
                .all(|word| word.text.len() == segment.len())
        );

        let segment_limit_output = (0..=MAX_SEGMENTS)
            .map(|_| "[00:00:00.000 --> 00:00:00.001] x\n")
            .collect::<String>();
        let parsed = parse_cli_output(
            segment_limit_output.as_bytes(),
            5_000_000_000,
            6_000_000_000,
            false,
        )
        .unwrap();
        assert!(parsed.partial);
        assert_eq!(parsed.words.len(), MAX_SEGMENTS);
    }

    #[test]
    fn truncated_cli_output_keeps_only_complete_lines_and_tolerates_cut_utf8_tail() {
        let complete =
            b"[00:00:00.000 --> 00:00:00.100] valid\n[00:00:00.200 --> 00:00:00.300] clipped";
        let parsed = parse_cli_output(complete, 5_000_000_000, 6_000_000_000, true).unwrap();
        assert!(parsed.partial);
        assert_eq!(parsed.words.len(), 1);
        assert_eq!(parsed.words[0].text, "valid");

        let mut cut_utf8 = b"[00:00:00.000 --> 00:00:00.100] valid\n".to_vec();
        cut_utf8.extend_from_slice(b"[00:00:00.200 --> 00:00:00.300] caf\xc3");
        let parsed = parse_cli_output(&cut_utf8, 5_000_000_000, 6_000_000_000, true).unwrap();
        assert!(parsed.partial);
        assert_eq!(parsed.words.len(), 1);

        cut_utf8.push(0xff);
        assert!(parse_cli_output(&cut_utf8, 5_000_000_000, 6_000_000_000, true).is_err());
    }

    #[test]
    fn absent_backend_returns_explicit_unavailable_state() {
        let backend = UnavailableTranscriptionBackend::new("model is not configured");
        let audio = wav(1000);
        let result = backend.transcribe(request(&audio));
        assert_eq!(result.status, TranscriptStatus::Unavailable);
        assert!(result.text.is_empty());
        assert_eq!(result.reason.as_deref(), Some("model is not configured"));
    }

    #[cfg(unix)]
    #[test]
    fn fake_whisper_cli_emits_bounded_provenance_and_timed_words() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("fake-cli");
        fs::create_dir_all(&dir).unwrap();
        let executable = dir.join("whisper-cli");
        let model = dir.join("model.bin");
        fs::write(&model, b"synthetic model artifact for tests").unwrap();
        fs::write(
            &executable,
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'whisper.cpp version: test-1'; exit 0; fi\nprintf '[00:00:00.100 --> 00:00:00.300] hello\\n[00:00:00.400 --> 00:00:00.900] world\\n'\n",
        )
        .unwrap();
        let mut permissions = fs::metadata(&executable).unwrap().permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(&executable, permissions).unwrap();
        let backend = WhisperCppBackend::from_paths(
            executable.clone(),
            model.clone(),
            "synthetic-test-model",
            dir.clone(),
        )
        .unwrap();
        let audio = wav(1000);
        let result = backend.transcribe(request(&audio));
        assert_eq!(result.status, TranscriptStatus::Complete);
        assert_eq!(result.text, "hello world");
        assert_eq!(result.words.len(), 2);
        assert_eq!(result.words[0].started_at_ns, 3_100_000_000);
        assert_eq!(
            result.provenance.component_version.as_deref(),
            Some("whisper.cpp version: test-1")
        );
        assert_eq!(result.provenance.model_id, "synthetic-test-model");
        assert_eq!(result.provenance.model_sha256.len(), 64);
        assert!(!fs::read_dir(&dir).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".wav")
        }));

        fs::write(
            &executable,
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'whisper.cpp version: test-1'; exit 0; fi\nprintf '[00:00:00.100 --> 00:00:00.300] retained\\n'; head -c 600000 /dev/zero | tr '\\000' x\n",
        )
        .unwrap();
        let bounded_backend =
            WhisperCppBackend::from_paths(executable, model, "synthetic-test-model", dir.clone())
                .unwrap();
        let oversized_output = bounded_backend.transcribe(request(&audio));
        assert_eq!(oversized_output.status, TranscriptStatus::Partial);
        assert_eq!(oversized_output.text, "retained");
        assert_eq!(
            oversized_output.reason.as_deref(),
            Some(
                "whisper.cpp output and transcript exceeded configured bounds; valid prefix retained"
            )
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn model_digest_is_stable_for_synthetic_fixture() {
        let dir = temp_dir("digest");
        fs::create_dir_all(&dir).unwrap();
        let model = dir.join("model.bin");
        fs::write(&model, b"test model").unwrap();
        assert_eq!(hash_model(&model).unwrap().len(), 64);
        let _ = fs::remove_dir_all(dir);
    }
}
