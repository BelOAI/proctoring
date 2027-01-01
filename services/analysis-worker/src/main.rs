mod audio_decode;
mod recovery;
mod timing;

#[cfg(feature = "native-speech-onnx")]
use proctoring_analysis_runtime::speech_overlap::OnnxSpeechOverlapBackend;
use proctoring_analysis_runtime::speech_overlap::{
    NativeSpeechOverlapBackend, SpeechOverlapAvailability, SpeechOverlapObservation,
    SpeechOverlapRequest, SpeechOverlapStatus, UnavailableSpeechOverlapBackend,
};
use proctoring_analysis_runtime::transcription::{
    NativeTranscriptionBackend, TranscriptStatus as RuntimeTranscriptStatus, TranscriptionRequest,
    WhisperCppBackend,
};
use proctoring_contracts::{
    AnalysisProvenance, AutomatedFinding, AutomatedFindingCreate, AutomatedFindingPage,
    CoveragePage, CoverageRange, CoverageState, FindingSeverity, FindingStatus, PlaybackItem,
    PlaybackPage, RetentionStatus, TranscriptPage, TranscriptSegment, TranscriptSegmentCreate,
    TranscriptStatus,
};
use reqwest::blocking::{Client, Response};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;
use zeroize::Zeroizing;

const MAX_MEDIA_BYTES: u64 = 256 * 1024 * 1024;
const MAX_WAV_BYTES: u64 = 1_000_128;
const MAX_API_RESPONSE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_SESSION_OBJECTS: usize = 100_000;
const MAX_SESSION_COVERAGE_RANGES: usize = 100_000;
const MAX_SESSION_TRANSCRIPTS: usize = 100_000;
const MAX_SESSION_FINDINGS: usize = 100_000;
const MAX_WINDOW_MS: i64 = 30_000;
const MAX_WINDOWS_PER_OBJECT: usize = 10_000;
const MAX_EXTRACTION_ATTEMPTS: u32 = 3;
const SIGNED_URL_MIN_REMAINING_SECS: i64 = 30;
const PAGE_SIZE: u16 = 1;
const API_ATTEMPTS: usize = 4;
const API_RETRY_BASE: Duration = Duration::from_millis(250);
const API_RETRY_MAX: Duration = Duration::from_secs(5);
const ANALYZER_COMPONENT: &str = "proctoring.analysis-worker.audio-extraction";
const ANALYZER_CONFIG: &str = "libav-mono-s16le-16000;window=30s;pipeline=1";
const LEASE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
const LEASE_SAFETY_MARGIN_SECS: i64 = 30;

struct Config {
    api_base: String,
    token: Option<Zeroizing<String>>,
    session_id: Option<Uuid>,
    worker_mode: bool,
    worker_secret: Option<Zeroizing<String>>,
    state_dir: PathBuf,
    temp_dir: PathBuf,
}

impl Config {
    fn from_env() -> Result<Self, String> {
        let api_base = env::var("PROCTORING_API_BASE")
            .map_err(|_| "PROCTORING_API_BASE is required".to_owned())?;
        let worker_mode = match env::var("PROCTORING_ANALYSIS_WORKER_MODE") {
            Ok(value) if value.eq_ignore_ascii_case("queue") => true,
            Ok(value) if value.is_empty() || value.eq_ignore_ascii_case("single-session") => false,
            Ok(_) => {
                return Err(
                    "PROCTORING_ANALYSIS_WORKER_MODE must be queue or single-session".into(),
                );
            }
            Err(env::VarError::NotPresent) => false,
            Err(_) => return Err("PROCTORING_ANALYSIS_WORKER_MODE could not be read".into()),
        };
        let token = env::var("PROCTORING_ANALYSIS_TOKEN")
            .ok()
            .map(Zeroizing::new);
        let session_id = env::var("PROCTORING_SESSION_ID")
            .ok()
            .map(|value| {
                value
                    .parse::<Uuid>()
                    .map_err(|_| "PROCTORING_SESSION_ID must be a UUID".to_owned())
            })
            .transpose()?;
        let worker_secret = env::var("ANALYSIS_WORKER_SECRET").ok().map(Zeroizing::new);
        if worker_mode {
            if worker_secret.as_ref().is_none_or(|value| {
                value.len() < 32
                    || value
                        .bytes()
                        .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
            }) {
                return Err(
                    "ANALYSIS_WORKER_SECRET must be at least 32 bytes in queue mode".into(),
                );
            }
        } else if session_id.is_none() || token.is_none() {
            return Err("PROCTORING_SESSION_ID and PROCTORING_ANALYSIS_TOKEN are required outside queue mode".into());
        }
        let state_dir = env::var_os("PROCTORING_WORKER_STATE_DIR")
            .or_else(|| env::var_os("PROCTORING_ANALYZER_STATE_DIR"))
            .map(PathBuf::from)
            .ok_or_else(|| "PROCTORING_WORKER_STATE_DIR is required".to_owned())?;
        let temp_dir = env::var_os("PROCTORING_TRANSCRIPTION_TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| state_dir.join("tmp"));
        if token.as_ref().is_some_and(|value| {
            value.trim().is_empty()
                || value
                    .bytes()
                    .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
        }) || api_base.trim().is_empty()
        {
            return Err(
                "API base must be non-empty and a supplied analysis token must be valid".into(),
            );
        }
        validate_base(&api_base)?;
        fs::create_dir_all(&state_dir)
            .map_err(|_| "Analyzer state directory is unavailable".to_owned())?;
        fs::create_dir_all(&temp_dir)
            .map_err(|_| "Analyzer temporary directory is unavailable".to_owned())?;
        set_private_dir(&state_dir)?;
        set_private_dir(&temp_dir)?;
        Ok(Self {
            api_base: api_base.trim_end_matches('/').to_owned(),
            token,
            session_id,
            worker_mode,
            worker_secret,
            state_dir,
            temp_dir,
        })
    }
}

fn validate_base(value: &str) -> Result<(), String> {
    if has_userinfo_delimiter(value) {
        return Err("API base URL must not contain user information".into());
    }
    let url = reqwest::Url::parse(value).map_err(|_| "API base URL is invalid".to_owned())?;
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "::1"));
    if url.host().is_none()
        || (url.scheme() != "https" && !(loopback && url.scheme() == "http"))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("API base must use HTTPS except for loopback development".into());
    }
    Ok(())
}

fn set_private_dir(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|_| "Could not restrict analyzer directory permissions".to_owned())?;
    }
    Ok(())
}

fn has_userinfo_delimiter(value: &str) -> bool {
    value
        .split_once("://")
        .and_then(|(_, remainder)| remainder.split(['/', '?', '#']).next())
        .is_none_or(|authority| authority.contains('@'))
}

struct Api {
    root: String,
    token: Arc<Mutex<Zeroizing<String>>>,
    client: Client,
    heartbeat: Option<HeartbeatController>,
}

struct HeartbeatController {
    stop: mpsc::Sender<()>,
    join: Option<JoinHandle<()>>,
    error: Arc<Mutex<Option<String>>>,
}

impl Drop for HeartbeatController {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Api {
    fn new(config: &Config, token: &str, lease: Option<QueueLease>) -> Result<Self, String> {
        let client = Client::builder()
            .timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| "Could not initialize bounded API client".to_owned())?;
        let token = Arc::new(Mutex::new(Zeroizing::new(token.to_owned())));
        let heartbeat = if let Some(lease) = lease.clone() {
            let error = Arc::new(Mutex::new(None));
            let (stop, stop_rx) = mpsc::channel();
            let heartbeat_token = token.clone();
            let heartbeat_error = error.clone();
            let join = thread::Builder::new()
                .name("analysis-lease-heartbeat".into())
                .spawn(move || heartbeat_loop(lease, heartbeat_token, heartbeat_error, stop_rx))
                .map_err(|_| "Could not start analysis lease heartbeat".to_owned())?;
            Some(HeartbeatController {
                stop,
                join: Some(join),
                error,
            })
        } else {
            None
        };
        Ok(Self {
            root: format!("{}/v1", config.api_base),
            token,
            client,
            heartbeat,
        })
    }

    fn url(&self, path: &str) -> String {
        if path.starts_with("/internal/v1/analysis/") {
            format!(
                "{}{}",
                self.root.strip_suffix("/v1").expect("versioned API root"),
                path
            )
        } else {
            format!("{}{}", self.root, path)
        }
    }

    fn get_json<T: for<'de> Deserialize<'de>>(&self, path: &str) -> Result<T, String> {
        self.check_heartbeat()?;
        let url = self.url(path);
        let token = self
            .token
            .lock()
            .map_err(|_| "Worker credential state is unavailable".to_owned())?;
        let response = send_with_retry(|| self.client.get(&url).bearer_auth(token.as_str()))?;
        decode_response(response)
    }

    fn post_json<T: for<'de> Deserialize<'de>, B: Serialize>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, String> {
        self.check_heartbeat()?;
        let url = self.url(path);
        let token = self
            .token
            .lock()
            .map_err(|_| "Worker credential state is unavailable".to_owned())?;
        let response = send_with_retry(|| {
            self.client
                .post(&url)
                .bearer_auth(token.as_str())
                .json(body)
        })?;
        decode_response(response)
    }

    fn check_heartbeat(&self) -> Result<(), String> {
        if let Some(heartbeat) = &self.heartbeat {
            if let Some(error) = heartbeat
                .error
                .lock()
                .map_err(|_| "Worker lease state is unavailable".to_owned())?
                .as_ref()
            {
                return Err(error.clone());
            }
        }
        Ok(())
    }

    fn post_finding(
        &self,
        session: Uuid,
        body: &AutomatedFindingCreate,
    ) -> Result<AutomatedFinding, String> {
        self.post_json(&format!("/sessions/{session}/analysis/findings"), body)
    }
}

#[derive(Serialize)]
struct QueueIdentity {
    recovery_v1: bool,
    worker_id: Uuid,
}

#[derive(Deserialize)]
struct ClaimedJob {
    id: Uuid,
    session_id: Uuid,
    collection_id: Uuid,
    profile_version: i32,
    retention_deadline: i64,
    lease_expires_at: i64,
    task_credential: String,
}

#[derive(Deserialize)]
struct ClaimResponse {
    job: Option<ClaimedJob>,
}

#[derive(Deserialize)]
struct HeartbeatResponse {
    lease_expires_at: i64,
    task_credential: String,
}

#[derive(Serialize)]
struct FailureRequest {
    worker_id: Uuid,
    error_code: &'static str,
}

#[derive(Serialize)]
struct WorkerTaskRequest {
    worker_id: Uuid,
}

struct QueueClient {
    root: String,
    secret: Zeroizing<String>,
    worker_id: Uuid,
    client: Client,
}

impl QueueClient {
    fn new(config: &Config) -> Result<Self, String> {
        let secret = config
            .worker_secret
            .as_ref()
            .ok_or_else(|| "ANALYSIS_WORKER_SECRET is required".to_owned())?;
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| "Could not initialize bounded queue client".to_owned())?;
        Ok(Self {
            root: format!("{}/internal/v1/analysis", config.api_base),
            secret: Zeroizing::new(secret.to_string()),
            worker_id: Uuid::new_v4(),
            client,
        })
    }

    fn post<B: Serialize, T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, String> {
        let response = self
            .client
            .post(format!("{}{}", self.root, path))
            .bearer_auth(self.secret.as_str())
            .json(body)
            .send()
            .map_err(|_| "Analysis queue request failed".to_owned())?;
        decode_response(response)
    }

    fn claim(&self) -> Result<Option<ClaimedJob>, String> {
        let response: ClaimResponse = self.post(
            "/jobs/claim",
            &QueueIdentity {
                recovery_v1: true,
                worker_id: self.worker_id,
            },
        )?;
        Ok(response.job)
    }

    fn heartbeat(&self, job_id: Uuid, worker_id: Uuid) -> Result<HeartbeatResponse, String> {
        self.post(
            &format!("/jobs/{job_id}/heartbeat"),
            &WorkerTaskRequest { worker_id },
        )
    }

    fn complete(&self, job_id: Uuid) -> Result<(), String> {
        let _: serde_json::Value = self.post(
            &format!("/jobs/{job_id}/complete"),
            &WorkerTaskRequest {
                worker_id: self.worker_id,
            },
        )?;
        Ok(())
    }

    fn fail(&self, job_id: Uuid) -> Result<(), String> {
        let _: serde_json::Value = self.post(
            &format!("/jobs/{job_id}/fail"),
            &FailureRequest {
                worker_id: self.worker_id,
                error_code: "worker_processing_failed",
            },
        )?;
        Ok(())
    }
}

#[derive(Clone)]
struct QueueLease {
    client: Arc<QueueClient>,
    job_id: Uuid,
    worker_id: Uuid,
    heartbeat_path: PathBuf,
    lease_expires_at: Arc<AtomicI64>,
}

fn heartbeat_loop(
    lease: QueueLease,
    token: Arc<Mutex<Zeroizing<String>>>,
    error: Arc<Mutex<Option<String>>>,
    stop: mpsc::Receiver<()>,
) {
    loop {
        match stop.recv_timeout(LEASE_HEARTBEAT_INTERVAL) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        let result = (|| {
            // Hold the credential lock for the whole heartbeat round trip. The
            // server revokes the previous task token as it issues the next one.
            // API requests hold this same lock until their response is read.
            let mut current = token
                .lock()
                .map_err(|_| "Worker credential state is unavailable".to_owned())?;
            let renewed = lease.client.heartbeat(lease.job_id, lease.worker_id)?;
            if renewed.lease_expires_at <= now_seconds() {
                return Err("Analysis job lease expired".to_owned());
            }
            *current = Zeroizing::new(renewed.task_credential);
            lease
                .lease_expires_at
                .store(renewed.lease_expires_at, Ordering::Release);
            write_heartbeat(&lease.heartbeat_path)?;
            Ok::<(), String>(())
        })();
        if let Err(reason) = result {
            let expiry = lease.lease_expires_at.load(Ordering::Acquire);
            if now_seconds() >= expiry.saturating_sub(LEASE_SAFETY_MARGIN_SECS) {
                if let Ok(mut fatal) = error.lock() {
                    *fatal = Some(format!("Analysis job heartbeat failed: {reason}"));
                }
                return;
            }
            // The prior credential and lease are still valid. Retry promptly,
            // while preserving the safety margin before lease expiry.
            match stop.recv_timeout(Duration::from_secs(5)) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

/// Retry only safe reads and idempotent analysis writes. Server write
/// idempotency is keyed by the deterministic transcript/finding ID and exact
/// payload, so a response lost after commit can be replayed unchanged.
fn send_with_retry(
    mut request: impl FnMut() -> reqwest::blocking::RequestBuilder,
) -> Result<Response, String> {
    for attempt in 0..API_ATTEMPTS {
        match request().send() {
            Ok(response) if retryable_status(response.status()) && attempt + 1 < API_ATTEMPTS => {
                let retry_after = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.parse::<u64>().ok())
                    .map(Duration::from_secs);
                drop(response);
                thread::sleep(api_retry_delay(attempt, retry_after));
            }
            Ok(response) => return Ok(response),
            Err(_) if attempt + 1 < API_ATTEMPTS => {
                thread::sleep(api_retry_delay(attempt, None));
            }
            Err(_) => {
                return Err(
                    "API request failed after bounded retries; no token or signed URL was logged"
                        .into(),
                );
            }
        }
    }
    Err("API request failed after bounded retries; no token or signed URL was logged".into())
}

fn retryable_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 425 | 429) || status.is_server_error()
}

fn api_retry_delay(attempt: usize, retry_after: Option<Duration>) -> Duration {
    let factor = 1_u32 << attempt.min(4);
    let exponential = API_RETRY_BASE.saturating_mul(factor);
    let jitter = Duration::from_millis(u64::from(Uuid::new_v4().as_bytes()[0] % 151));
    let requested = retry_after.unwrap_or_default().min(API_RETRY_MAX);
    exponential
        .saturating_add(jitter)
        .max(requested)
        .min(API_RETRY_MAX)
}

fn decode_response<T: for<'de> Deserialize<'de>>(response: Response) -> Result<T, String> {
    if !response.status().is_success() {
        return Err(format!("API returned HTTP {}", response.status().as_u16()));
    }
    if response
        .content_length()
        .is_some_and(|size| size > MAX_API_RESPONSE_BYTES)
    {
        return Err("API response exceeds the configured size limit".into());
    }
    let mut bytes = Vec::new();
    response
        .take(MAX_API_RESPONSE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "API response could not be read".to_owned())?;
    if bytes.len() as u64 > MAX_API_RESPONSE_BYTES {
        return Err("API response exceeds the configured size limit".into());
    }
    serde_json::from_slice(&bytes).map_err(|_| "API returned an invalid response body".to_owned())
}

fn main() {
    let args = env::args().skip(1).collect::<Vec<_>>();
    if args.as_slice() == ["healthcheck"] {
        if let Err(error) = healthcheck() {
            eprintln!("analysis worker healthcheck failed: {error}");
            std::process::exit(1);
        }
        return;
    }
    if args.as_slice() == ["--self-test"] {
        if let Err(error) = self_test() {
            eprintln!("analysis worker self-test failed: {error}");
            std::process::exit(1);
        }
        return;
    }
    if let Err(error) = run() {
        eprintln!("analysis worker failed: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let config = Config::from_env()?;
    if config.worker_mode {
        return run_queue(&config);
    }
    let session = config
        .session_id
        .ok_or_else(|| "PROCTORING_SESSION_ID is required outside queue mode".to_owned())?;
    let token = config
        .token
        .as_ref()
        .ok_or_else(|| "PROCTORING_ANALYSIS_TOKEN is required outside queue mode")?;
    run_session(&config, session, token, None, 1)
}

fn run_queue(config: &Config) -> Result<(), String> {
    if env::var("ANALYSIS_WORKER_CONCURRENCY")
        .ok()
        .is_some_and(|value| value != "1")
    {
        return Err("ANALYSIS_WORKER_CONCURRENCY must be 1 for this worker build".into());
    }
    let client = Arc::new(QueueClient::new(config)?);
    let heartbeat_path = config.state_dir.join("worker-heartbeat");
    loop {
        write_heartbeat(&heartbeat_path)?;
        match client.claim() {
            Ok(Some(job)) => {
                if job.collection_id.is_nil()
                    || !matches!(job.profile_version, 1 | 2)
                    || job.retention_deadline <= now_seconds()
                    || job.lease_expires_at <= now_seconds()
                {
                    let _ = client.fail(job.id);
                    continue;
                }
                let lease = QueueLease {
                    client: client.clone(),
                    job_id: job.id,
                    worker_id: client.worker_id,
                    heartbeat_path: heartbeat_path.clone(),
                    lease_expires_at: Arc::new(AtomicI64::new(job.lease_expires_at)),
                };
                let result = run_session(
                    config,
                    job.session_id,
                    &job.task_credential,
                    Some(lease),
                    job.profile_version,
                );
                match result {
                    Ok(()) => {
                        if let Err(error) = client.complete(job.id) {
                            eprintln!(
                                "analysis job {} completion acknowledgement failed ({error}); lease recovery will retry",
                                job.id
                            );
                        }
                    }
                    Err(error) => {
                        eprintln!("analysis job {} failed ({error}); scheduling retry", job.id);
                        if let Err(queue_error) = client.fail(job.id) {
                            eprintln!(
                                "analysis job {} failure acknowledgement failed ({queue_error}); lease recovery will retry",
                                job.id
                            );
                        }
                    }
                }
            }
            Ok(None) => thread::sleep(Duration::from_secs(2)),
            Err(error) => {
                eprintln!("analysis queue unavailable ({error}); retrying");
                thread::sleep(Duration::from_secs(5));
            }
        }
    }
}

fn write_heartbeat(path: &Path) -> Result<(), String> {
    let timestamp = now_seconds().to_string();
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, timestamp)
        .map_err(|_| "Could not persist worker heartbeat".to_owned())?;
    fs::rename(&temporary, path).map_err(|_| "Could not finalize worker heartbeat".to_owned())
}

fn healthcheck() -> Result<(), String> {
    let state_dir = env::var_os("PROCTORING_WORKER_STATE_DIR")
        .or_else(|| env::var_os("PROCTORING_ANALYZER_STATE_DIR"))
        .map(PathBuf::from)
        .ok_or_else(|| "PROCTORING_WORKER_STATE_DIR is required".to_owned())?;
    let heartbeat = fs::read_to_string(state_dir.join("worker-heartbeat"))
        .map_err(|_| "Worker heartbeat is missing".to_owned())?;
    let timestamp = heartbeat
        .parse::<i64>()
        .map_err(|_| "Worker heartbeat is invalid".to_owned())?;
    if now_seconds().saturating_sub(timestamp) > 180 {
        return Err("Worker heartbeat is stale".into());
    }
    Ok(())
}

fn self_test() -> Result<(), String> {
    audio_decode::initialize()?;
    let fixture = env::var_os("PROCTORING_SELF_TEST_FIXTURE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/share/proctoring/test-fixtures/fmp4-audio.mp4"));
    if !audio_decode::has_audio(&fixture)? {
        return Err("native_decoder_fixture_has_no_audio".into());
    }
    let wav = audio_decode::extract_window(&fixture, 500, 300)?;
    wav_to_mono_s16le_16khz(&wav, true)?;
    // Exercise the same dynamic library loader and language file lookup as
    // recovery. The image can decode audio even if OCR packaging is broken.
    proctoring_analysis_runtime::ocr::TesseractOcrBackend::discover(&["eng"])?;
    let model_status = match WhisperCppBackend::discover() {
        Ok(backend)
            if matches!(
                backend.availability(),
                proctoring_analysis_runtime::transcription::TranscriptionAvailability::Available
            ) =>
        {
            "available"
        }
        _ => "model_unavailable",
    };
    let (libavcodec, libavformat) = audio_decode::versions();
    println!(
        "{{\"result\":\"pass\",\"audio_decode\":\"pass\",\"ocr_runtime\":\"pass\",\"model_status\":\"{model_status}\",\"libavcodec\":\"{libavcodec}\",\"libavformat\":\"{libavformat}\"}}"
    );
    Ok(())
}

fn run_session(
    config: &Config,
    session: Uuid,
    token: &str,
    lease: Option<QueueLease>,
    profile: i32,
) -> Result<(), String> {
    let _timings = timing::Report::start();
    let store = Store::open(config.state_dir.join(format!("session-{session}.sqlite3")))?;
    if store
        .retention_deadline()?
        .is_some_and(|deadline| now_seconds() >= deadline)
    {
        store.purge(session)?;
        println!("Session retention has ended; pending local transcript data was purged.");
        return Ok(());
    }
    let api = Api::new(config, token, lease)?;
    let retention: RetentionStatus = api.get_json(&format!("/sessions/{session}/retention"))?;
    if retention.session_id != session {
        return Err("Retention API returned a different session".into());
    }
    if retention.retained_deleted_at.is_some() || now_seconds() >= retention.retention_deadline {
        store.set_retention_deadline(retention.retention_deadline)?;
        store.purge(session)?;
        println!("Session retention has ended; pending local transcript data was purged.");
        return Ok(());
    }
    store.set_retention_deadline(retention.retention_deadline)?;
    if profile == 2 {
        audio_decode::initialize()?;
        recovery::run(&api, config, session, retention.retention_deadline)?;
    }
    let backend = match timing::measure("transcription_setup", WhisperCppBackend::discover) {
        Ok(backend)
            if matches!(
                backend.availability(),
                proctoring_analysis_runtime::transcription::TranscriptionAvailability::Available
            ) =>
        {
            Some(backend)
        }
        _ => None,
    };
    #[cfg(feature = "native-speech-onnx")]
    let speech_backend: Box<dyn NativeSpeechOverlapBackend> =
        match timing::measure("overlap_setup", OnnxSpeechOverlapBackend::discover) {
            Ok(backend) => Box::new(backend),
            Err(reason) => Box::new(UnavailableSpeechOverlapBackend::new(reason)),
        };
    #[cfg(not(feature = "native-speech-onnx"))]
    let speech_backend: Box<dyn NativeSpeechOverlapBackend> = Box::new(
        UnavailableSpeechOverlapBackend::new("native ONNX speech-overlap support is disabled"),
    );

    // Retried writes are sent before any new inference. Each payload was
    // committed locally before its first request and remains byte-for-byte
    // stable until the server confirms it.
    flush_pending(&api, &store, session, retention.retention_deadline)?;
    let existing = server_transcript_ids(&api, session)?;
    let existing_findings = server_finding_ids(&api, session)?;
    let coverage = server_coverage(&api, session)?;
    audio_decode::initialize()?;
    let (ffmpeg_version, ffprobe_version) = audio_decode::versions();
    let mut finding_count = existing_findings.len();
    let prepared = for_each_playback(&api, session, |item| {
        process_playback_item(
            &config,
            &api,
            &store,
            session,
            retention.retention_deadline,
            backend.as_ref(),
            speech_backend.as_ref(),
            &existing,
            &existing_findings,
            &mut finding_count,
            &coverage,
            &ffmpeg_version,
            &ffprobe_version,
            item,
        )
    })?;
    api.check_heartbeat()?;
    println!(
        "Analysis complete: {prepared} transcript windows prepared or confirmed; {finding_count} findings exist or were confirmed."
    );
    Ok(())
}

fn for_each_playback(
    api: &Api,
    session: Uuid,
    process: impl FnMut(PlaybackItem) -> Result<usize, String>,
) -> Result<usize, String> {
    walk_playback_pages(
        |after| {
            let cursor = after
                .map(|value| format!("&after_object_id={value}"))
                .unwrap_or_default();
            let endpoint = if api.heartbeat.is_some() {
                format!("/internal/v1/analysis/sessions/{session}/audio")
            } else {
                format!("/sessions/{session}/playback")
            };
            timing::measure("audio_page", || {
                api.get_json(&format!("{endpoint}?limit={PAGE_SIZE}{cursor}"))
            })
        },
        process,
    )
}

fn walk_playback_pages(
    mut fetch: impl FnMut(Option<Uuid>) -> Result<PlaybackPage, String>,
    mut process: impl FnMut(PlaybackItem) -> Result<usize, String>,
) -> Result<usize, String> {
    let mut object_count = 0usize;
    let mut transcript_count = 0usize;
    let mut after: Option<Uuid> = None;
    loop {
        let page = fetch(after)?;
        if page.items.len() > PAGE_SIZE as usize {
            return Err("Playback API exceeded the requested page size".into());
        }
        let page_last = page.items.last().map(|item| item.object_id);
        if page.next_object_id.is_some() && page.next_object_id != page_last {
            return Err("Playback API returned a non-advancing cursor".into());
        }
        if page.next_object_id.is_some() && page.next_object_id == after {
            return Err("Playback API returned a non-advancing cursor".into());
        }
        for item in page.items {
            object_count += 1;
            if object_count > MAX_SESSION_OBJECTS {
                return Err("Session playback exceeds the configured object limit".into());
            }
            // Process and download this item's fresh URL before requesting the
            // next one-object page; signed URLs are short lived.
            transcript_count = transcript_count.saturating_add(process(item)?);
            if transcript_count > MAX_SESSION_TRANSCRIPTS {
                return Err("Session transcription exceeds the configured window limit".into());
            }
        }
        match page.next_object_id {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    Ok(transcript_count)
}

fn process_playback_item(
    config: &Config,
    api: &Api,
    store: &Store,
    session: Uuid,
    retention_deadline: i64,
    backend: Option<&WhisperCppBackend>,
    speech_backend: &dyn NativeSpeechOverlapBackend,
    existing: &std::collections::HashSet<Uuid>,
    existing_findings: &std::collections::HashSet<Uuid>,
    finding_count: &mut usize,
    coverage: &[CoverageRange],
    ffmpeg_version: &str,
    ffprobe_version: &str,
    item: PlaybackItem,
) -> Result<usize, String> {
    if !is_audio_source(&item.source_id) {
        return Ok(0);
    }
    if item.ended_at_ms <= item.started_at_ms {
        return Ok(0);
    }
    let ranges = captured_intersections(coverage, &item);
    if ranges.is_empty() {
        return Ok(0);
    }
    if item.media_validation_status == "pending" {
        // Validation is asynchronous. Leave the object for the next run so a
        // later valid result can be transcribed without an immutable
        // unavailable transcript blocking it.
        return Ok(0);
    }
    if item.media_validation_status != "valid" {
        let count = emit_unavailable(
            api,
            store,
            session,
            retention_deadline,
            backend,
            existing,
            &item,
            &ranges,
            TranscriptStatus::Unavailable,
            &format!("media_validation_{}", item.media_validation_status),
            ffmpeg_version,
            ffprobe_version,
        )?;
        emit_overlap_without_audio(
            api,
            store,
            session,
            retention_deadline,
            existing_findings,
            finding_count,
            &item,
            &ranges,
            FindingStatus::Unavailable,
            &format!("media_validation_{}", item.media_validation_status),
            ffmpeg_version,
            ffprobe_version,
        )?;
        return Ok(count);
    }
    if item.size_bytes <= 0 || item.size_bytes as u64 > MAX_MEDIA_BYTES {
        let count = emit_unavailable(
            api,
            store,
            session,
            retention_deadline,
            backend,
            existing,
            &item,
            &ranges,
            TranscriptStatus::Unavailable,
            "media_size_limit",
            ffmpeg_version,
            ffprobe_version,
        )?;
        emit_overlap_without_audio(
            api,
            store,
            session,
            retention_deadline,
            existing_findings,
            finding_count,
            &item,
            &ranges,
            FindingStatus::Unavailable,
            "media_size_limit",
            ffmpeg_version,
            ffprobe_version,
        )?;
        return Ok(count);
    }
    let pipeline_key = extraction_pipeline_key(ffmpeg_version, ffprobe_version);
    if store.extraction_is_terminal(
        session,
        item.object_id,
        item.started_at_ms,
        item.ended_at_ms,
        &pipeline_key,
        "ffprobe_failed",
    )? {
        return Ok(0);
    }
    // Only the server can confirm a prior write. A partial pair still needs
    // the media, as does a different detector configuration or coverage range.
    let id_key = transcription_key(backend, ffmpeg_version, ffprobe_version);
    let finding_key = speech_overlap_key(speech_backend, ffmpeg_version, ffprobe_version);
    if !existing.is_empty()
        && !existing_findings.is_empty()
        && all_windows_confirmed(
            item.object_id,
            &ranges,
            &id_key,
            &finding_key,
            existing,
            existing_findings,
        )?
    {
        return Ok(0);
    }
    let media = timing::measure("audio_get", || download_media(&api.client, &item))?;
    let input = timing::measure("audio_stage", || {
        write_temp_file(&config.temp_dir, "media", &media)
    })?;
    drop(media);
    let audio_result = match timing::measure("probe", || has_audio(&input.0)) {
        Ok(value) => value,
        Err(_) => {
            let attempts = store.record_extraction_failure(
                session,
                item.object_id,
                item.started_at_ms,
                item.ended_at_ms,
                &pipeline_key,
                "ffprobe_failed",
                "ffprobe_failed",
            )?;
            if attempts < MAX_EXTRACTION_ATTEMPTS {
                return Err(format!(
                    "ffprobe failed for audio object; retry {attempts}/{MAX_EXTRACTION_ATTEMPTS}"
                ));
            }
            let reason = format!("ffprobe_failed_after_{attempts}_attempts");
            let count = dead_letter_extraction_failure(
                api,
                store,
                session,
                retention_deadline,
                &item,
                (item.started_at_ms, item.ended_at_ms),
                &ranges,
                &pipeline_key,
                existing,
                existing_findings,
                finding_count,
                "ffprobe_failed",
                &reason,
                ffmpeg_version,
                ffprobe_version,
            )?;
            return Ok(count);
        }
    };
    if !audio_result {
        let count = emit_unavailable(
            api,
            store,
            session,
            retention_deadline,
            backend,
            existing,
            &item,
            &ranges,
            TranscriptStatus::Unavailable,
            "no_audio_track",
            ffmpeg_version,
            ffprobe_version,
        )?;
        emit_overlap_without_audio(
            api,
            store,
            session,
            retention_deadline,
            existing_findings,
            finding_count,
            &item,
            &ranges,
            FindingStatus::Unavailable,
            "no_audio_track",
            ffmpeg_version,
            ffprobe_version,
        )?;
        return Ok(count);
    }
    // Extract, analyze, and remove one bounded audio window at a time. A
    // playback object can span many hours, so materializing every extracted
    // WAV before inference could otherwise fill the worker's disk.
    let mut count = 0usize;
    let extraction = for_each_audio_window(
        &input.0,
        &item,
        &ranges,
        |started_ms, ended_ms| {
            store.extraction_is_terminal(
                session,
                item.object_id,
                started_ms,
                ended_ms,
                &pipeline_key,
                "ffmpeg_extract_failed",
            )
        },
        |result| {
            let window = match result {
                AudioWindowResult::Failed {
                    started_ms,
                    ended_ms,
                    failure_code,
                    reason,
                } => {
                    let attempts = store.record_extraction_failure(
                        session,
                        item.object_id,
                        started_ms,
                        ended_ms,
                        &pipeline_key,
                        failure_code,
                        reason,
                    )?;
                    if attempts < MAX_EXTRACTION_ATTEMPTS {
                        return Err(format!(
                            "audio extraction failed; retry {attempts}/{MAX_EXTRACTION_ATTEMPTS}"
                        ));
                    }
                    let terminal_reason = format!("{reason}_after_{attempts}_attempts");
                    let failed = dead_letter_extraction_failure(
                        api,
                        store,
                        session,
                        retention_deadline,
                        &item,
                        (started_ms, ended_ms),
                        &[(started_ms, ended_ms)],
                        &pipeline_key,
                        existing,
                        existing_findings,
                        finding_count,
                        failure_code,
                        &terminal_reason,
                        ffmpeg_version,
                        ffprobe_version,
                    )?;
                    count += failed;
                    return Ok(());
                }
                AudioWindowResult::Ready(window) => window,
            };
            store.clear_extraction_failures(
                session,
                item.object_id,
                window.started_ms,
                window.ended_ms,
                &pipeline_key,
            )?;
            let wav = window.wav;
            let start_ns = (window.started_ms as u64).saturating_mul(1_000_000).max(1);
            let end_ns = (window.ended_ms as u64)
                .saturating_mul(1_000_000)
                .max(start_ns + 1);
            let finding_id = finding_id(
                item.object_id,
                window.started_ms,
                window.ended_ms,
                &finding_key,
            );
            if !existing_findings.contains(&finding_id)
                && !store.contains_finding(session, finding_id)?
            {
                if *finding_count >= MAX_SESSION_FINDINGS {
                    return Err("Session analysis exceeds the configured finding limit".into());
                }
                let needs_samples = matches!(
                    speech_backend.availability(),
                    SpeechOverlapAvailability::Available
                );
                match timing::measure("pcm", || wav_to_mono_s16le_16khz(&wav, needs_samples)) {
                    Ok(samples) => {
                        let observation = timing::measure("overlap", || {
                            speech_backend.analyze(SpeechOverlapRequest {
                                source_id: &item.source_id,
                                started_at_ns: start_ns,
                                ended_at_ns: end_ns,
                                sample_rate: 16_000,
                                samples: &samples,
                            })
                        });
                        let payload = overlap_finding_payload(
                            &item,
                            window.started_ms,
                            window.ended_ms,
                            finding_id,
                            observation,
                            ffmpeg_version,
                            ffprobe_version,
                        )?;
                        queue_and_send_finding(api, store, session, retention_deadline, payload)?;
                        *finding_count += 1;
                    }
                    Err(reason) => {
                        let payload = unavailable_overlap_payload(
                            &item,
                            window.started_ms,
                            window.ended_ms,
                            finding_id,
                            FindingStatus::Failed,
                            &reason,
                            ffmpeg_version,
                            ffprobe_version,
                        )?;
                        queue_and_send_finding(api, store, session, retention_deadline, payload)?;
                        *finding_count += 1;
                    }
                }
            }
            let id = transcript_id(item.object_id, window.started_ms, window.ended_ms, &id_key);
            if existing.contains(&id) || store.contains(session, id)? {
                return Ok(());
            }
            let payload = if let Some(backend) = backend {
                let result = timing::measure("transcription", || {
                    backend.transcribe(TranscriptionRequest {
                        source_id: &item.source_id,
                        started_at_ns: start_ns,
                        ended_at_ns: end_ns,
                        audio_wav: &wav,
                    })
                });
                transcript_payload(
                    &item,
                    window.started_ms,
                    window.ended_ms,
                    result,
                    ffmpeg_version,
                    ffprobe_version,
                )?
            } else {
                unavailable_payload_without_backend(
                    &item,
                    window.started_ms,
                    window.ended_ms,
                    TranscriptStatus::Unavailable,
                    "whisper_runtime_or_model_unavailable",
                    ffmpeg_version,
                    ffprobe_version,
                )?
            };
            queue_and_send(api, store, session, retention_deadline, payload)?;
            count += 1;
            Ok(())
        },
    );
    if let Err(error) = extraction {
        if error == "analysis_window_limit" {
            let count = emit_unavailable(
                api,
                store,
                session,
                retention_deadline,
                backend,
                existing,
                &item,
                &ranges,
                TranscriptStatus::Unavailable,
                "analysis_window_limit",
                ffmpeg_version,
                ffprobe_version,
            )?;
            emit_overlap_without_audio(
                api,
                store,
                session,
                retention_deadline,
                existing_findings,
                finding_count,
                &item,
                &ranges,
                FindingStatus::Unavailable,
                "analysis_window_limit",
                ffmpeg_version,
                ffprobe_version,
            )?;
            return Ok(count);
        }
        // API and other processing failures are retried by the durable worker
        // on its next run. Do not emit an immutable failed interval after an
        // earlier window from this object has already been confirmed.
        return Err(error);
    }
    Ok(count)
}

fn emit_unavailable(
    api: &Api,
    store: &Store,
    session: Uuid,
    retention_deadline: i64,
    backend: Option<&WhisperCppBackend>,
    existing: &std::collections::HashSet<Uuid>,
    item: &PlaybackItem,
    ranges: &[(i64, i64)],
    status: TranscriptStatus,
    reason: &str,
    ffmpeg_version: &str,
    ffprobe_version: &str,
) -> Result<usize, String> {
    let mut count = 0usize;
    let mut visited = 0usize;
    for range in ranges {
        for (started_ms, ended_ms) in windows(range.0, range.1) {
            if visited >= MAX_SESSION_TRANSCRIPTS {
                return Err("Session transcription exceeds the configured window limit".into());
            }
            visited += 1;
            let id_key = transcription_key(backend, ffmpeg_version, ffprobe_version);
            let id = transcript_id(item.object_id, started_ms, ended_ms, &id_key);
            if existing.contains(&id) || store.contains(session, id)? {
                continue;
            }
            let payload = if let Some(backend) = backend {
                unavailable_payload(
                    item,
                    started_ms,
                    ended_ms,
                    backend.model_id().to_owned(),
                    backend.model_sha256().to_owned(),
                    status.clone(),
                    reason,
                    ffmpeg_version,
                    ffprobe_version,
                    backend.runtime_version().to_owned(),
                )?
            } else {
                unavailable_payload_without_backend(
                    item,
                    started_ms,
                    ended_ms,
                    status.clone(),
                    reason,
                    ffmpeg_version,
                    ffprobe_version,
                )?
            };
            queue_and_send(api, store, session, retention_deadline, payload)?;
            count += 1;
        }
    }
    Ok(count)
}

/// Persist a terminal extraction result before attempting network delivery.
/// Both payloads use deterministic IDs and are queued in the same SQLite store
/// as their exact serialized bodies. A lost API response therefore replays
/// these bytes; it never repeats the failing media operation after restart.
#[allow(clippy::too_many_arguments)]
fn dead_letter_extraction_failure(
    api: &Api,
    store: &Store,
    session: Uuid,
    retention_deadline: i64,
    item: &PlaybackItem,
    terminal_interval: (i64, i64),
    ranges: &[(i64, i64)],
    pipeline_key: &str,
    existing_transcripts: &std::collections::HashSet<Uuid>,
    existing_findings: &std::collections::HashSet<Uuid>,
    finding_count: &mut usize,
    failure_code: &str,
    reason: &str,
    ffmpeg_version: &str,
    ffprobe_version: &str,
) -> Result<usize, String> {
    let mut transcript_count = 0usize;
    let mut finding_additions = 0usize;
    let mut visited = 0usize;
    for range in ranges {
        for (started_ms, ended_ms) in windows(range.0, range.1) {
            if visited >= MAX_SESSION_TRANSCRIPTS {
                return Err("Session analysis exceeds the configured dead-letter limit".into());
            }
            visited += 1;
            let transcript = failed_extraction_payload(
                item,
                started_ms,
                ended_ms,
                reason,
                ffmpeg_version,
                ffprobe_version,
            )?;
            let id = transcript.transcript_id;
            if !existing_transcripts.contains(&id) && !store.contains(session, id)? {
                store.enqueue(session, &transcript)?;
                transcript_count += 1;
            }

            let finding_key = format!(
                "speech-overlap-v1;pipeline={pipeline_key};reason={reason};ffmpeg={ffmpeg_version};ffprobe={ffprobe_version}"
            );
            let id = finding_id(item.object_id, started_ms, ended_ms, &finding_key);
            if existing_findings.contains(&id) || store.contains_finding(session, id)? {
                continue;
            }
            if (*finding_count).saturating_add(finding_additions) >= MAX_SESSION_FINDINGS {
                return Err("Session analysis exceeds the configured finding limit".into());
            }
            let payload = unavailable_overlap_payload(
                item,
                started_ms,
                ended_ms,
                id,
                FindingStatus::Failed,
                reason,
                ffmpeg_version,
                ffprobe_version,
            )?;
            store.enqueue_finding(session, &payload)?;
            finding_additions += 1;
        }
    }
    store.mark_extraction_terminal(
        session,
        item.object_id,
        terminal_interval.0,
        terminal_interval.1,
        pipeline_key,
        failure_code,
    )?;
    *finding_count += finding_additions;
    flush_pending(api, store, session, retention_deadline)?;
    Ok(transcript_count)
}

fn server_coverage(api: &Api, session: Uuid) -> Result<Vec<CoverageRange>, String> {
    let mut ranges = Vec::new();
    let mut after = 0i64;
    loop {
        let page: CoveragePage = api.get_json(&format!(
            "/sessions/{session}/coverage?after_index={after}&limit=500"
        ))?;
        if page.items.len() > 500
            || ranges.len().saturating_add(page.items.len()) > MAX_SESSION_COVERAGE_RANGES
        {
            return Err("Session coverage exceeds the configured range limit".into());
        }
        if page.items.iter().any(|range| {
            range.source_id.trim().is_empty()
                || range.started_at_ms <= 0
                || range.ended_at_ms <= range.started_at_ms
        }) {
            return Err("Coverage API returned an invalid time range".into());
        }
        let expected_next = after
            .checked_add(page.items.len() as i64)
            .ok_or_else(|| "Coverage API cursor overflowed".to_owned())?;
        ranges.extend(page.items);
        match page.next_index {
            Some(next) if next == expected_next && next > after => after = next,
            Some(_) => return Err("Coverage API returned a non-advancing cursor".into()),
            None => break,
        }
    }
    Ok(ranges)
}

fn server_transcript_ids(
    api: &Api,
    session: Uuid,
) -> Result<std::collections::HashSet<Uuid>, String> {
    let mut found = std::collections::HashSet::new();
    let mut after = 0i64;
    loop {
        let page: TranscriptPage = api.get_json(&format!(
            "/sessions/{session}/analysis/transcripts?after_sequence={after}&limit=500"
        ))?;
        if found.len().saturating_add(page.items.len()) > MAX_SESSION_TRANSCRIPTS {
            return Err("Session transcript history exceeds the configured limit".into());
        }
        let last = page.items.last().map(|item| item.sequence);
        let more = page.next_sequence.is_some();
        if more && last != page.next_sequence {
            return Err("Transcript API returned a non-advancing cursor".into());
        }
        if let Some(last) = last {
            after = last;
        }
        found.extend(page.items.into_iter().map(|item| item.transcript_id));
        if !more {
            break;
        }
    }
    Ok(found)
}

fn server_finding_ids(api: &Api, session: Uuid) -> Result<std::collections::HashSet<Uuid>, String> {
    let mut found = std::collections::HashSet::new();
    let mut after = 0i64;
    loop {
        let page: AutomatedFindingPage = api.get_json(&format!(
            "/sessions/{session}/analysis/findings?after_sequence={after}&limit=500"
        ))?;
        if found.len().saturating_add(page.items.len()) > MAX_SESSION_FINDINGS {
            return Err("Session finding history exceeds the configured limit".into());
        }
        let last = page.items.last().map(|item| item.sequence);
        let more = page.next_sequence.is_some();
        if more && last != page.next_sequence {
            return Err("Finding API returned a non-advancing cursor".into());
        }
        if let Some(last) = last {
            after = last;
        }
        found.extend(page.items.into_iter().map(|item| item.finding_id));
        if !more {
            break;
        }
    }
    Ok(found)
}

fn captured_intersections(coverage: &[CoverageRange], item: &PlaybackItem) -> Vec<(i64, i64)> {
    let mut ranges: Vec<_> = coverage
        .iter()
        .filter(|range| range.source_id == item.source_id && range.state == CoverageState::Captured)
        .filter_map(|range| {
            let start = range.started_at_ms.max(item.started_at_ms);
            let end = range.ended_at_ms.min(item.ended_at_ms);
            (end > start).then_some((start, end))
        })
        .collect();
    ranges.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

fn windows(start: i64, end: i64) -> Vec<(i64, i64)> {
    if end <= start {
        return Vec::new();
    }
    if window_count(start, end) > MAX_WINDOWS_PER_OBJECT as u128 {
        // Keep failure reporting bounded for malformed or unexpectedly long
        // media. The caller does not attempt inference for this collapsed span.
        return vec![(start, end)];
    }
    let mut output = Vec::new();
    let mut cursor = start;
    while cursor < end {
        let next = cursor.saturating_add(MAX_WINDOW_MS).min(end);
        output.push((cursor, next));
        cursor = next;
    }
    output
}

fn window_count(start: i64, end: i64) -> u128 {
    if end <= start {
        return 0;
    }
    let span = i128::from(end) - i128::from(start);
    ((span + i128::from(MAX_WINDOW_MS) - 1) / i128::from(MAX_WINDOW_MS)) as u128
}

fn is_audio_source(source: &str) -> bool {
    source.starts_with("audio:")
        || source.starts_with("microphone:")
        || source.starts_with("systemAudio:")
}

fn download_media(client: &Client, item: &PlaybackItem) -> Result<Vec<u8>, String> {
    let url_text = item
        .url
        .as_deref()
        .ok_or_else(|| "Validated playback URL is unavailable".to_owned())?;
    let expires_at = item
        .expires_at
        .ok_or_else(|| "Validated playback URL expiry is unavailable".to_owned())?;
    if !signed_url_is_fresh(expires_at, now_seconds()) {
        return Err("Playback URL is too close to expiry; rerun to obtain a fresh URL".into());
    }
    let url = reqwest::Url::parse(url_text).map_err(|_| "Playback URL is invalid".to_owned())?;
    if has_userinfo_delimiter(url_text) {
        return Err("Playback media URL must not contain user information".into());
    }
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "::1"));
    if url.host().is_none()
        || (url.scheme() != "https" && !(loopback && url.scheme() == "http"))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err("Playback media URL must use HTTPS".into());
    }
    let response = send_with_retry(|| client.get(url.clone()))
        .map_err(|_| "Could not download a playback segment after bounded retries".to_owned())?;
    if !response.status().is_success() {
        return Err(format!(
            "Playback storage returned HTTP {}",
            response.status().as_u16()
        ));
    }
    if response
        .content_length()
        .is_some_and(|length| length != item.size_bytes as u64)
    {
        return Err("Playback content length does not match its stored manifest".into());
    }
    let mut bytes = Vec::with_capacity(item.size_bytes as usize);
    response
        .take(MAX_MEDIA_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "Could not read bounded playback bytes".to_owned())?;
    if bytes.len() as u64 != item.size_bytes as u64 || bytes.len() as u64 > MAX_MEDIA_BYTES {
        return Err("Playback bytes do not match the stored size or exceed worker bounds".into());
    }
    let digest = hex_digest(&bytes);
    if !constant_time_eq(
        digest.as_bytes(),
        item.sha256.to_ascii_lowercase().as_bytes(),
    ) {
        return Err("Playback checksum does not match the stored manifest".into());
    }
    Ok(bytes)
}

fn signed_url_is_fresh(expires_at: i64, now: i64) -> bool {
    expires_at.saturating_sub(now) >= SIGNED_URL_MIN_REMAINING_SECS
}

fn has_audio(input: &Path) -> Result<bool, String> {
    audio_decode::has_audio(input)
}

#[derive(Debug)]
struct AudioWindow {
    started_ms: i64,
    ended_ms: i64,
    wav: Vec<u8>,
}

enum AudioWindowResult {
    Ready(AudioWindow),
    Failed {
        started_ms: i64,
        ended_ms: i64,
        failure_code: &'static str,
        reason: &'static str,
    },
}

fn validate_window_count(ranges: &[(i64, i64)]) -> Result<(), String> {
    let mut planned_windows = 0usize;
    for (start, end) in ranges {
        let count = window_count(*start, *end);
        if count > MAX_WINDOWS_PER_OBJECT as u128
            || planned_windows.saturating_add(count as usize) > MAX_WINDOWS_PER_OBJECT
        {
            return Err("analysis_window_limit".into());
        }
        planned_windows += count as usize;
    }
    Ok(())
}

fn all_windows_confirmed(
    object: Uuid,
    ranges: &[(i64, i64)],
    transcript_key: &str,
    overlap_key: &str,
    transcripts: &std::collections::HashSet<Uuid>,
    findings: &std::collections::HashSet<Uuid>,
) -> Result<bool, String> {
    validate_window_count(ranges)?;
    Ok(ranges.iter().all(|&(start, end)| {
        windows(start, end).into_iter().all(|(a, b)| {
            transcripts.contains(&transcript_id(object, a, b, transcript_key))
                && findings.contains(&finding_id(object, a, b, overlap_key))
        })
    }))
}

fn for_each_audio_window(
    input: &Path,
    item: &PlaybackItem,
    ranges: &[(i64, i64)],
    mut is_terminal: impl FnMut(i64, i64) -> Result<bool, String>,
    mut process: impl FnMut(AudioWindowResult) -> Result<(), String>,
) -> Result<(), String> {
    validate_window_count(ranges)?;
    for (start, end) in ranges {
        for (started_ms, ended_ms) in windows(*start, *end) {
            if is_terminal(started_ms, ended_ms)? {
                continue;
            }
            let offset_ms = started_ms.saturating_sub(item.started_at_ms);
            let duration_ms = ended_ms.saturating_sub(started_ms);
            let Ok(wav) = timing::measure("audio_decode", || {
                audio_decode::extract_window(input, offset_ms, duration_ms)
            }) else {
                process(AudioWindowResult::Failed {
                    started_ms,
                    ended_ms,
                    failure_code: "ffmpeg_extract_failed",
                    reason: "ffmpeg_extract_failed",
                })?;
                continue;
            };
            if wav.len() < 44 || wav.len() > MAX_WAV_BYTES as usize {
                process(AudioWindowResult::Failed {
                    started_ms,
                    ended_ms,
                    failure_code: "ffmpeg_extract_failed",
                    reason: "ffmpeg_output_size_invalid",
                })?;
                continue;
            }
            process(AudioWindowResult::Ready(AudioWindow {
                started_ms,
                ended_ms,
                wav,
            }))?;
        }
    }
    Ok(())
}

fn transcript_payload(
    item: &PlaybackItem,
    started_ms: i64,
    ended_ms: i64,
    result: proctoring_analysis_runtime::transcription::TranscriptionOutput,
    ffmpeg_version: &str,
    ffprobe_version: &str,
) -> Result<TranscriptSegmentCreate, String> {
    let model_id = result.provenance.model_id;
    let model_sha256 = result.provenance.model_sha256;
    let runtime_version = result.provenance.component_version;
    let id_key = analysis_key(
        &model_sha256,
        runtime_version.as_deref().unwrap_or("unknown"),
        ffmpeg_version,
        ffprobe_version,
    );
    let config = format!(
        "{};object={};{};ffmpeg={ffmpeg_version};ffprobe={ffprobe_version}",
        result.provenance.configuration, item.object_id, ANALYZER_CONFIG
    );
    let mut config_digest = Sha256::new();
    config_digest.update(config.as_bytes());
    let config_sha256 = hex::encode(config_digest.finalize());
    let status = match result.status {
        RuntimeTranscriptStatus::Complete if result.text.trim().is_empty() => {
            TranscriptStatus::Partial
        }
        RuntimeTranscriptStatus::Complete => TranscriptStatus::Complete,
        RuntimeTranscriptStatus::Partial => TranscriptStatus::Partial,
        RuntimeTranscriptStatus::Unavailable => TranscriptStatus::Unavailable,
        RuntimeTranscriptStatus::Failed => TranscriptStatus::Failed,
    };
    let text = if matches!(
        status,
        TranscriptStatus::Unavailable | TranscriptStatus::Failed
    ) {
        String::new()
    } else {
        result.text
    };
    Ok(TranscriptSegmentCreate {
        transcript_id: transcript_id(item.object_id, started_ms, ended_ms, &id_key),
        source_id: item.source_id.clone(),
        started_at_ms: started_ms,
        ended_at_ms: ended_ms,
        text,
        language: None,
        status,
        provenance: AnalysisProvenance {
            component_id: ANALYZER_COMPONENT.into(),
            component_version: env!("CARGO_PKG_VERSION").into(),
            model_id: Some(model_id),
            model_version: runtime_version,
            model_sha256: Some(model_sha256),
            config_sha256: Some(config_sha256),
        },
    })
}

fn unavailable_payload(
    item: &PlaybackItem,
    started_ms: i64,
    ended_ms: i64,
    model: String,
    model_sha256: String,
    status: TranscriptStatus,
    reason: &str,
    ffmpeg_version: &str,
    ffprobe_version: &str,
    whisper_version: String,
) -> Result<TranscriptSegmentCreate, String> {
    let config = format!(
        "{};reason={reason}",
        analysis_key(
            &model_sha256,
            &whisper_version,
            ffmpeg_version,
            ffprobe_version
        )
    );
    let mut digest = Sha256::new();
    digest.update(config.as_bytes());
    let config_sha256 = hex::encode(digest.finalize());
    let base_id_key = analysis_key(
        &model_sha256,
        &whisper_version,
        ffmpeg_version,
        ffprobe_version,
    );
    let id_key = if status == TranscriptStatus::Failed {
        format!("{base_id_key};status=failed;reason={reason}")
    } else {
        base_id_key
    };
    Ok(TranscriptSegmentCreate {
        transcript_id: transcript_id(item.object_id, started_ms, ended_ms, &id_key),
        source_id: item.source_id.clone(),
        started_at_ms: started_ms,
        ended_at_ms: ended_ms,
        text: String::new(),
        language: None,
        status,
        provenance: AnalysisProvenance {
            component_id: ANALYZER_COMPONENT.into(),
            component_version: env!("CARGO_PKG_VERSION").into(),
            model_id: Some(model),
            model_version: Some(whisper_version),
            model_sha256: Some(model_sha256),
            config_sha256: Some(config_sha256),
        },
    })
}

fn transcript_id(object_id: Uuid, start_ms: i64, end_ms: i64, model: &str) -> Uuid {
    let mut hasher = Sha256::new();
    hasher.update(b"proctoring-transcript-v1\0");
    hasher.update(object_id.as_bytes());
    hasher.update(start_ms.to_be_bytes());
    hasher.update(end_ms.to_be_bytes());
    hasher.update(model.as_bytes());
    let bytes = hasher.finalize();
    let mut id = [0u8; 16];
    id.copy_from_slice(&bytes[..16]);
    id[6] = (id[6] & 0x0f) | 0x50;
    id[8] = (id[8] & 0x3f) | 0x80;
    Uuid::from_bytes(id)
}

fn transcription_key(backend: Option<&WhisperCppBackend>, ffmpeg: &str, ffprobe: &str) -> String {
    match backend {
        Some(backend) => analysis_key(
            backend.model_sha256(),
            backend.runtime_version(),
            ffmpeg,
            ffprobe,
        ),
        None => analysis_key("unavailable", "not-configured", ffmpeg, ffprobe),
    }
}

fn unavailable_payload_without_backend(
    item: &PlaybackItem,
    started_ms: i64,
    ended_ms: i64,
    status: TranscriptStatus,
    reason: &str,
    ffmpeg_version: &str,
    ffprobe_version: &str,
) -> Result<TranscriptSegmentCreate, String> {
    let config = format!(
        "{};reason={reason}",
        transcription_key(None, ffmpeg_version, ffprobe_version)
    );
    let mut digest = Sha256::new();
    digest.update(config.as_bytes());
    let base_id_key = transcription_key(None, ffmpeg_version, ffprobe_version);
    let id_key = if status == TranscriptStatus::Failed {
        format!("{base_id_key};status=failed;reason={reason}")
    } else {
        base_id_key
    };
    Ok(TranscriptSegmentCreate {
        transcript_id: transcript_id(item.object_id, started_ms, ended_ms, &id_key),
        source_id: item.source_id.clone(),
        started_at_ms: started_ms,
        ended_at_ms: ended_ms,
        text: String::new(),
        language: None,
        status,
        provenance: AnalysisProvenance {
            component_id: ANALYZER_COMPONENT.into(),
            component_version: env!("CARGO_PKG_VERSION").into(),
            model_id: None,
            model_version: None,
            model_sha256: None,
            config_sha256: Some(hex::encode(digest.finalize())),
        },
    })
}

fn speech_overlap_key(
    backend: &dyn NativeSpeechOverlapBackend,
    ffmpeg: &str,
    ffprobe: &str,
) -> String {
    let availability = match backend.availability() {
        SpeechOverlapAvailability::Available => "available",
        SpeechOverlapAvailability::Unavailable(_) => "unavailable",
    };
    let provenance = backend.provenance();
    let model_id = provenance
        .as_ref()
        .and_then(|p| p.model_id.as_deref())
        .unwrap_or_default();
    let model_version = provenance
        .as_ref()
        .and_then(|p| p.model_version.as_deref())
        .unwrap_or_default();
    let model_sha = provenance
        .as_ref()
        .and_then(|p| p.model_sha256.as_deref())
        .unwrap_or_default();
    let runtime_version = provenance
        .as_ref()
        .and_then(|p| p.component_version.as_deref())
        .unwrap_or_default();
    format!(
        "speech-overlap-v1;state={availability};model={model_id};version={model_version};sha={model_sha};runtime={runtime_version};libavcodec={ffmpeg};libavformat={ffprobe}"
    )
}

fn finding_id(object_id: Uuid, start_ms: i64, end_ms: i64, config_key: &str) -> Uuid {
    let mut hasher = Sha256::new();
    hasher.update(b"proctoring-speech-overlap-finding-v1\0");
    hasher.update(object_id.as_bytes());
    hasher.update(start_ms.to_be_bytes());
    hasher.update(end_ms.to_be_bytes());
    hasher.update(config_key.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

fn overlap_finding_payload(
    item: &PlaybackItem,
    started_ms: i64,
    ended_ms: i64,
    finding_id: Uuid,
    observation: SpeechOverlapObservation,
    ffmpeg_version: &str,
    ffprobe_version: &str,
) -> Result<AutomatedFindingCreate, String> {
    let config_key = format!(
        "speech-overlap-v1;object={};ffmpeg={ffmpeg_version};ffprobe={ffprobe_version};configuration={}",
        item.object_id, observation.provenance.configuration_id
    );
    let mut config_hash = Sha256::new();
    config_hash.update(config_key.as_bytes());
    let status = match observation.status {
        SpeechOverlapStatus::Detected => FindingStatus::Detected,
        SpeechOverlapStatus::NotDetected => FindingStatus::NotDetected,
        SpeechOverlapStatus::Unavailable => FindingStatus::Unavailable,
        SpeechOverlapStatus::Failed => FindingStatus::Failed,
    };
    let (finding_type, severity, summary) = match &status {
        FindingStatus::Detected => (
            Some("speech_overlap".to_owned()),
            Some(FindingSeverity::Info),
            "Speech overlap detected".to_owned(),
        ),
        FindingStatus::NotDetected => (None, None, "No speech overlap detected".to_owned()),
        FindingStatus::Unavailable => {
            (None, None, "Speech-overlap analysis unavailable".to_owned())
        }
        FindingStatus::Failed => (None, None, "Speech-overlap analysis failed".to_owned()),
    };
    let details = serde_json::json!({
        "overlaps": observation.overlaps,
        "reason": observation.reason,
    });
    let provenance = observation.provenance;
    Ok(AutomatedFindingCreate {
        finding_id,
        source_id: item.source_id.clone(),
        started_at_ms: started_ms,
        ended_at_ms: ended_ms,
        finding_type,
        severity,
        summary,
        details,
        status,
        provenance: AnalysisProvenance {
            component_id: provenance.component_id.into(),
            component_version: provenance
                .component_version
                .unwrap_or_else(|| env!("CARGO_PKG_VERSION").into()),
            model_id: provenance.model_id,
            model_version: provenance.model_version,
            model_sha256: provenance.model_sha256,
            config_sha256: Some(hex::encode(config_hash.finalize())),
        },
    })
}

fn unavailable_overlap_payload(
    item: &PlaybackItem,
    started_ms: i64,
    ended_ms: i64,
    finding_id: Uuid,
    status: FindingStatus,
    reason: &str,
    ffmpeg_version: &str,
    ffprobe_version: &str,
) -> Result<AutomatedFindingCreate, String> {
    if !matches!(&status, FindingStatus::Unavailable | FindingStatus::Failed) {
        return Err("non-result speech-overlap payload has an invalid status".into());
    }
    let config = format!(
        "speech-overlap-v1;reason={reason};ffmpeg={ffmpeg_version};ffprobe={ffprobe_version}"
    );
    let mut digest = Sha256::new();
    digest.update(config.as_bytes());
    let summary = if status == FindingStatus::Unavailable {
        "Speech-overlap analysis unavailable"
    } else {
        "Speech-overlap analysis failed"
    };
    Ok(AutomatedFindingCreate {
        finding_id,
        source_id: item.source_id.clone(),
        started_at_ms: started_ms,
        ended_at_ms: ended_ms,
        finding_type: None,
        severity: None,
        summary: summary.into(),
        details: serde_json::json!({ "reason": reason }),
        status,
        provenance: AnalysisProvenance {
            component_id: "proctoring.analysis-worker.speech-overlap".into(),
            component_version: env!("CARGO_PKG_VERSION").into(),
            model_id: None,
            model_version: None,
            model_sha256: None,
            config_sha256: Some(hex::encode(digest.finalize())),
        },
    })
}

fn emit_overlap_without_audio(
    api: &Api,
    store: &Store,
    session: Uuid,
    retention_deadline: i64,
    existing: &std::collections::HashSet<Uuid>,
    finding_count: &mut usize,
    item: &PlaybackItem,
    ranges: &[(i64, i64)],
    status: FindingStatus,
    reason: &str,
    ffmpeg_version: &str,
    ffprobe_version: &str,
) -> Result<usize, String> {
    let mut count = 0usize;
    let mut visited = 0usize;
    for range in ranges {
        for (start, end) in windows(range.0, range.1) {
            if visited >= MAX_SESSION_FINDINGS {
                return Err("Session analysis exceeds the configured window limit".into());
            }
            visited += 1;
            let config_key = format!(
                "speech-overlap-v1;reason={reason};ffmpeg={ffmpeg_version};ffprobe={ffprobe_version}"
            );
            let id = finding_id(item.object_id, start, end, &config_key);
            if existing.contains(&id) || store.contains_finding(session, id)? {
                continue;
            }
            if *finding_count >= MAX_SESSION_FINDINGS {
                return Err("Session analysis exceeds the configured finding limit".into());
            }
            let payload = unavailable_overlap_payload(
                item,
                start,
                end,
                id,
                status.clone(),
                reason,
                ffmpeg_version,
                ffprobe_version,
            )?;
            queue_and_send_finding(api, store, session, retention_deadline, payload)?;
            *finding_count += 1;
            count += 1;
        }
    }
    Ok(count)
}

fn wav_to_mono_s16le_16khz(wav: &[u8], needs_samples: bool) -> Result<Vec<i16>, String> {
    if wav.len() < 44
        || wav.len() > MAX_WAV_BYTES as usize
        || &wav[..4] != b"RIFF"
        || &wav[8..12] != b"WAVE"
    {
        return Err("speech-overlap input is not a bounded RIFF/WAVE file".into());
    }
    let riff_end = u32::from_le_bytes(wav[4..8].try_into().unwrap()) as usize + 8;
    if riff_end != wav.len() {
        return Err("speech-overlap WAV has an invalid RIFF size".into());
    }
    let mut offset = 12usize;
    let mut format = None;
    let mut data = None;
    while offset + 8 <= wav.len() {
        let chunk = &wav[offset..offset + 4];
        let length = u32::from_le_bytes(wav[offset + 4..offset + 8].try_into().unwrap()) as usize;
        let body = offset + 8;
        let end = body
            .checked_add(length)
            .filter(|end| *end <= wav.len())
            .ok_or_else(|| "speech-overlap WAV chunk exceeds input bounds".to_owned())?;
        match chunk {
            b"fmt " if length >= 16 => {
                format = Some((
                    u16::from_le_bytes(wav[body..body + 2].try_into().unwrap()),
                    u16::from_le_bytes(wav[body + 2..body + 4].try_into().unwrap()),
                    u32::from_le_bytes(wav[body + 4..body + 8].try_into().unwrap()),
                    u32::from_le_bytes(wav[body + 8..body + 12].try_into().unwrap()),
                    u16::from_le_bytes(wav[body + 12..body + 14].try_into().unwrap()),
                    u16::from_le_bytes(wav[body + 14..body + 16].try_into().unwrap()),
                ))
            }
            b"data" => data = Some(&wav[body..end]),
            _ => {}
        }
        offset = end.saturating_add(length & 1);
    }
    let format = format.ok_or_else(|| "speech-overlap WAV format chunk is missing".to_owned())?;
    if format != (1, 1, 16_000, 32_000, 2, 16) {
        return Err("speech-overlap WAV must be mono 16 kHz signed 16-bit PCM".into());
    }
    let data = data.ok_or_else(|| "speech-overlap WAV data chunk is missing".to_owned())?;
    if data.is_empty() || data.len() % 2 != 0 {
        return Err("speech-overlap WAV data length is invalid".into());
    }
    // Unavailable backends only consume timing and source identity. Keep
    // every header and length check even when no sample copy is needed.
    if !needs_samples {
        return Ok(Vec::new());
    }
    Ok(data
        .chunks_exact(2)
        .map(|sample| i16::from_le_bytes([sample[0], sample[1]]))
        .collect())
}

fn analysis_key(model_sha256: &str, whisper_version: &str, ffmpeg: &str, ffprobe: &str) -> String {
    format!(
        "model={model_sha256};whisper={whisper_version};ffmpeg={ffmpeg};ffprobe={ffprobe};{ANALYZER_CONFIG}"
    )
}

fn extraction_pipeline_key(ffmpeg: &str, ffprobe: &str) -> String {
    format!("audio-extraction-v1;ffmpeg={ffmpeg};ffprobe={ffprobe};{ANALYZER_CONFIG}")
}

fn failed_extraction_payload(
    item: &PlaybackItem,
    started_ms: i64,
    ended_ms: i64,
    reason: &str,
    ffmpeg_version: &str,
    ffprobe_version: &str,
) -> Result<TranscriptSegmentCreate, String> {
    let config = format!(
        "{};status=failed;reason={reason}",
        extraction_pipeline_key(ffmpeg_version, ffprobe_version)
    );
    let mut digest = Sha256::new();
    digest.update(config.as_bytes());
    Ok(TranscriptSegmentCreate {
        transcript_id: transcript_id(item.object_id, started_ms, ended_ms, &config),
        source_id: item.source_id.clone(),
        started_at_ms: started_ms,
        ended_at_ms: ended_ms,
        text: String::new(),
        language: None,
        status: TranscriptStatus::Failed,
        provenance: AnalysisProvenance {
            component_id: ANALYZER_COMPONENT.into(),
            component_version: env!("CARGO_PKG_VERSION").into(),
            model_id: None,
            model_version: None,
            model_sha256: None,
            config_sha256: Some(hex::encode(digest.finalize())),
        },
    })
}

fn queue_and_send(
    api: &Api,
    store: &Store,
    session: Uuid,
    retention_deadline: i64,
    payload: TranscriptSegmentCreate,
) -> Result<(), String> {
    timing::measure("submit", || {
        store.enqueue(session, &payload)?;
        flush_pending(api, store, session, retention_deadline)
    })
}

fn queue_and_send_finding(
    api: &Api,
    store: &Store,
    session: Uuid,
    retention_deadline: i64,
    payload: AutomatedFindingCreate,
) -> Result<(), String> {
    timing::measure("submit", || {
        store.enqueue_finding(session, &payload)?;
        flush_pending(api, store, session, retention_deadline)
    })
}

fn flush_pending(
    api: &Api,
    store: &Store,
    session: Uuid,
    retention_deadline: i64,
) -> Result<(), String> {
    for (id, payload) in store.pending(session)? {
        if now_seconds() >= retention_deadline {
            store.purge(session)?;
            return Err("Session retention ended; pending local transcript data was purged".into());
        }
        let _: TranscriptSegment = api.post_json(
            &format!("/sessions/{session}/analysis/transcripts"),
            &payload,
        )?;
        store.acknowledge(session, id)?;
    }
    for (id, payload) in store.pending_findings(session)? {
        if now_seconds() >= retention_deadline {
            store.purge(session)?;
            return Err("Session retention ended; pending local analysis data was purged".into());
        }
        let response = api.post_finding(session, &payload)?;
        if response.finding_id != id {
            return Err("Finding API confirmed a different finding ID".into());
        }
        store.acknowledge_finding(session, id)?;
    }
    Ok(())
}

struct Store(Connection);

impl Store {
    fn open(path: PathBuf) -> Result<Self, String> {
        let connection = Connection::open(path)
            .map_err(|_| "Could not open durable analyzer queue".to_owned())?;
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .map_err(|_| "Could not enable analyzer WAL".to_owned())?;
        connection
            .pragma_update(None, "synchronous", "FULL")
            .map_err(|_| "Could not make analyzer queue durable".to_owned())?;
        connection
            .pragma_update(None, "secure_delete", true)
            .map_err(|_| "Could not enable secure transcript deletion".to_owned())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                connection
                    .path()
                    .ok_or_else(|| "Analyzer database path missing".to_owned())?,
                fs::Permissions::from_mode(0o600),
            )
            .map_err(|_| "Could not restrict analyzer database permissions".to_owned())?;
        }
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS pending_transcripts(
                session_id TEXT NOT NULL,
                transcript_id TEXT NOT NULL,
                payload TEXT NOT NULL,
                PRIMARY KEY(session_id, transcript_id)
            );
            CREATE TABLE IF NOT EXISTS pending_findings(
                session_id TEXT NOT NULL,
                finding_id TEXT NOT NULL,
                payload TEXT NOT NULL,
                PRIMARY KEY(session_id, finding_id)
            );
            CREATE TABLE IF NOT EXISTS session_metadata(
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS extraction_attempts(
                session_id TEXT NOT NULL,
                object_id TEXT NOT NULL,
                started_at_ms INTEGER NOT NULL,
                ended_at_ms INTEGER NOT NULL,
                pipeline_key TEXT NOT NULL,
                failure_code TEXT NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0,
                last_reason TEXT NOT NULL DEFAULT '',
                terminal INTEGER NOT NULL DEFAULT 0 CHECK(terminal IN (0,1)),
                PRIMARY KEY(session_id,object_id,started_at_ms,ended_at_ms,pipeline_key,failure_code)
            );",
            )
            .map_err(|_| "Could not initialize durable analyzer queue".to_owned())?;
        Ok(Self(connection))
    }

    fn enqueue(&self, session: Uuid, payload: &TranscriptSegmentCreate) -> Result<(), String> {
        let text = serde_json::to_string(payload)
            .map_err(|_| "Could not serialize a transcript payload".to_owned())?;
        self.0.execute(
            "INSERT INTO pending_transcripts(session_id,transcript_id,payload) VALUES(?1,?2,?3) ON CONFLICT(session_id,transcript_id) DO NOTHING",
            params![session.to_string(), payload.transcript_id.to_string(), text],
        ).map_err(|_| "Could not durably queue a transcript".to_owned())?;
        let stored: String = self
            .0
            .query_row(
                "SELECT payload FROM pending_transcripts WHERE session_id=?1 AND transcript_id=?2",
                params![session.to_string(), payload.transcript_id.to_string()],
                |row| row.get(0),
            )
            .map_err(|_| "Could not read back queued transcript".to_owned())?;
        if stored != text {
            return Err("A queued transcript ID already has different content".into());
        }
        Ok(())
    }

    fn enqueue_finding(
        &self,
        session: Uuid,
        payload: &AutomatedFindingCreate,
    ) -> Result<(), String> {
        let text = serde_json::to_string(payload)
            .map_err(|_| "Could not serialize a finding payload".to_owned())?;
        self.0.execute(
            "INSERT INTO pending_findings(session_id,finding_id,payload) VALUES(?1,?2,?3) ON CONFLICT(session_id,finding_id) DO NOTHING",
            params![session.to_string(), payload.finding_id.to_string(), text],
        ).map_err(|_| "Could not durably queue a finding".to_owned())?;
        let stored: String = self
            .0
            .query_row(
                "SELECT payload FROM pending_findings WHERE session_id=?1 AND finding_id=?2",
                params![session.to_string(), payload.finding_id.to_string()],
                |row| row.get(0),
            )
            .map_err(|_| "Could not read back queued finding".to_owned())?;
        if stored != text {
            return Err("A queued finding ID already has different content".into());
        }
        Ok(())
    }

    fn contains(&self, session: Uuid, id: Uuid) -> Result<bool, String> {
        self.0
            .query_row(
                "SELECT 1 FROM pending_transcripts WHERE session_id=?1 AND transcript_id=?2",
                params![session.to_string(), id.to_string()],
                |_| Ok(()),
            )
            .optional()
            .map(|found| found.is_some())
            .map_err(|_| "Could not inspect pending transcripts".into())
    }

    fn contains_finding(&self, session: Uuid, id: Uuid) -> Result<bool, String> {
        self.0
            .query_row(
                "SELECT 1 FROM pending_findings WHERE session_id=?1 AND finding_id=?2",
                params![session.to_string(), id.to_string()],
                |_| Ok(()),
            )
            .optional()
            .map(|found| found.is_some())
            .map_err(|_| "Could not inspect pending findings".into())
    }

    fn record_extraction_failure(
        &self,
        session: Uuid,
        object: Uuid,
        started_at_ms: i64,
        ended_at_ms: i64,
        pipeline_key: &str,
        failure_code: &str,
        reason: &str,
    ) -> Result<u32, String> {
        self.0.execute(
            "INSERT OR IGNORE INTO extraction_attempts(session_id,object_id,started_at_ms,ended_at_ms,pipeline_key,failure_code) VALUES(?1,?2,?3,?4,?5,?6)",
            params![session.to_string(), object.to_string(), started_at_ms, ended_at_ms, pipeline_key, failure_code],
        ).map_err(|_| "Could not persist media extraction attempt".to_owned())?;
        self.0.execute(
            "UPDATE extraction_attempts SET attempts=MIN(attempts+1,?7),last_reason=?8 WHERE session_id=?1 AND object_id=?2 AND started_at_ms=?3 AND ended_at_ms=?4 AND pipeline_key=?5 AND failure_code=?6 AND terminal=0",
            params![session.to_string(), object.to_string(), started_at_ms, ended_at_ms, pipeline_key, failure_code, MAX_EXTRACTION_ATTEMPTS, reason.chars().take(160).collect::<String>()],
        ).map_err(|_| "Could not increment media extraction attempts".to_owned())?;
        self.0.query_row(
            "SELECT attempts FROM extraction_attempts WHERE session_id=?1 AND object_id=?2 AND started_at_ms=?3 AND ended_at_ms=?4 AND pipeline_key=?5 AND failure_code=?6",
            params![session.to_string(), object.to_string(), started_at_ms, ended_at_ms, pipeline_key, failure_code],
            |row| row.get(0),
        ).map_err(|_| "Could not read media extraction attempt count".to_owned())
    }

    fn extraction_is_terminal(
        &self,
        session: Uuid,
        object: Uuid,
        started_at_ms: i64,
        ended_at_ms: i64,
        pipeline_key: &str,
        failure_code: &str,
    ) -> Result<bool, String> {
        self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM extraction_attempts WHERE session_id=?1 AND object_id=?2 AND started_at_ms=?3 AND ended_at_ms=?4 AND pipeline_key=?5 AND failure_code=?6 AND terminal=1)",
            params![session.to_string(), object.to_string(), started_at_ms, ended_at_ms, pipeline_key, failure_code],
            |row| row.get(0),
        ).map_err(|_| "Could not inspect terminal media extraction failures".to_owned())
    }

    fn mark_extraction_terminal(
        &self,
        session: Uuid,
        object: Uuid,
        started_at_ms: i64,
        ended_at_ms: i64,
        pipeline_key: &str,
        failure_code: &str,
    ) -> Result<(), String> {
        let updated = self.0.execute(
            "UPDATE extraction_attempts SET terminal=1 WHERE session_id=?1 AND object_id=?2 AND started_at_ms=?3 AND ended_at_ms=?4 AND pipeline_key=?5 AND failure_code=?6 AND attempts>=?7",
            params![session.to_string(), object.to_string(), started_at_ms, ended_at_ms, pipeline_key, failure_code, MAX_EXTRACTION_ATTEMPTS],
        ).map_err(|_| "Could not dead-letter persistent media extraction failure".to_owned())?;
        if updated != 1 {
            return Err(
                "Media extraction failure cannot be dead-lettered before its retry limit".into(),
            );
        }
        Ok(())
    }

    fn clear_extraction_failures(
        &self,
        session: Uuid,
        object: Uuid,
        started_at_ms: i64,
        ended_at_ms: i64,
        pipeline_key: &str,
    ) -> Result<(), String> {
        self.0.execute(
            "DELETE FROM extraction_attempts WHERE session_id=?1 AND object_id=?2 AND started_at_ms=?3 AND ended_at_ms=?4 AND pipeline_key=?5 AND terminal=0",
            params![session.to_string(), object.to_string(), started_at_ms, ended_at_ms, pipeline_key],
        ).map_err(|_| "Could not clear recovered media extraction attempts".to_owned())?;
        Ok(())
    }

    fn pending(&self, session: Uuid) -> Result<Vec<(Uuid, TranscriptSegmentCreate)>, String> {
        let mut statement = self.0.prepare(
            "SELECT transcript_id,payload FROM pending_transcripts WHERE session_id=?1 ORDER BY transcript_id",
        ).map_err(|_| "Could not query pending transcripts".to_owned())?;
        let rows = statement
            .query_map([session.to_string()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|_| "Could not query pending transcripts".to_owned())?;
        let mut pending = Vec::new();
        for row in rows {
            let (id, payload) = row.map_err(|_| "Could not read pending transcript".to_owned())?;
            let id = id
                .parse()
                .map_err(|_| "Queued transcript ID is invalid".to_owned())?;
            let payload = serde_json::from_str(&payload)
                .map_err(|_| "Queued transcript payload is invalid".to_owned())?;
            pending.push((id, payload));
        }
        Ok(pending)
    }

    fn pending_findings(
        &self,
        session: Uuid,
    ) -> Result<Vec<(Uuid, AutomatedFindingCreate)>, String> {
        let mut statement = self.0.prepare(
            "SELECT finding_id,payload FROM pending_findings WHERE session_id=?1 ORDER BY finding_id",
        ).map_err(|_| "Could not query pending findings".to_owned())?;
        let rows = statement
            .query_map([session.to_string()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|_| "Could not query pending findings".to_owned())?;
        let mut pending = Vec::new();
        for row in rows {
            let (id, payload) = row.map_err(|_| "Could not read pending finding".to_owned())?;
            let id = id
                .parse()
                .map_err(|_| "Queued finding ID is invalid".to_owned())?;
            let payload = serde_json::from_str(&payload)
                .map_err(|_| "Queued finding payload is invalid".to_owned())?;
            pending.push((id, payload));
        }
        Ok(pending)
    }

    fn acknowledge(&self, session: Uuid, id: Uuid) -> Result<(), String> {
        self.0
            .execute(
                "DELETE FROM pending_transcripts WHERE session_id=?1 AND transcript_id=?2",
                params![session.to_string(), id.to_string()],
            )
            .map_err(|_| "Could not clear server-confirmed transcript".to_owned())?;
        self.0
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(|_| {
                "Could not remove acknowledged transcript bytes from the WAL".to_owned()
            })?;
        Ok(())
    }

    fn acknowledge_finding(&self, session: Uuid, id: Uuid) -> Result<(), String> {
        self.0
            .execute(
                "DELETE FROM pending_findings WHERE session_id=?1 AND finding_id=?2",
                params![session.to_string(), id.to_string()],
            )
            .map_err(|_| "Could not clear server-confirmed finding".to_owned())?;
        self.0
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(|_| "Could not remove acknowledged finding bytes from the WAL".to_owned())?;
        Ok(())
    }

    fn purge(&self, session: Uuid) -> Result<(), String> {
        self.0
            .execute(
                "DELETE FROM pending_transcripts WHERE session_id=?1",
                [session.to_string()],
            )
            .map_err(|_| "Could not purge expired local transcript data".to_owned())?;
        self.0
            .execute(
                "DELETE FROM pending_findings WHERE session_id=?1",
                [session.to_string()],
            )
            .map_err(|_| "Could not purge expired local finding data".to_owned())?;
        self.0
            .execute(
                "DELETE FROM extraction_attempts WHERE session_id=?1",
                [session.to_string()],
            )
            .map_err(|_| "Could not purge expired extraction retry metadata".to_owned())?;
        self.0
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM;")
            .map_err(|_| "Could not compact expired local transcript data".to_owned())?;
        Ok(())
    }

    fn set_retention_deadline(&self, deadline: i64) -> Result<(), String> {
        if let Some(existing) = self.retention_deadline()?
            && existing != deadline
        {
            return Err("Server retention deadline changed for an admitted session".into());
        }
        self.0
            .execute(
                "INSERT OR IGNORE INTO session_metadata(key,value) VALUES('retention_deadline',?1)",
                [deadline.to_string()],
            )
            .map_err(|_| "Could not persist authoritative retention deadline".to_owned())?;
        Ok(())
    }

    fn retention_deadline(&self) -> Result<Option<i64>, String> {
        let value: Option<String> = self
            .0
            .query_row(
                "SELECT value FROM session_metadata WHERE key='retention_deadline'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| "Could not read local retention deadline".to_owned())?;
        value
            .map(|value| {
                value
                    .parse()
                    .map_err(|_| "Local retention deadline is invalid".to_owned())
            })
            .transpose()
    }
}

fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(i64::MAX)
}

fn write_temp_file(directory: &Path, prefix: &str, bytes: &[u8]) -> Result<TempFile, String> {
    let temp = TempFile(unique_temp_path(directory, prefix, "bin"));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temp.0)
        .map_err(|_| "Could not create private media staging file".to_owned())?;
    file.write_all(bytes)
        .map_err(|_| "Could not stage bounded media bytes".to_owned())?;
    file.sync_all()
        .map_err(|_| "Could not sync staged media".to_owned())?;
    Ok(temp)
}

fn unique_temp_path(directory: &Path, prefix: &str, extension: &str) -> PathBuf {
    directory.join(format!("{prefix}-{}.{}", Uuid::new_v4(), extension))
}

#[derive(Debug)]
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn hex_digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |diff, (a, b)| diff | (a ^ b))
        == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use proctoring_contracts::{AnalysisProvenance, CoverageState};

    fn item(started: i64, ended: i64) -> PlaybackItem {
        PlaybackItem {
            object_id: Uuid::from_u128(1),
            source_id: "audio:microphone:device".into(),
            segment_index: 0,
            started_at_ms: started,
            ended_at_ms: ended,
            size_bytes: 10,
            content_type: "video/mp4".into(),
            media_profile: None,
            sha256: "00".repeat(32),
            integrity_verification:
                proctoring_contracts::EvidenceIntegrityVerification::direct_provider_sha256(
                    "00".repeat(32),
                ),
            media_validation_status: "valid".into(),
            url: Some("https://media.invalid/signed".into()),
            expires_at: Some(100),
        }
    }

    #[test]
    fn credential_rotation_waits_for_in_flight_request_and_serializes_new_token() {
        let credential = Arc::new(Mutex::new(Zeroizing::new("old-token".to_owned())));
        let request_guard = credential.lock().unwrap();
        let rotation_credential = credential.clone();
        let (started_tx, started_rx) = mpsc::channel();
        let rotation = thread::spawn(move || {
            started_tx.send(()).unwrap();
            let mut token = rotation_credential.lock().unwrap();
            *token = Zeroizing::new("new-token".to_owned());
        });
        started_rx.recv().unwrap();
        assert_eq!(request_guard.as_str(), "old-token");
        assert!(matches!(
            credential.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        ));
        drop(request_guard);
        rotation.join().unwrap();
        assert_eq!(credential.lock().unwrap().as_str(), "new-token");
    }

    #[test]
    fn audio_source_filter_excludes_video_and_accepts_platform_audio_names() {
        assert!(is_audio_source("audio:microphone:x"));
        assert!(is_audio_source("microphone:BuiltIn"));
        assert!(is_audio_source("systemAudio:7"));
        assert!(!is_audio_source("display:1"));
        assert!(!is_audio_source("camera:primary"));
    }

    #[test]
    fn coverage_is_intersected_per_source_and_split_at_gaps() {
        let item = item(0, 80_000);
        let coverage = vec![
            CoverageRange {
                source_id: item.source_id.clone(),
                started_at_ms: 0,
                ended_at_ms: 35_000,
                state: CoverageState::Captured,
            },
            CoverageRange {
                source_id: item.source_id.clone(),
                started_at_ms: 35_000,
                ended_at_ms: 45_000,
                state: CoverageState::Gap,
            },
            CoverageRange {
                source_id: item.source_id.clone(),
                started_at_ms: 50_000,
                ended_at_ms: 80_000,
                state: CoverageState::Captured,
            },
        ];
        let ranges = captured_intersections(&coverage, &item);
        assert_eq!(ranges, vec![(0, 35_000), (50_000, 80_000)]);
        assert_eq!(windows(0, 35_000), vec![(0, 30_000), (30_000, 35_000)]);
        assert_eq!(windows(50_000, 80_000), vec![(50_000, 80_000)]);
    }

    #[test]
    fn oversized_multi_range_object_is_rejected_before_any_window_is_staged() {
        let item = item(0, 60_000);
        // The first range is valid, but the total object exceeds its window
        // budget. Validation must finish before the callback stages any WAV.
        let ranges = [
            (0, MAX_WINDOW_MS),
            (
                MAX_WINDOW_MS,
                MAX_WINDOW_MS * (MAX_WINDOWS_PER_OBJECT as i64 + 1),
            ),
        ];
        let mut staged = 0usize;
        let result = for_each_audio_window(
            Path::new("missing-media"),
            &item,
            &ranges,
            |_, _| Ok(false),
            |_| {
                staged += 1;
                Ok(())
            },
        );
        assert_eq!(result.unwrap_err(), "analysis_window_limit");
        assert_eq!(staged, 0);
    }

    #[test]
    fn overlapping_captured_ranges_are_merged_before_transcription() {
        let item = item(0, 40_000);
        let coverage = vec![
            CoverageRange {
                source_id: item.source_id.clone(),
                started_at_ms: 0,
                ended_at_ms: 20_000,
                state: CoverageState::Captured,
            },
            CoverageRange {
                source_id: item.source_id.clone(),
                started_at_ms: 18_000,
                ended_at_ms: 40_000,
                state: CoverageState::Captured,
            },
        ];
        assert_eq!(captured_intersections(&coverage, &item), vec![(0, 40_000)]);
    }

    #[test]
    fn resumed_analysis_requires_both_results_per_exact_window() {
        let object = Uuid::new_v4();
        let ids = [
            transcript_id(object, 1, 30001, "a"),
            transcript_id(object, 30001, 31001, "a"),
        ]
        .into();
        let mut findings = std::collections::HashSet::from([finding_id(object, 1, 30001, "b")]);
        let done = |findings: &std::collections::HashSet<Uuid>, key: &str, end| {
            all_windows_confirmed(object, &[(1, end)], "a", key, &ids, findings).unwrap()
        };
        assert!(!done(&findings, "b", 31001));
        findings.insert(finding_id(object, 30001, 31001, "b"));
        assert!(done(&findings, "b", 31001));
        assert!(!done(&findings, "c", 31001));
        assert!(!done(&findings, "b", 31000));
    }

    #[test]
    fn transcript_ids_are_stable_but_model_specific() {
        let object = Uuid::from_u128(55);
        assert_eq!(
            transcript_id(object, 1, 2, "model-a"),
            transcript_id(object, 1, 2, "model-a")
        );
        assert_ne!(
            transcript_id(object, 1, 2, "model-a"),
            transcript_id(object, 1, 2, "model-b")
        );
    }

    #[test]
    fn speech_overlap_finding_ids_are_stable_but_model_specific() {
        let object = Uuid::from_u128(55);
        assert_eq!(
            finding_id(object, 1, 2, "model-a"),
            finding_id(object, 1, 2, "model-a")
        );
        assert_ne!(
            finding_id(object, 1, 2, "model-a"),
            finding_id(object, 1, 2, "model-b")
        );
    }

    #[test]
    fn missing_whisper_backend_keeps_transcript_interval_explicitly_unavailable() {
        let item = item(10, 20);
        let payload = unavailable_payload_without_backend(
            &item,
            10,
            20,
            TranscriptStatus::Unavailable,
            "whisper_runtime_or_model_unavailable",
            "ffmpeg-test",
            "ffprobe-test",
        )
        .unwrap();
        assert_eq!(payload.status, TranscriptStatus::Unavailable);
        assert!(payload.text.is_empty());
        assert!(payload.provenance.model_id.is_none());
        assert!(payload.provenance.model_version.is_none());
        assert!(payload.provenance.model_sha256.is_none());
        assert_eq!(
            payload.transcript_id,
            transcript_id(
                item.object_id,
                10,
                20,
                &transcription_key(None, "ffmpeg-test", "ffprobe-test")
            )
        );
    }

    #[test]
    fn extraction_attempts_survive_restart_and_dead_letter_at_the_limit() {
        let path =
            std::env::temp_dir().join(format!("analysis-attempts-{}.sqlite", Uuid::new_v4()));
        let session = Uuid::from_u128(31);
        let object = Uuid::from_u128(32);
        let pipeline = "ffmpeg=test;ffprobe=test;model=test";
        let store = Store::open(path.clone()).unwrap();
        let mut media_item = item(1_000, 31_000);
        media_item.object_id = object;
        let transcript = failed_extraction_payload(
            &media_item,
            1_000,
            31_000,
            "ffmpeg_extract_failed_after_3_attempts",
            "ffmpeg-test",
            "ffprobe-test",
        )
        .unwrap();
        let finding = unavailable_overlap_payload(
            &media_item,
            1_000,
            31_000,
            finding_id(object, 1_000, 31_000, "ffmpeg-failure-test"),
            FindingStatus::Failed,
            "ffmpeg_extract_failed_after_3_attempts",
            "ffmpeg-test",
            "ffprobe-test",
        )
        .unwrap();
        for expected in 1..=MAX_EXTRACTION_ATTEMPTS {
            assert_eq!(
                store
                    .record_extraction_failure(
                        session,
                        object,
                        1_000,
                        31_000,
                        pipeline,
                        "ffmpeg_extract_failed",
                        "ffmpeg_extract_failed",
                    )
                    .unwrap(),
                expected
            );
        }
        store.enqueue(session, &transcript).unwrap();
        store.enqueue_finding(session, &finding).unwrap();
        assert!(
            !store
                .extraction_is_terminal(
                    session,
                    object,
                    1_000,
                    31_000,
                    pipeline,
                    "ffmpeg_extract_failed",
                )
                .unwrap()
        );
        store
            .mark_extraction_terminal(
                session,
                object,
                1_000,
                31_000,
                pipeline,
                "ffmpeg_extract_failed",
            )
            .unwrap();
        drop(store);

        let recovered = Store::open(path.clone()).unwrap();
        assert!(
            recovered
                .extraction_is_terminal(
                    session,
                    object,
                    1_000,
                    31_000,
                    pipeline,
                    "ffmpeg_extract_failed",
                )
                .unwrap()
        );
        assert_eq!(
            recovered
                .record_extraction_failure(
                    session,
                    object,
                    1_000,
                    31_000,
                    pipeline,
                    "ffmpeg_extract_failed",
                    "again",
                )
                .unwrap(),
            MAX_EXTRACTION_ATTEMPTS
        );
        let queued_transcripts = recovered.pending(session).unwrap();
        assert_eq!(queued_transcripts.len(), 1);
        assert_eq!(
            queued_transcripts[0].1.transcript_id,
            transcript.transcript_id
        );
        assert_eq!(queued_transcripts[0].1.provenance, transcript.provenance);
        assert_eq!(queued_transcripts[0].1.status, TranscriptStatus::Failed);
        let queued_findings = recovered.pending_findings(session).unwrap();
        assert_eq!(queued_findings.len(), 1);
        assert_eq!(queued_findings[0].1.finding_id, finding.finding_id);
        assert_eq!(queued_findings[0].1.provenance, finding.provenance);
        assert_eq!(queued_findings[0].1.status, FindingStatus::Failed);
        recovered.purge(session).unwrap();
        assert!(
            !recovered
                .extraction_is_terminal(
                    session,
                    object,
                    1_000,
                    31_000,
                    pipeline,
                    "ffmpeg_extract_failed",
                )
                .unwrap()
        );
        drop(recovered);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("sqlite-wal"));
        let _ = fs::remove_file(path.with_extension("sqlite-shm"));
    }

    #[test]
    fn persistent_ffmpeg_failure_is_retried_then_terminal_windows_are_skipped() {
        let root = std::env::temp_dir().join(format!("analysis-ffmpeg-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let media_item = item(1_000, 31_000);
        let session = Uuid::from_u128(34);
        let pipeline = extraction_pipeline_key("ffmpeg-test", "ffprobe-test");
        let store = Store::open(root.join("attempts.sqlite")).unwrap();
        let ranges = [(1_000, 31_000)];

        for expected in 1..=MAX_EXTRACTION_ATTEMPTS {
            let result = for_each_audio_window(
                Path::new("unused-media"),
                &media_item,
                &ranges,
                |start, end| {
                    store.extraction_is_terminal(
                        session,
                        media_item.object_id,
                        start,
                        end,
                        &pipeline,
                        "ffmpeg_extract_failed",
                    )
                },
                |result| match result {
                    AudioWindowResult::Ready(_) => panic!("missing FFmpeg unexpectedly succeeded"),
                    AudioWindowResult::Failed {
                        started_ms,
                        ended_ms,
                        failure_code,
                        reason,
                    } => {
                        let attempts = store.record_extraction_failure(
                            session,
                            media_item.object_id,
                            started_ms,
                            ended_ms,
                            &pipeline,
                            failure_code,
                            reason,
                        )?;
                        assert_eq!(attempts, expected);
                        if attempts < MAX_EXTRACTION_ATTEMPTS {
                            Err("retry extraction on the next worker invocation".into())
                        } else {
                            store.mark_extraction_terminal(
                                session,
                                media_item.object_id,
                                started_ms,
                                ended_ms,
                                &pipeline,
                                failure_code,
                            )?;
                            Ok(())
                        }
                    }
                },
            );
            if expected < MAX_EXTRACTION_ATTEMPTS {
                assert_eq!(
                    result.unwrap_err(),
                    "retry extraction on the next worker invocation"
                );
            } else {
                result.unwrap();
            }
        }

        let mut callbacks = 0;
        for_each_audio_window(
            Path::new("unused-media"),
            &media_item,
            &ranges,
            |start, end| {
                store.extraction_is_terminal(
                    session,
                    media_item.object_id,
                    start,
                    end,
                    &pipeline,
                    "ffmpeg_extract_failed",
                )
            },
            |_| {
                callbacks += 1;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(callbacks, 0);
        assert!(
            store
                .extraction_is_terminal(
                    session,
                    media_item.object_id,
                    1_000,
                    31_000,
                    &pipeline,
                    "ffmpeg_extract_failed",
                )
                .unwrap()
        );
        drop(store);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn failed_analysis_ids_are_deterministic_and_include_reason_and_status() {
        let item = item(10, 20);
        let first = failed_extraction_payload(
            &item,
            10,
            20,
            "ffmpeg_extract_failed_after_3_attempts",
            "ffmpeg-test",
            "ffprobe-test",
        )
        .unwrap();
        let repeated = failed_extraction_payload(
            &item,
            10,
            20,
            "ffmpeg_extract_failed_after_3_attempts",
            "ffmpeg-test",
            "ffprobe-test",
        )
        .unwrap();
        let different_reason = failed_extraction_payload(
            &item,
            10,
            20,
            "ffprobe_failed_after_3_attempts",
            "ffmpeg-test",
            "ffprobe-test",
        )
        .unwrap();
        assert_eq!(first.status, TranscriptStatus::Failed);
        assert!(first.provenance.model_id.is_none());
        assert!(first.provenance.model_version.is_none());
        assert!(first.provenance.model_sha256.is_none());
        assert_eq!(first.transcript_id, repeated.transcript_id);
        assert_ne!(first.transcript_id, different_reason.transcript_id);
        assert_eq!(first.provenance, repeated.provenance);
        assert_ne!(
            first.provenance.config_sha256,
            different_reason.provenance.config_sha256
        );
    }

    #[test]
    fn wav_parser_accepts_only_bounded_mono_16khz_s16le() {
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&40u32.to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&16_000u32.to_le_bytes());
        wav.extend_from_slice(&32_000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&4u32.to_le_bytes());
        wav.extend_from_slice(&(-123i16).to_le_bytes());
        wav.extend_from_slice(&456i16.to_le_bytes());
        assert_eq!(
            wav_to_mono_s16le_16khz(&wav, true).unwrap(),
            vec![-123, 456]
        );

        let mut stereo = wav.clone();
        stereo[22..24].copy_from_slice(&2u16.to_le_bytes());
        assert!(wav_to_mono_s16le_16khz(&stereo, true).is_err());
    }

    #[test]
    fn finding_queue_reuses_exact_payload_until_server_ack() {
        let path =
            std::env::temp_dir().join(format!("analysis-findings-{}.sqlite", Uuid::new_v4()));
        let store = Store::open(path.clone()).unwrap();
        let item = item(10, 20);
        let id = finding_id(item.object_id, 10, 20, "unavailable");
        let payload = unavailable_overlap_payload(
            &item,
            10,
            20,
            id,
            FindingStatus::Unavailable,
            "helper unavailable",
            "ffmpeg-test",
            "ffprobe-test",
        )
        .unwrap();
        let session = Uuid::from_u128(21);
        store.enqueue_finding(session, &payload).unwrap();
        store.enqueue_finding(session, &payload).unwrap();
        assert_eq!(store.pending_findings(session).unwrap().len(), 1);
        store.acknowledge_finding(session, id).unwrap();
        assert!(store.pending_findings(session).unwrap().is_empty());
        store.enqueue_finding(session, &payload).unwrap();
        store.purge(session).unwrap();
        assert!(store.pending_findings(session).unwrap().is_empty());
        drop(store);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("sqlite3-wal"));
        let _ = fs::remove_file(path.with_extension("sqlite3-shm"));
    }

    #[test]
    fn queue_durably_reuses_exact_payload_until_ack() {
        let path = std::env::temp_dir().join(format!("analysis-worker-{}.sqlite", Uuid::new_v4()));
        let store = Store::open(path.clone()).unwrap();
        let payload = TranscriptSegmentCreate {
            transcript_id: Uuid::from_u128(10),
            source_id: "audio:mic".into(),
            started_at_ms: 10,
            ended_at_ms: 20,
            text: "hello".into(),
            language: None,
            status: TranscriptStatus::Complete,
            provenance: AnalysisProvenance {
                component_id: "worker".into(),
                component_version: "1".into(),
                model_id: Some("model".into()),
                model_version: Some("runtime".into()),
                model_sha256: Some("abc".into()),
                config_sha256: Some("def".into()),
            },
        };
        let session = Uuid::from_u128(11);
        store.enqueue(session, &payload).unwrap();
        assert_eq!(store.pending(session).unwrap()[0].1.text, "hello");
        store.set_retention_deadline(100).unwrap();
        assert_eq!(store.retention_deadline().unwrap(), Some(100));
        assert!(store.set_retention_deadline(101).is_err());
        store.enqueue(session, &payload).unwrap();
        assert_eq!(store.pending(session).unwrap().len(), 1);
        store.acknowledge(session, payload.transcript_id).unwrap();
        assert!(store.pending(session).unwrap().is_empty());
        store.enqueue(session, &payload).unwrap();
        store.purge(session).unwrap();
        assert!(store.pending(session).unwrap().is_empty());
        drop(store);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("sqlite-wal"));
        let _ = fs::remove_file(path.with_extension("sqlite-shm"));
    }

    #[test]
    fn api_base_requires_secure_transport_except_loopback() {
        assert!(validate_base("https://api.example").is_ok());
        assert!(validate_base("https://@api.example").is_err());
        assert!(validate_base("https://api.example?token=secret").is_err());
        assert!(validate_base("https://api.example/#fragment").is_err());
        assert!(validate_base("http://127.0.0.1:8080").is_ok());
        assert!(validate_base("http://api.example").is_err());
    }

    #[test]
    fn signed_playback_urls_must_have_processing_time_left() {
        assert!(signed_url_is_fresh(1_100, 1_000));
        assert!(!signed_url_is_fresh(1_029, 1_000));
        assert!(!signed_url_is_fresh(999, 1_000));
    }

    #[test]
    fn transient_api_failures_are_retried_but_authorization_errors_are_not() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 1024];
                let _ = stream.read(&mut request).unwrap();
                let response = if attempt == 0 {
                    b"HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".as_slice()
                } else {
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}"
                        .as_slice()
                };
                stream.write_all(response).unwrap();
            }
        });
        let client = Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let url = format!("http://{address}/retry");
        let response = send_with_retry(|| client.get(&url)).unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(response.text().unwrap(), "{}");
        server.join().unwrap();

        assert!(retryable_status(reqwest::StatusCode::REQUEST_TIMEOUT));
        assert!(retryable_status(reqwest::StatusCode::TOO_MANY_REQUESTS));
        assert!(retryable_status(reqwest::StatusCode::BAD_GATEWAY));
        assert!(!retryable_status(reqwest::StatusCode::FORBIDDEN));
        assert!(!retryable_status(reqwest::StatusCode::UNAUTHORIZED));
    }

    #[test]
    fn playback_object_is_processed_before_the_next_signed_page_is_fetched() {
        use std::cell::Cell;

        let first = Uuid::from_u128(100);
        let second = Uuid::from_u128(200);
        let processed = Cell::new(0usize);
        let mut fetch_count = 0usize;
        let count = walk_playback_pages(
            |after| {
                assert_eq!(processed.get(), fetch_count);
                let page = match (fetch_count, after) {
                    (0, None) => PlaybackPage {
                        items: vec![item_with_id(first)],
                        next_object_id: Some(first),
                    },
                    (1, Some(cursor)) if cursor == first => PlaybackPage {
                        items: vec![item_with_id(second)],
                        next_object_id: None,
                    },
                    _ => panic!("unexpected playback cursor"),
                };
                fetch_count += 1;
                Ok(page)
            },
            |_| {
                processed.set(processed.get() + 1);
                Ok(1)
            },
        )
        .unwrap();
        assert_eq!(fetch_count, 2);
        assert_eq!(count, 2);
    }

    #[test]
    fn terminal_first_page_can_be_empty_or_contain_a_single_object() {
        for size in [0, 1] {
            let count = walk_playback_pages(
                |cursor| {
                    assert!(cursor.is_none());
                    Ok(PlaybackPage {
                        items: (0..size).map(|_| item(10, 20)).collect(),
                        next_object_id: None,
                    })
                },
                |_| Ok(1),
            )
            .unwrap();
            assert_eq!(count, size);
        }
    }

    #[test]
    fn repeated_nonempty_playback_cursor_still_fails() {
        let id = Uuid::from_u128(100);
        let result = walk_playback_pages(
            |_| {
                Ok(PlaybackPage {
                    items: vec![item_with_id(id)],
                    next_object_id: Some(id),
                })
            },
            |_| Ok(1),
        );
        assert!(result.unwrap_err().contains("non-advancing cursor"));
    }

    fn item_with_id(object_id: Uuid) -> PlaybackItem {
        PlaybackItem {
            object_id,
            ..item(10, 20)
        }
    }
}
