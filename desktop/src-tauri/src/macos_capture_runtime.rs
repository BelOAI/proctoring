//! macOS-only capture lifecycle and finalized-media import runtime.
//!
//! The runtime owns `MacCaptureEngine` on one dedicated std worker thread.
//! Tauri commands communicate with that worker through a bounded-latency
//! command channel; the Tauri async executor never performs capture, encoding,
//! or segment file hashing.

use crate::macos_capture::{MacCaptureEngine, MacCaptureEvent, MacLiveFrame, MacSource};
#[path = "macos_ocr.rs"]
mod macos_ocr;
use macos_ocr::MacOcrSampler;
use proctoring_analysis_runtime::gaze::{
    CalibrationTarget, GazeAnalyzer, GazeBackend, GazeCalibration, GazeCalibrationCollector,
    GazeFeatures, GazeObservation, GazeProvenance, GazeState, MediaPipeGazeCliBackend,
};
use proctoring_client_core::Journal;
use proctoring_contracts::{CoverageRange, CoverageState, ProcessRiskPolicySpec};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender, SyncSender, TrySendError},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tauri::State;
use uuid::Uuid;

const NATIVE_EVENT_POLL_MS: u32 = 100;
pub(crate) const MAC_LIVE_FRAME_QUEUE_CAPACITY: usize = 2;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MacCaptureStatus {
    pub state: String,
    pub session_id: Option<String>,
    pub origin_nanoseconds: Option<u64>,
    pub last_error: Option<String>,
    pub imported_segments: u64,
    pub coverage_records: u64,
}

impl Default for MacCaptureStatus {
    fn default() -> Self {
        Self {
            state: "idle".into(),
            session_id: None,
            origin_nanoseconds: None,
            last_error: None,
            imported_segments: 0,
            coverage_records: 0,
        }
    }
}

pub struct MacCaptureState {
    commands: Sender<WorkerCommand>,
    status: Arc<Mutex<MacCaptureStatus>>,
    journal: Arc<Mutex<Journal>>,
    evidence_root: PathBuf,
    worker: Mutex<Option<JoinHandle<()>>>,
    gaze_calibration: Arc<Mutex<MacGazeCalibration>>,
    active_source_ids: Arc<Mutex<Vec<String>>>,
}

#[derive(Default)]
pub(crate) struct MacGazeCalibration {
    pub session_id: Option<Uuid>,
    pub display_id: Option<String>,
    pub calibration: Option<GazeCalibration>,
    pub collector: Option<GazeCalibrationCollector>,
    pub target_started_nanoseconds: Option<u64>,
    pub status: String,
    pub message: Option<String>,
    original_window_geometry: Option<(tauri::PhysicalPosition<i32>, tauri::PhysicalSize<u32>)>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MacGazeCalibrationStatus {
    pub state: String,
    pub session_id: Option<String>,
    pub display_id: Option<String>,
    pub next_target: Option<CalibrationTarget>,
    pub completed_targets: usize,
    pub total_targets: usize,
    pub samples_per_target: [usize; 9],
    pub required_samples_per_target: usize,
    pub calibration_id: Option<String>,
    pub message: Option<String>,
}

impl MacGazeCalibration {
    fn snapshot(&self) -> MacGazeCalibrationStatus {
        let progress = self
            .collector
            .as_ref()
            .map(GazeCalibrationCollector::progress);
        MacGazeCalibrationStatus {
            state: if self.status.is_empty() {
                "uncalibrated".into()
            } else {
                self.status.clone()
            },
            session_id: self.session_id.map(|value| value.to_string()),
            display_id: self.display_id.clone(),
            next_target: progress.as_ref().and_then(|value| value.next_target),
            completed_targets: progress.as_ref().map_or_else(
                || if self.calibration.is_some() { 9 } else { 0 },
                |value| value.completed_targets,
            ),
            total_targets: 9,
            samples_per_target: progress.map_or([0; 9], |value| value.samples_per_target),
            required_samples_per_target: 3,
            calibration_id: self
                .calibration
                .as_ref()
                .map(|value| value.calibration_id().to_owned()),
            message: self.message.clone(),
        }
    }
}

impl MacCaptureState {
    /// `evidence_root` should be the app's private evidence directory. Native
    /// `.pending.mp4` and finalized source files are staged beneath it; failed
    /// imports are deliberately preserved there for reconciliation.
    pub fn new(journal: Arc<Mutex<Journal>>, evidence_root: PathBuf) -> Result<Self, String> {
        fs::create_dir_all(&evidence_root).map_err(|error| error.to_string())?;
        let evidence_root = fs::canonicalize(evidence_root).map_err(|error| error.to_string())?;
        let (commands, receiver) = mpsc::channel();
        let status = Arc::new(Mutex::new(MacCaptureStatus::default()));
        let worker_status = Arc::clone(&status);
        let worker_journal = Arc::clone(&journal);
        let worker_evidence_root = evidence_root.clone();
        let gaze_calibration = Arc::new(Mutex::new(MacGazeCalibration::default()));
        let worker_gaze_calibration = Arc::clone(&gaze_calibration);
        let active_source_ids = Arc::new(Mutex::new(Vec::new()));
        let worker = thread::Builder::new()
            .name("proctoring-macos-capture-runtime".into())
            .spawn(move || {
                worker_loop(
                    receiver,
                    worker_journal,
                    worker_evidence_root,
                    worker_status,
                    worker_gaze_calibration,
                )
            })
            .map_err(|error| format!("could not start macOS capture worker: {error}"))?;
        Ok(Self {
            commands,
            status,
            journal,
            evidence_root,
            worker: Mutex::new(Some(worker)),
            gaze_calibration,
            active_source_ids,
        })
    }

    pub fn status(&self) -> Result<MacCaptureStatus, String> {
        self.status
            .lock()
            .map(|status| status.clone())
            .map_err(|_| "macOS capture status lock unavailable".into())
    }

    /// Reconcile only durable MP4/sidecar pairs for this session, then block
    /// manifest completion unless capture has a durable stopped marker and no
    /// unresolved staging artifacts remain. Call from a blocking worker.
    pub async fn reconcile_before_manifest(&self, session_id: Uuid) -> Result<(), String> {
        let status = Arc::clone(&self.status);
        let journal = Arc::clone(&self.journal);
        let evidence_root = self.evidence_root.clone();
        tauri::async_runtime::spawn_blocking(move || {
            reconcile_session_before_manifest(&status, &journal, &evidence_root, session_id)
        })
        .await
        .map_err(|error| format!("capture reconciliation worker failed: {error}"))?
    }

    pub async fn start_live_frame_feed(
        &self,
        session_id: Uuid,
    ) -> Result<MacLiveFrameFeed, String> {
        let (sender, receiver) = mpsc::sync_channel(MAC_LIVE_FRAME_QUEUE_CAPACITY);
        let enabled = Arc::new(AtomicBool::new(true));
        let submit_gate = Arc::new(Mutex::new(()));
        let (response, result) = mpsc::sync_channel(1);
        self.commands
            .send(WorkerCommand::StartLiveFrameFeed {
                session_id,
                sender,
                enabled: Arc::clone(&enabled),
                submit_gate: Arc::clone(&submit_gate),
                response,
            })
            .map_err(|_| "macOS capture worker has stopped".to_owned())?;
        let started = tauri::async_runtime::spawn_blocking(move || result.recv())
            .await
            .map_err(|error| format!("live-frame start worker failed: {error}"))?
            .map_err(|_| "macOS capture worker did not return a live-frame response".to_owned())?;
        if let Err(error) = started {
            let _gate = submit_gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            enabled.store(false, Ordering::Release);
            return Err(error);
        }
        Ok(MacLiveFrameFeed {
            receiver,
            enabled,
            submit_gate,
        })
    }
}

pub struct MacLiveFrameFeed {
    pub receiver: Receiver<MacLiveFrame>,
    pub enabled: Arc<AtomicBool>,
    pub submit_gate: Arc<Mutex<()>>,
}

impl MacLiveFrameFeed {
    pub fn disable(&self) {
        let _gate = self
            .submit_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.enabled.store(false, Ordering::Release);
    }
}

fn reconcile_session_before_manifest(
    status: &Arc<Mutex<MacCaptureStatus>>,
    journal: &Arc<Mutex<Journal>>,
    evidence_root: &Path,
    session_id: Uuid,
) -> Result<(), String> {
    let current = status
        .lock()
        .map_err(|_| "macOS capture status lock unavailable")?
        .clone();
    let session_text = session_id.to_string();
    if current.session_id.as_deref() == Some(session_text.as_str())
        && matches!(
            current.state.as_str(),
            "starting" | "recording" | "stopping" | "failed"
        )
    {
        return Err("manifest completion is blocked while capture is active or failed".into());
    }
    let session_directory = evidence_root
        .join("native-capture")
        .join(session_id.to_string());
    if !session_directory.exists() {
        return Err(
            "manifest completion is blocked because no durable capture stop marker exists".into(),
        );
    }
    recover_session_staging(session_id, &session_directory, journal, status, true);
    if contains_staged_artifacts(&session_directory)? {
        return Err(
            "manifest completion is blocked by unresolved native MP4/sidecar artifacts".into(),
        );
    }
    let marker_path = session_directory.join(".capture-started.json");
    let marker_bytes = fs::read(&marker_path).map_err(|error| {
        format!("manifest completion is blocked; capture marker could not be read: {error}")
    })?;
    let marker: serde_json::Value = serde_json::from_slice(&marker_bytes).map_err(|error| {
        format!("manifest completion is blocked by a malformed capture marker: {error}")
    })?;
    if marker.get("sessionId").and_then(serde_json::Value::as_str) != Some(session_text.as_str())
        || marker.get("stopped").and_then(serde_json::Value::as_bool) != Some(true)
        || marker
            .get("captureStoppedSequence")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0)
            <= 0
    {
        return Err(
            "manifest completion is blocked because capture stop/recovery was not durably recorded"
                .into(),
        );
    }
    Ok(())
}

impl Drop for MacCaptureState {
    fn drop(&mut self) {
        let _ = self.commands.send(WorkerCommand::Shutdown);
        if let Ok(worker) = self.worker.get_mut() {
            if let Some(worker) = worker.take() {
                let _ = worker.join();
            }
        }
    }
}

enum WorkerCommand {
    Start {
        session_id: String,
        source_ids: Vec<String>,
        process_risk_policy: Option<ProcessRiskPolicySpec>,
        process_risk_unavailable_reason: Option<String>,
        response: SyncSender<Result<MacCaptureStatus, String>>,
    },
    Stop {
        response: SyncSender<Result<MacCaptureStatus, String>>,
    },
    StartLiveFrameFeed {
        session_id: Uuid,
        sender: SyncSender<MacLiveFrame>,
        enabled: Arc<AtomicBool>,
        submit_gate: Arc<Mutex<()>>,
        response: SyncSender<Result<(), String>>,
    },
    SetGazeFrameInterval {
        session_id: Uuid,
        interval_ms: u32,
        response: SyncSender<Result<(), String>>,
    },
    Shutdown,
}

struct ActiveCapture {
    session_id: Uuid,
    origin_nanoseconds: u64,
    recording_deadline: i64,
    staging_directory: PathBuf,
    engine: MacCaptureEngine,
    camera_source_id: String,
    stop_event: Option<StopEventMetadata>,
    live_frame_tap: Option<MacLiveFrameTap>,
    gaze_analysis: Option<MacGazeAnalysisWorker>,
    ocr_analysis: Option<MacOcrSampler>,
    gaze_frame_interval_ms: u32,
    next_gaze_sample_at: Instant,
    process_risk: Option<crate::macos_process_risk::MacProcessRiskWorker>,
}

struct MacLiveFrameTap {
    sender: SyncSender<MacLiveFrame>,
    enabled: Arc<AtomicBool>,
    submit_gate: Arc<Mutex<()>>,
}

enum MacGazeInput {
    Frame(MacLiveFrame),
    Unavailable { timestamp_ns: u64, reason: String },
}

struct MacGazeAnalysisWorker {
    sender: SyncSender<MacGazeInput>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl MacGazeAnalysisWorker {
    fn start(
        session_id: Uuid,
        source_id: String,
        origin_nanoseconds: u64,
        journal: Arc<Mutex<Journal>>,
        calibration: Arc<Mutex<MacGazeCalibration>>,
    ) -> Self {
        let (sender, receiver) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let worker = thread::Builder::new()
            .name("proctoring-macos-gaze-analysis".into())
            .spawn(move || {
                let mut analyzer = GazeAnalyzer::new(source_id.clone())
                    .expect("selected camera source identifier is bounded");
                let backend = MediaPipeGazeCliBackend::discover_from_env();
                while !worker_stop.load(Ordering::Acquire) {
                    let input = match receiver.recv_timeout(Duration::from_millis(100)) {
                        Ok(input) => input,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    if worker_stop.load(Ordering::Acquire) {
                        break;
                    }
                    let sample_timestamp_nanoseconds = match &input {
                        MacGazeInput::Frame(frame) => frame.timestamp_nanoseconds,
                        MacGazeInput::Unavailable { timestamp_ns, .. } => *timestamp_ns,
                    };
                    let (timestamp_ns, capture_offset_ms, result) = match input {
                        MacGazeInput::Unavailable { timestamp_ns, reason } => {
                            let offset_ns = timestamp_ns.saturating_sub(origin_nanoseconds).max(1);
                            let result = analyzer.mark_unavailable(offset_ns, &reason);
                            (offset_ns, (offset_ns / 1_000_000).max(1) as i64, result.map(|observation| (observation, None)))
                        }
                        MacGazeInput::Frame(frame) => {
                            let offset_ns = frame.timestamp_nanoseconds.saturating_sub(origin_nanoseconds).max(1);
                            let offset_ms = (offset_ns / 1_000_000).max(1).min(i64::MAX as u64) as i64;
                            if frame.dropped_before > 0 {
                                let reason = format!(
                                    "native latest-frame queue replaced {} camera sample(s); this gaze sample was not analyzed",
                                    frame.dropped_before
                                );
                                let result = analyzer.mark_unavailable(offset_ns, &reason);
                                (offset_ns, offset_ms, result.map(|observation| (observation, None)))
                            } else {
                            let converted = proctoring_analysis_runtime::face_presence::bgra_frame_to_bgr_320x320(
                                frame.width,
                                frame.height,
                                frame.bytes_per_row,
                                "BGRA8",
                                &frame.pixels,
                            );
                            let calibration_value = calibration.lock().ok().and_then(|state| state.calibration.clone());
                            let result = match converted {
                                Ok(bgr) => match backend.as_ref() {
                                    Ok(backend) => analyzer
                                        .analyze_with_features(offset_ns, &bgr, backend as &dyn GazeBackend, calibration_value.as_ref())
                                        .map(|analysis| (analysis.observation, analysis.features)),
                                    Err(reason) => analyzer
                                        .mark_unavailable(offset_ns, &format!("native gaze helper/model unavailable: {reason}"))
                                        .map(|observation| (observation, None)),
                                },
                                Err(reason) => analyzer
                                    .mark_unavailable(offset_ns, &format!("macOS camera frame was unavailable for gaze analysis: {reason}"))
                                    .map(|observation| (observation, None)),
                            };
                            (offset_ns, offset_ms, result)
                            }
                        }
                    };
                    let (observation, features) = match result {
                        Ok(value) => value,
                        Err(error) => {
                            tracing::warn!(%error, "macOS gaze analysis rejected an input sample");
                            continue;
                        }
                    };
                    if let Ok(mut state) = calibration.lock() {
                        if state.status == "calibrating" {
                            match observation.state {
                                GazeState::Unavailable => {
                                    state.status = "unavailable".into();
                                    state.message = observation.reason.clone();
                                    state.collector = None;
                                    state.target_started_nanoseconds = None;
                                }
                                GazeState::Failed => {
                                    state.status = "failed".into();
                                    state.message = observation.reason.clone();
                                    state.collector = None;
                                    state.target_started_nanoseconds = None;
                                }
                                GazeState::LowConfidence => {
                                    state.message = Some("Gaze confidence is low. Keep looking at the target; the sample was not counted.".into());
                                }
                                _ => {
                                    if let Some(features) = features {
                                        record_mac_gaze_calibration_sample(
                                            session_id,
                                            &mut state,
                                            features,
                                            sample_timestamp_nanoseconds,
                                        );
                                    }
                                }
                            }
                        }
                    }
                    if let Err(error) = append_mac_gaze_event(&journal, session_id, capture_offset_ms, &observation) {
                        tracing::warn!(%error, "could not persist macOS gaze analysis observation");
                    }
                    let _ = timestamp_ns;
                }
            })
            .ok();
        Self {
            sender,
            stop,
            worker,
        }
    }

    fn submit(&self, input: MacGazeInput) -> Result<(), TrySendError<MacGazeInput>> {
        self.sender.try_send(input)
    }
}

impl Drop for MacGazeAnalysisWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn record_mac_gaze_calibration_sample(
    session_id: Uuid,
    state: &mut MacGazeCalibration,
    features: GazeFeatures,
    sample_timestamp_nanoseconds: u64,
) {
    if state
        .target_started_nanoseconds
        .is_none_or(|started| sample_timestamp_nanoseconds.saturating_sub(started) < 2_000_000_000)
    {
        return;
    }
    let Some(collector) = state.collector.as_mut() else {
        return;
    };
    let Some(target) = collector.progress().next_target else {
        return;
    };
    match collector.record(target, features) {
        Ok(target_completed) => {
            state.target_started_nanoseconds = Some(MacCaptureEngine::host_time_nanoseconds());
            if target_completed {
                state.message = Some(match collector.progress().next_target {
                    Some(next) => format!(
                        "Target complete. Look at the next target: {}.",
                        mac_gaze_target_label(next)
                    ),
                    None => "All targets captured. Saving calibration coefficients…".into(),
                });
            } else {
                state.message =
                    Some("Confident sample recorded. Keep looking at this target.".into());
            }
            if collector.progress().next_target.is_none() {
                if let Some(collector) = state.collector.take() {
                    match collector.finish() {
                        Ok(calibration) => {
                            let saved = state
                                .display_id
                                .as_deref()
                                .ok_or_else(|| "calibration display is unavailable".to_owned())
                                .and_then(|display_id| {
                                    crate::auth::store_gaze_calibration(
                                        session_id,
                                        display_id,
                                        &calibration,
                                    )
                                });
                            match saved {
                                Ok(()) => {
                                    state.calibration = Some(calibration);
                                    state.status = "calibrated".into();
                                    state.message = Some("Calibration fitted and saved for this session and display. Screen coordinates are available.".into());
                                }
                                Err(error) => {
                                    state.calibration = None;
                                    state.status = "failed".into();
                                    state.message = Some(format!("Calibration could not be saved; screen coordinates remain unavailable. {error}"));
                                }
                            }
                        }
                        Err(error) => {
                            state.calibration = None;
                            state.status = "failed".into();
                            state.message = Some(format!("Gaze calibration fit failed: {error}"));
                        }
                    }
                }
            }
        }
        Err(_) => {
            state.message =
                Some("Sample rejected. Keep looking at the target and try again.".into());
        }
    }
    let _ = session_id;
}

fn mac_gaze_target_label(target: CalibrationTarget) -> &'static str {
    match target {
        CalibrationTarget::TopLeft => "top left",
        CalibrationTarget::TopCenter => "top center",
        CalibrationTarget::TopRight => "top right",
        CalibrationTarget::MiddleLeft => "middle left",
        CalibrationTarget::Center => "center",
        CalibrationTarget::MiddleRight => "middle right",
        CalibrationTarget::BottomLeft => "bottom left",
        CalibrationTarget::BottomCenter => "bottom center",
        CalibrationTarget::BottomRight => "bottom right",
    }
}

fn append_mac_gaze_event(
    journal: &Arc<Mutex<Journal>>,
    session_id: Uuid,
    capture_offset_ms: i64,
    observation: &GazeObservation,
) -> Result<(), String> {
    let payload = serde_json::to_vec(observation).map_err(|error| error.to_string())?;
    journal
        .lock()
        .map_err(|_| "local journal lock unavailable")?
        .append_event_next(
            session_id,
            "analysis.gaze",
            capture_offset_ms.max(1),
            &payload,
        )
        .map_err(|error| format!("could not persist macOS gaze event: {error}"))
        .map(|_| ())
}

fn persist_mac_gaze_unavailable(
    journal: &Arc<Mutex<Journal>>,
    session_id: Uuid,
    origin_nanoseconds: u64,
    timestamp_nanoseconds: u64,
    source_id: &str,
    reason: &str,
) {
    let offset_ns = timestamp_nanoseconds
        .saturating_sub(origin_nanoseconds)
        .max(1);
    let observation = GazeObservation {
        source_id: source_id.to_owned(),
        timeline_offset_ns: offset_ns,
        state: GazeState::Unavailable,
        screen_x: None,
        screen_y: None,
        confidence: None,
        calibration_id: None,
        reason: Some(reason.to_owned()),
        provenance: GazeProvenance {
            component_id: "proctoring.native.gaze",
            component_version: env!("CARGO_PKG_VERSION").into(),
            runtime_version: None,
            model_id: None,
            model_version: None,
            model_sha256: None,
            configuration_id: None,
        },
    };
    let offset_ms = (offset_ns / 1_000_000).max(1).min(i64::MAX as u64) as i64;
    if let Err(error) = append_mac_gaze_event(journal, session_id, offset_ms, &observation) {
        tracing::warn!(%error, "could not persist macOS gaze unavailable observation");
    }
}

#[derive(Clone)]
struct StopEventMetadata {
    stopped_at_ms: i64,
    reason: &'static str,
    sequence: Option<i64>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StagedSegmentMetadata {
    schema_version: u32,
    session_id: Uuid,
    object_id: Uuid,
    source_id: String,
    segment_index: u64,
    started_at_ms: i64,
    ended_at_ms: i64,
    content_type: String,
    media_file_name: String,
    size_bytes: u64,
}

#[tauri::command]
pub async fn mac_capture_devices() -> Result<Vec<MacSource>, String> {
    tauri::async_runtime::spawn_blocking(MacCaptureEngine::enumerate_sources)
        .await
        .map_err(|error| format!("device enumeration worker failed: {error}"))?
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub fn mac_capture_status(state: State<'_, MacCaptureState>) -> Result<MacCaptureStatus, String> {
    state.status()
}

#[tauri::command]
pub async fn mac_capture_start(
    state: State<'_, MacCaptureState>,
    session_id: String,
    source_ids: Vec<String>,
) -> Result<MacCaptureStatus, String> {
    let session_uuid =
        Uuid::parse_str(&session_id).map_err(|error| format!("invalid session ID: {error}"))?;
    let (process_risk_policy, process_risk_unavailable_reason) =
        match crate::auth::cached_session_process_risk_policy(session_uuid) {
            Ok(Some(policy)) => (Some(policy), None),
            Ok(None) => match crate::auth::fetch_session_capabilities(session_uuid).await {
                Ok(capabilities) if capabilities.session_id == session_uuid => {
                    match capabilities.process_risk_policy {
                        Some(policy) => (Some(policy), None),
                        None => (
                            None,
                            Some("admitted session has no authorized process-risk policy".into()),
                        ),
                    }
                }
                Ok(_) => (
                    None,
                    Some("capability response belongs to another session".into()),
                ),
                Err(error) => (
                    None,
                    Some(format!("admitted process-risk policy unavailable: {error}")),
                ),
            },
            Err(error) => (
                None,
                Some(format!("cached process-risk policy unavailable: {error}")),
            ),
        };
    let command_source_ids = source_ids.clone();
    let capture_status = request_worker(state.commands.clone(), move |response| {
        WorkerCommand::Start {
            session_id,
            source_ids: command_source_ids,
            process_risk_policy,
            process_risk_unavailable_reason,
            response,
        }
    })
    .await?;
    if capture_status.state == "recording" {
        *state
            .active_source_ids
            .lock()
            .map_err(|_| "macOS active source state is unavailable")? = source_ids;
    }
    Ok(capture_status)
}

#[tauri::command]
pub async fn mac_capture_stop(
    window: tauri::Window,
    state: State<'_, MacCaptureState>,
    publisher: State<'_, crate::macos_live_publisher::MacLivePublisherState>,
) -> Result<MacCaptureStatus, String> {
    let publisher_result = crate::macos_live_publisher::stop_for_capture(&publisher).await;
    let mut capture_status = request_worker(state.commands.clone(), |response| {
        WorkerCommand::Stop { response }
    })
    .await?;
    if capture_status.state == "idle" || capture_status.state == "failed" {
        if let Ok(mut sources) = state.active_source_ids.lock() {
            sources.clear();
        }
    }
    let original_geometry = if let Ok(mut calibration) = state.gaze_calibration.lock() {
        calibration.collector = None;
        calibration.target_started_nanoseconds = None;
        calibration.status = if calibration.calibration.is_some() {
            "calibrated".into()
        } else {
            "uncalibrated".into()
        };
        calibration.original_window_geometry.take()
    } else {
        None
    };
    restore_mac_calibration_window(&window, original_geometry)?;
    if let Err(error) = publisher_result {
        let warning = format!("Live publisher cleanup failed while stopping capture: {error}");
        capture_status.last_error = Some(match capture_status.last_error.take() {
            Some(previous) => format!("{previous}; {warning}"),
            None => warning,
        });
    }
    Ok(capture_status)
}

#[tauri::command]
pub fn mac_gaze_calibration_status(
    window: tauri::Window,
    state: State<'_, MacCaptureState>,
) -> Result<MacGazeCalibrationStatus, String> {
    let capture_status = state.status()?;
    let mut calibration = state
        .gaze_calibration
        .lock()
        .map_err(|_| "macOS gaze calibration state is unavailable")?;
    if capture_status.state != "recording" && calibration.original_window_geometry.is_some() {
        calibration.collector = None;
        calibration.target_started_nanoseconds = None;
        calibration.status = if calibration.calibration.is_some() {
            "calibrated".into()
        } else {
            "uncalibrated".into()
        };
        let original_geometry = calibration.original_window_geometry.take();
        let snapshot = calibration.snapshot();
        drop(calibration);
        restore_mac_calibration_window(&window, original_geometry)?;
        return Ok(snapshot);
    }
    Ok(calibration.snapshot())
}

#[tauri::command]
pub async fn mac_gaze_calibration_start(
    window: tauri::Window,
    state: State<'_, MacCaptureState>,
    session_id: String,
    display_id: String,
) -> Result<MacGazeCalibrationStatus, String> {
    let session_id =
        Uuid::parse_str(&session_id).map_err(|_| "Session identifier is invalid.".to_owned())?;
    let capture = state.status()?;
    if capture.state != "recording"
        || capture.session_id.as_deref() != Some(&session_id.to_string())
    {
        return Err("Gaze calibration requires the matching active recording.".into());
    }
    if !state
        .active_source_ids
        .lock()
        .map_err(|_| "macOS active source state is unavailable")?
        .iter()
        .any(|source| source == &display_id && source.starts_with("display:"))
    {
        return Err("The calibration display is not part of the active capture.".into());
    }
    {
        let calibration = state
            .gaze_calibration
            .lock()
            .map_err(|_| "macOS gaze calibration state is unavailable")?;
        if calibration.status == "calibrating" {
            return Err("Gaze calibration is already running.".into());
        }
    }
    let display_number = display_id
        .strip_prefix("display:")
        .and_then(|value| value.parse::<u32>().ok())
        .ok_or_else(|| "The selected macOS display ID is invalid.".to_owned())?;
    let bounds = MacCaptureEngine::display_bounds(display_number)
        .map_err(|_| "The selected capture display is no longer available.".to_owned())?;
    let monitor = window
        .available_monitors()
        .map_err(|_| "Could not inspect desktop monitor geometry.".to_owned())?
        .into_iter()
        .find(|monitor| {
            monitor.position().x == bounds.x
                && monitor.position().y == bounds.y
                && monitor.size().width == bounds.width
                && monitor.size().height == bounds.height
        })
        .ok_or_else(|| {
            "The selected capture display could not be mapped to a native window monitor; gaze calibration is unavailable.".to_owned()
        })?;
    let original_position = window
        .outer_position()
        .map_err(|_| "Could not read the current calibration window position.")?;
    let original_size = window
        .outer_size()
        .map_err(|_| "Could not read the current calibration window size.")?;
    let geometry_result = window
        .set_position(tauri::Position::Physical(monitor.position().clone()))
        .map_err(|_| "Could not position the gaze calibration window on the selected display.")
        .and_then(|()| {
            window
                .set_size(tauri::Size::Physical(monitor.size().clone()))
                .map_err(|_| "Could not size the gaze calibration window for the selected display.")
        })
        .and_then(|()| {
            window
                .set_fullscreen(true)
                .map_err(|_| "Could not enter fullscreen gaze calibration on the selected display.")
        });
    if let Err(error) = geometry_result {
        let _ = restore_mac_calibration_window(&window, Some((original_position, original_size)));
        return Err(error.to_owned());
    }
    {
        let mut calibration = match state.gaze_calibration.lock() {
            Ok(calibration) => calibration,
            Err(_) => {
                let _ = restore_mac_calibration_window(
                    &window,
                    Some((original_position, original_size)),
                );
                return Err("macOS gaze calibration state is unavailable".into());
            }
        };
        let same_binding = calibration.session_id == Some(session_id)
            && calibration.display_id.as_deref() == Some(display_id.as_str());
        match crate::auth::cached_gaze_calibration(session_id, &display_id) {
            Ok(Some(saved)) => calibration.calibration = Some(saved),
            Ok(None) | Err(_) if !same_binding => calibration.calibration = None,
            Ok(None) | Err(_) => {}
        }
        calibration.session_id = Some(session_id);
        calibration.display_id = Some(display_id);
        calibration.collector = Some(GazeCalibrationCollector::default());
        calibration.status = "calibrating".into();
        calibration.target_started_nanoseconds = Some(MacCaptureEngine::host_time_nanoseconds());
        calibration.original_window_geometry = Some((original_position, original_size));
        calibration.message = Some(
            "Look at each target as it appears. Three confident camera samples are required per target."
                .into(),
        );
    }
    if let Err(error) = set_gaze_frame_interval(state.commands.clone(), session_id, 1_000).await {
        let original_geometry = if let Ok(mut calibration) = state.gaze_calibration.lock() {
            calibration.collector = None;
            calibration.target_started_nanoseconds = None;
            calibration.status = "unavailable".into();
            calibration.message = Some(error.clone());
            calibration.original_window_geometry.take()
        } else {
            None
        };
        let _ = restore_mac_calibration_window(&window, original_geometry);
        return Err(error);
    }
    mac_gaze_calibration_status(window, state)
}

#[tauri::command]
pub async fn mac_gaze_calibration_cancel(
    window: tauri::Window,
    state: State<'_, MacCaptureState>,
) -> Result<MacGazeCalibrationStatus, String> {
    let (session_id, original_geometry) = {
        let mut calibration = state
            .gaze_calibration
            .lock()
            .map_err(|_| "macOS gaze calibration state is unavailable")?;
        let session_id = calibration.session_id;
        let original_geometry = calibration.original_window_geometry.take();
        calibration.collector = None;
        calibration.target_started_nanoseconds = None;
        calibration.status = if calibration.calibration.is_some() {
            "calibrated".into()
        } else {
            "uncalibrated".into()
        };
        calibration.message = Some(
            "Calibration canceled. Only a previously saved calibration can provide screen coordinates."
                .into(),
        );
        (session_id, original_geometry)
    };
    restore_mac_calibration_window(&window, original_geometry)?;
    if let Some(session_id) = session_id {
        set_gaze_frame_interval(state.commands.clone(), session_id, 5_000).await?;
    }
    mac_gaze_calibration_status(window, state)
}

#[tauri::command]
pub async fn mac_gaze_calibration_close(
    window: tauri::Window,
    state: State<'_, MacCaptureState>,
) -> Result<MacGazeCalibrationStatus, String> {
    let (session_id, original_geometry) = {
        let mut calibration = state
            .gaze_calibration
            .lock()
            .map_err(|_| "macOS gaze calibration state is unavailable")?;
        if calibration.status == "calibrating" {
            return Err("Cancel or complete gaze calibration before continuing.".into());
        }
        (
            calibration.session_id,
            calibration.original_window_geometry.take(),
        )
    };
    restore_mac_calibration_window(&window, original_geometry)?;
    if let Some(session_id) = session_id {
        set_gaze_frame_interval(state.commands.clone(), session_id, 5_000).await?;
    }
    mac_gaze_calibration_status(window, state)
}

fn restore_mac_calibration_window(
    window: &tauri::Window,
    original_geometry: Option<(tauri::PhysicalPosition<i32>, tauri::PhysicalSize<u32>)>,
) -> Result<(), String> {
    let Some((position, size)) = original_geometry else {
        return Ok(());
    };
    let fullscreen = window.set_fullscreen(false);
    let size_result = window.set_size(tauri::Size::Physical(size));
    let position_result = window.set_position(tauri::Position::Physical(position));
    fullscreen.map_err(|_| "Could not exit fullscreen gaze calibration.".to_owned())?;
    if size_result.is_err() || position_result.is_err() {
        return Err(
            "Could not restore the original window geometry after gaze calibration.".into(),
        );
    }
    Ok(())
}

async fn set_gaze_frame_interval(
    commands: Sender<WorkerCommand>,
    session_id: Uuid,
    interval_ms: u32,
) -> Result<(), String> {
    let (response, receiver) = mpsc::sync_channel(1);
    commands
        .send(WorkerCommand::SetGazeFrameInterval {
            session_id,
            interval_ms,
            response,
        })
        .map_err(|_| "macOS capture worker has stopped".to_owned())?;
    tauri::async_runtime::spawn_blocking(move || receiver.recv())
        .await
        .map_err(|error| format!("gaze cadence worker failed: {error}"))?
        .map_err(|_| "macOS capture worker did not return a gaze cadence response".to_owned())?
}

async fn request_worker<F>(
    commands: Sender<WorkerCommand>,
    make_command: F,
) -> Result<MacCaptureStatus, String>
where
    F: FnOnce(SyncSender<Result<MacCaptureStatus, String>>) -> WorkerCommand + Send + 'static,
{
    let (response, receiver) = mpsc::sync_channel(1);
    commands
        .send(make_command(response))
        .map_err(|_| "macOS capture worker has stopped".to_owned())?;
    tauri::async_runtime::spawn_blocking(move || receiver.recv())
        .await
        .map_err(|error| format!("capture command worker failed: {error}"))?
        .map_err(|_| "macOS capture worker did not return a response".to_owned())?
}

fn worker_loop(
    commands: Receiver<WorkerCommand>,
    journal: Arc<Mutex<Journal>>,
    evidence_root: PathBuf,
    status: Arc<Mutex<MacCaptureStatus>>,
    gaze_calibration: Arc<Mutex<MacGazeCalibration>>,
) {
    if let Ok(mut state) = status.lock() {
        state.state = "recovering".into();
    }
    recover_staged_segments(&journal, &evidence_root, &status);
    if let Ok(mut state) = status.lock() {
        if state.state == "recovering" {
            state.state = "idle".into();
        }
    }
    let mut active: Option<ActiveCapture> = None;
    loop {
        if active.is_some() {
            let deadline_passed = active.as_ref().is_some_and(|capture| {
                unix_time_seconds().map_or(true, |now| now > capture.recording_deadline)
            });
            if deadline_passed {
                let capture = active.as_ref().expect("active capture checked above");
                let session_id = capture.session_id;
                let origin_nanoseconds = capture.origin_nanoseconds;
                match stop_capture(&mut active, &journal, &status, "deadline") {
                    Ok(_) => set_status(
                        &status,
                        "deadline_reached",
                        Some(session_id),
                        Some(origin_nanoseconds),
                        None,
                    ),
                    Err(error) => set_failure(&status, format!("deadline stop failed: {error}")),
                }
                continue;
            }
            match commands.recv_timeout(Duration::from_millis(1)) {
                Ok(command) => {
                    if handle_command(
                        command,
                        &mut active,
                        &journal,
                        &evidence_root,
                        &status,
                        &gaze_calibration,
                    ) {
                        break;
                    }
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    shutdown_active(&mut active, &journal, &status);
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if let Some(capture) = active.as_mut() {
                match capture.engine.next_event(NATIVE_EVENT_POLL_MS) {
                    Ok(Some(event)) => {
                        handle_native_event(event, capture, &journal, &status);
                    }
                    Ok(None) => {}
                    Err(error) => {
                        set_failure(&status, format!("native capture event error: {error}"));
                        record_unavailable(
                            capture.session_id,
                            capture.origin_nanoseconds,
                            "native:capture",
                            &error.to_string(),
                            None,
                            &journal,
                            &status,
                        );
                    }
                }
                poll_live_frame_tap(capture);
                poll_gaze_frame_tap(capture, &gaze_calibration, &journal);
                poll_ocr_frame_tap(capture);
            }
        } else {
            match commands.recv() {
                Ok(command) => {
                    if handle_command(
                        command,
                        &mut active,
                        &journal,
                        &evidence_root,
                        &status,
                        &gaze_calibration,
                    ) {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    }
}

fn handle_command(
    command: WorkerCommand,
    active: &mut Option<ActiveCapture>,
    journal: &Arc<Mutex<Journal>>,
    evidence_root: &Path,
    status: &Arc<Mutex<MacCaptureStatus>>,
    gaze_calibration: &Arc<Mutex<MacGazeCalibration>>,
) -> bool {
    match command {
        WorkerCommand::Start {
            session_id,
            source_ids,
            process_risk_policy,
            process_risk_unavailable_reason,
            response,
        } => {
            let result = start_capture(
                &session_id,
                &source_ids,
                process_risk_policy,
                process_risk_unavailable_reason,
                active,
                journal,
                evidence_root,
                status,
                gaze_calibration,
            );
            let _ = response.send(result);
            false
        }
        WorkerCommand::Stop { response } => {
            let result = stop_capture(active, journal, status, "user");
            let _ = response.send(result);
            false
        }
        WorkerCommand::SetGazeFrameInterval {
            session_id,
            interval_ms,
            response,
        } => {
            let result = match active.as_mut() {
                Some(capture) if capture.session_id == session_id => {
                    let interval_ms = interval_ms.clamp(1_000, 5_000);
                    capture
                        .engine
                        .set_gaze_analysis_enabled(true, interval_ms)
                        .map_err(|error| error.to_string())
                        .map(|()| {
                            capture.gaze_frame_interval_ms = interval_ms;
                            capture.next_gaze_sample_at =
                                Instant::now() + Duration::from_millis(u64::from(interval_ms));
                        })
                }
                Some(_) => Err("the active macOS capture belongs to another session".into()),
                None => Err("gaze calibration requires an active macOS capture".into()),
            };
            let _ = response.send(result);
            false
        }
        WorkerCommand::StartLiveFrameFeed {
            session_id,
            sender,
            enabled,
            submit_gate,
            response,
        } => {
            let result = match active.as_mut() {
                Some(capture) if capture.session_id == session_id => {
                    if capture.live_frame_tap.is_some() {
                        Err("a macOS live-frame publisher is already attached".into())
                    } else {
                        capture
                            .engine
                            .set_live_frames_enabled(true)
                            .map_err(|error| error.to_string())
                            .map(|()| {
                                capture.live_frame_tap = Some(MacLiveFrameTap {
                                    sender,
                                    enabled,
                                    submit_gate,
                                });
                            })
                    }
                }
                Some(_) => Err("the active macOS capture belongs to another session".into()),
                None => Err("macOS live publishing requires an active capture session".into()),
            };
            let _ = response.send(result);
            false
        }
        WorkerCommand::Shutdown => {
            shutdown_active(active, journal, status);
            true
        }
    }
}

fn start_capture(
    session_text: &str,
    source_ids: &[String],
    process_risk_policy: Option<ProcessRiskPolicySpec>,
    process_risk_unavailable_reason: Option<String>,
    active: &mut Option<ActiveCapture>,
    journal: &Arc<Mutex<Journal>>,
    evidence_root: &Path,
    status: &Arc<Mutex<MacCaptureStatus>>,
    gaze_calibration: &Arc<Mutex<MacGazeCalibration>>,
) -> Result<MacCaptureStatus, String> {
    if active.is_some() {
        return Err("a macOS capture is already active".into());
    }
    let session_id =
        Uuid::parse_str(session_text).map_err(|error| format!("invalid session ID: {error}"))?;
    let recording_deadline;
    {
        let journal = journal
            .lock()
            .map_err(|_| "local journal lock unavailable")?;
        let session = journal
            .local_sessions()
            .map_err(|error| error.to_string())?
            .iter()
            .find(|session| session.id == session_id.to_string())
            .cloned();
        let Some(session) = session else {
            return Err("capture session is not present in the local journal".into());
        };
        if session.status != "admitted" {
            return Err("capture can start only for an admitted session".into());
        }
        if session.recording_deadline <= 0 {
            return Err("session has no authoritative recording deadline".into());
        }
        let now = unix_time_seconds()?;
        if now > session.recording_deadline {
            return Err("session recording deadline has passed".into());
        }
        recording_deadline = session.recording_deadline;
    }

    set_status(status, "starting", Some(session_id), None, None);
    let origin_nanoseconds = MacCaptureEngine::host_time_nanoseconds();
    if origin_nanoseconds == 0 {
        let message = "CoreMedia host clock returned an invalid origin".to_owned();
        set_failure(status, message.clone());
        return Err(message);
    }
    let staging_directory = evidence_root
        .join("native-capture")
        .join(session_id.to_string());
    fs::create_dir_all(&staging_directory).map_err(|error| {
        let message = format!("could not create native capture directory: {error}");
        set_failure(status, message.clone());
        message
    })?;
    if contains_staged_artifacts(&staging_directory)? {
        return Err(
            "native staging contains unresolved MP4/metadata artifacts; automatic continuation is unsafe and files were preserved"
                .into(),
        );
    }
    let session_marker = staging_directory.join(".capture-started.json");
    if session_marker.exists() {
        return Err(
            "native capture staging already has a start marker; restart import is blocked because segment metadata was not journaled durably"
                .into(),
        );
    }
    let mut selected_source_ids = source_ids.to_vec();
    selected_source_ids.sort();
    selected_source_ids.dedup();
    let marker_payload = serde_json::json!({
        "schemaVersion": 1,
        "sessionId": session_id,
        "originNanoseconds": origin_nanoseconds,
        "recordingDeadline": recording_deadline,
        "sourceIds": selected_source_ids,
        "stopped": false,
    });
    let marker_bytes = serde_json::to_vec(&marker_payload).map_err(|error| error.to_string())?;
    let mut marker = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&session_marker)
        .map_err(|error| format!("could not create native session recovery marker: {error}"))?;
    marker
        .write_all(&marker_bytes)
        .and_then(|_| marker.sync_all())
        .map_err(|error| format!("could not persist native session recovery marker: {error}"))?;
    drop(marker);
    File::open(&staging_directory)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| format!("could not sync native session recovery marker: {error}"))?;
    let mut engine =
        match MacCaptureEngine::create(session_id, &staging_directory, origin_nanoseconds) {
            Ok(engine) => engine,
            Err(error) => {
                let message = format!("could not create native capture engine: {error}");
                set_failure(status, message.clone());
                if !contains_staged_artifacts(&staging_directory).unwrap_or(true) {
                    let _ = fs::remove_file(&session_marker);
                }
                return Err(message);
            }
        };
    if let Err(error) = engine.start(source_ids) {
        let message = format!("native capture failed to start: {error}");
        let _ = engine.stop();
        set_failure(status, message.clone());
        if !contains_staged_artifacts(&staging_directory).unwrap_or(true) {
            let _ = fs::remove_file(&session_marker);
        }
        return Err(message);
    }
    if let Err(error) = engine.set_gaze_analysis_enabled(true, 5_000) {
        let message = format!("could not enable bounded macOS gaze sampling: {error}");
        let _ = engine.stop();
        set_failure(status, message.clone());
        return Err(message);
    }
    let camera_source_id = source_ids
        .iter()
        .find(|source| source.starts_with("camera:"))
        .cloned()
        .ok_or_else(|| "macOS recording did not select a camera source".to_owned())?;
    let selected_display_id = source_ids
        .iter()
        .find(|source| source.starts_with("display:"))
        .cloned();
    let (restored_calibration, calibration_restore_warning) = match selected_display_id.as_deref() {
        Some(display_id) => match crate::auth::cached_gaze_calibration(session_id, display_id) {
            Ok(calibration) => (calibration, None),
            Err(error) => (
                None,
                Some(format!("Saved gaze calibration could not be read: {error}")),
            ),
        },
        None => (
            None,
            Some("No captured display is selected for gaze calibration.".into()),
        ),
    };
    if let Ok(mut calibration) = gaze_calibration.lock() {
        if calibration.session_id != Some(session_id)
            || calibration.display_id != selected_display_id
        {
            calibration.calibration = restored_calibration;
        }
        calibration.session_id = Some(session_id);
        calibration.display_id = selected_display_id;
        calibration.collector = None;
        calibration.target_started_nanoseconds = None;
        calibration.status = if calibration_restore_warning.is_some() {
            "unavailable".into()
        } else if calibration.calibration.is_some() {
            "calibrated".into()
        } else {
            "uncalibrated".into()
        };
        calibration.message = Some(if let Some(warning) = calibration_restore_warning {
            warning
        } else if calibration.calibration.is_some() {
            "Restored this session’s calibration for the selected display.".into()
        } else {
            "Complete gaze calibration to enable screen coordinates.".into()
        });
    }
    let gaze_analysis = MacGazeAnalysisWorker::start(
        session_id,
        camera_source_id.clone(),
        origin_nanoseconds,
        Arc::clone(journal),
        Arc::clone(gaze_calibration),
    );
    let ocr_analysis = MacOcrSampler::start(
        session_id,
        origin_nanoseconds,
        Arc::clone(journal),
    );
    *active = Some(ActiveCapture {
        session_id,
        origin_nanoseconds,
        recording_deadline,
        staging_directory,
        engine,
        camera_source_id,
        stop_event: None,
        live_frame_tap: None,
        gaze_analysis: Some(gaze_analysis),
        ocr_analysis: Some(ocr_analysis),
        gaze_frame_interval_ms: 5_000,
        next_gaze_sample_at: Instant::now() + Duration::from_secs(5),
        process_risk: None,
    });
    if unix_time_seconds().map_or(true, |now| now > recording_deadline) {
        let _ = stop_capture(active, journal, status, "deadline");
        set_status(
            status,
            "deadline_reached",
            Some(session_id),
            Some(origin_nanoseconds),
            None,
        );
        return Err("recording deadline passed while native capture was starting".into());
    }
    let started_at_ms = MacCaptureEngine::host_time_nanoseconds()
        .saturating_sub(origin_nanoseconds)
        .checked_div(1_000_000)
        .unwrap_or(0)
        .min(i64::MAX as u64)
        .max(1) as i64;
    let started_payload = serde_json::json!({
        "startedAtMs": started_at_ms,
        "sourceIds": selected_source_ids,
    });
    let started_payload = match serde_json::to_vec(&started_payload) {
        Ok(payload) => payload,
        Err(error) => {
            let _ = stop_capture(active, journal, status, "start_event_failure");
            let message = format!("could not encode durable capture.started event: {error}");
            set_failure(status, message.clone());
            return Err(message);
        }
    };
    if let Err(error) = journal
        .lock()
        .map_err(|_| "local journal lock unavailable".to_owned())
        .and_then(|mut journal| {
            journal
                .append_event_next(
                    session_id,
                    "capture.started",
                    started_at_ms,
                    &started_payload,
                )
                .map(|_| ())
                .map_err(|error| error.to_string())
        })
    {
        let _ = stop_capture(active, journal, status, "start_event_failure");
        let message = format!("native capture started but its journal event failed: {error}");
        set_failure(status, message.clone());
        return Err(message);
    }
    if let Some(capture) = active.as_mut() {
        capture.process_risk = Some(crate::macos_process_risk::MacProcessRiskWorker::start(
            session_id,
            Arc::clone(journal),
            started_at_ms,
            origin_nanoseconds,
            process_risk_policy,
            process_risk_unavailable_reason,
        ));
    }
    set_status(
        status,
        "recording",
        Some(session_id),
        Some(origin_nanoseconds),
        None,
    );
    snapshot_status(status)
}

fn stop_capture(
    active: &mut Option<ActiveCapture>,
    journal: &Arc<Mutex<Journal>>,
    status: &Arc<Mutex<MacCaptureStatus>>,
    reason: &'static str,
) -> Result<MacCaptureStatus, String> {
    let Some(capture) = active.as_mut() else {
        return snapshot_status(status);
    };
    // Stop sampling before the final capture marker so analysis cannot append
    // an observation after the recording has durably stopped.
    drop(capture.process_risk.take());
    let _ = capture.engine.set_gaze_analysis_enabled(false, 5_000);
    drop(capture.gaze_analysis.take());
    if let Some(tap) = capture.live_frame_tap.take() {
        let _gate = tap
            .submit_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tap.enabled.store(false, Ordering::Release);
    }
    let _ = capture.engine.set_live_frames_enabled(false);
    let prior_error = status
        .lock()
        .map_err(|_| "macOS capture status lock unavailable")?
        .last_error
        .clone();
    set_status(
        status,
        "stopping",
        Some(capture.session_id),
        Some(capture.origin_nanoseconds),
        prior_error,
    );
    if capture.stop_event.is_none() {
        let now = MacCaptureEngine::host_time_nanoseconds();
        let stopped_at_ms = now
            .saturating_sub(capture.origin_nanoseconds)
            .checked_div(1_000_000)
            .unwrap_or(0)
            .min(i64::MAX as u64) as i64;
        capture.stop_event = Some(StopEventMetadata {
            stopped_at_ms: stopped_at_ms.max(1),
            reason,
            sequence: None,
        });
    }
    let stop_event = capture
        .stop_event
        .clone()
        .expect("stop event just initialized");
    capture.engine.stop().map_err(|error| {
        let message = format!("native capture stop/finalize failed: {error}");
        set_failure(status, message.clone());
        message
    })?;
    drain_native_events(capture, journal, status)?;
    poll_ocr_frame_tap(capture);
    if let Some(mut ocr) = capture.ocr_analysis.take() {
        for error in ocr.finish() {
            tracing::warn!(%error, "macOS OCR result persistence failed");
        }
    }
    recover_session_staging(
        capture.session_id,
        &capture.staging_directory,
        journal,
        status,
        false,
    );
    if contains_staged_artifacts(&capture.staging_directory)? {
        let message = "capture stopped with unresolved native MP4/sidecar artifacts; local files were preserved";
        set_failure(status, message.to_owned());
        return Err(message.into());
    }
    let stop_payload = serde_json::json!({
        "stoppedAtMs": stop_event.stopped_at_ms,
        "reason": stop_event.reason,
    });
    let stop_payload = serde_json::to_vec(&stop_payload).map_err(|error| error.to_string())?;
    let sequence = if let Some(sequence) = stop_event.sequence {
        sequence
    } else {
        let sequence = journal
            .lock()
            .map_err(|_| "local journal lock unavailable")?
            .append_event_next(
                capture.session_id,
                "capture.stopped",
                stop_event.stopped_at_ms,
                &stop_payload,
            )
            .map_err(|error| format!("could not persist capture stopped event: {error}"))?;
        capture
            .stop_event
            .as_mut()
            .expect("stop event just initialized")
            .sequence = Some(sequence);
        sequence
    };
    write_stopped_marker(
        &capture.staging_directory,
        capture.session_id,
        &stop_event,
        sequence,
    )?;
    let session_id = capture.session_id;
    *active = None;
    let prior_error = status
        .lock()
        .map_err(|_| "macOS capture status lock unavailable")?
        .last_error
        .clone();
    set_status(status, "idle", None, None, prior_error);
    let mut snapshot = snapshot_status(status)?;
    snapshot.session_id = Some(session_id.to_string());
    Ok(snapshot)
}

fn poll_live_frame_tap(capture: &mut ActiveCapture) {
    let Some(tap) = capture.live_frame_tap.as_ref() else {
        return;
    };
    let should_disable = if !tap.enabled.load(Ordering::Acquire) {
        true
    } else {
        match capture.engine.next_live_frame(0) {
            Ok(Some(frame)) => matches!(
                tap.sender.try_send(frame),
                Err(mpsc::TrySendError::Disconnected(_))
            ),
            Ok(None) => false,
            Err(_) => true,
        }
    };
    if should_disable {
        if let Some(tap) = capture.live_frame_tap.take() {
            tap.enabled.store(false, Ordering::Release);
        }
        let _ = capture.engine.set_live_frames_enabled(false);
    }
}

fn poll_ocr_frame_tap(capture: &mut ActiveCapture) {
    let Some(ocr) = capture.ocr_analysis.as_mut() else {
        return;
    };
    // A separate native slot exists for each canonical display. Drain all
    // available samples so a busy first display cannot starve later displays.
    for _ in 0..8 {
        match capture.engine.next_ocr_frame(0) {
            Ok(Some(frame)) => ocr.submit(frame),
            Ok(None) => break,
            Err(_) => {
                tracing::warn!("macOS OCR native queue failed to return a display sample");
                ocr.submit(MacLiveFrame {
                    source_id: "display:unknown".into(),
                    timestamp_nanoseconds: MacCaptureEngine::host_time_nanoseconds(),
                    width: 0,
                    height: 0,
                    bytes_per_row: 0,
                    dropped_before: 0,
                    pixels: Vec::new(),
                });
                break;
            }
        }
    }
}

fn poll_gaze_frame_tap(
    capture: &mut ActiveCapture,
    calibration: &Arc<Mutex<MacGazeCalibration>>,
    journal: &Arc<Mutex<Journal>>,
) {
    if Instant::now() < capture.next_gaze_sample_at {
        return;
    }
    let interval = Duration::from_millis(u64::from(capture.gaze_frame_interval_ms));
    capture.next_gaze_sample_at = Instant::now() + interval;
    let input = match capture.engine.next_gaze_frame(0) {
        Ok(Some(frame)) if frame.source_id == capture.camera_source_id => {
            MacGazeInput::Frame(frame)
        }
        Ok(Some(_)) => MacGazeInput::Unavailable {
            timestamp_ns: MacCaptureEngine::host_time_nanoseconds(),
            reason: "native gaze queue returned a non-camera source".into(),
        },
        Ok(None) => MacGazeInput::Unavailable {
            timestamp_ns: MacCaptureEngine::host_time_nanoseconds(),
            reason: "camera frame was unavailable at the scheduled gaze sample".into(),
        },
        Err(error) => MacGazeInput::Unavailable {
            timestamp_ns: MacCaptureEngine::host_time_nanoseconds(),
            reason: format!("native camera analysis feed failed: {error}"),
        },
    };
    if let Some(worker) = capture.gaze_analysis.as_ref() {
        match worker.submit(input) {
            Ok(()) => {}
            Err(TrySendError::Full(input)) => {
                let timestamp_ns = mac_gaze_input_timestamp(&input);
                persist_mac_gaze_unavailable(
                    journal,
                    capture.session_id,
                    capture.origin_nanoseconds,
                    timestamp_ns,
                    &capture.camera_source_id,
                    "gaze analysis worker queue was full; this camera sample was skipped",
                );
                if let Ok(mut calibration) = calibration.lock() {
                    calibration.message = Some(
                        "A gaze sample was skipped because the bounded analysis queue is busy."
                            .into(),
                    );
                }
            }
            Err(TrySendError::Disconnected(input)) => {
                let timestamp_ns = mac_gaze_input_timestamp(&input);
                persist_mac_gaze_unavailable(
                    journal,
                    capture.session_id,
                    capture.origin_nanoseconds,
                    timestamp_ns,
                    &capture.camera_source_id,
                    "gaze analysis worker is unavailable; this camera sample was skipped",
                );
                if let Ok(mut calibration) = calibration.lock() {
                    calibration.status = "unavailable".into();
                    calibration.collector = None;
                    calibration.target_started_nanoseconds = None;
                    calibration.message = Some("The native gaze analysis worker stopped.".into());
                }
            }
        }
    }
}

fn mac_gaze_input_timestamp(input: &MacGazeInput) -> u64 {
    match input {
        MacGazeInput::Frame(frame) => frame.timestamp_nanoseconds,
        MacGazeInput::Unavailable { timestamp_ns, .. } => *timestamp_ns,
    }
}

fn shutdown_active(
    active: &mut Option<ActiveCapture>,
    journal: &Arc<Mutex<Journal>>,
    status: &Arc<Mutex<MacCaptureStatus>>,
) {
    let _ = stop_capture(active, journal, status, "shutdown");
}

fn drain_native_events(
    capture: &mut ActiveCapture,
    journal: &Arc<Mutex<Journal>>,
    status: &Arc<Mutex<MacCaptureStatus>>,
) -> Result<(), String> {
    loop {
        match capture.engine.next_event(0) {
            Ok(Some(event)) => handle_native_event(event, capture, journal, status),
            Ok(None) => return Ok(()),
            Err(error) => {
                let message = format!("could not drain finalized capture events: {error}");
                set_failure(status, message.clone());
                return Err(message);
            }
        }
    }
}

fn handle_native_event(
    event: MacCaptureEvent,
    capture: &ActiveCapture,
    journal: &Arc<Mutex<Journal>>,
    status: &Arc<Mutex<MacCaptureStatus>>,
) {
    match event {
        MacCaptureEvent::SegmentFinalized {
            object_id,
            source_id,
            segment_index,
            started_at_ms,
            ended_at_ms,
            content_type,
            path,
            size_bytes,
        } => {
            let imported = import_finalized_segment(
                capture.session_id,
                &capture.staging_directory,
                journal,
                object_id,
                &source_id,
                segment_index,
                started_at_ms,
                ended_at_ms,
                &content_type,
                &path,
                size_bytes,
            );
            match imported {
                Ok((media_path, sidecar_path)) => {
                    increment_counter(status, |state| state.imported_segments += 1);
                    let range = normalized_coverage(
                        source_id,
                        started_at_ms,
                        ended_at_ms,
                        CoverageState::Captured,
                    );
                    if let Err(error) = record_coverage(capture.session_id, &range, journal) {
                        set_failure(
                            status,
                            format!("could not persist imported segment coverage: {error}"),
                        );
                    } else {
                        remove_imported_staging_pair(&media_path, &sidecar_path);
                    }
                }
                Err(error) => {
                    set_failure(status, error.clone());
                    record_unavailable(
                        capture.session_id,
                        capture.origin_nanoseconds,
                        &source_id,
                        &error,
                        Some(&path),
                        journal,
                        status,
                    );
                }
            }
        }
        MacCaptureEvent::CoverageGap {
            source_id,
            started_at_ms,
            ended_at_ms,
            reason,
        } => {
            let range =
                normalized_coverage(source_id, started_at_ms, ended_at_ms, CoverageState::Gap);
            record_coverage_event(
                capture.session_id,
                &range,
                "capture.coverage_gap",
                &reason,
                None,
                journal,
                status,
            );
        }
        MacCaptureEvent::SourceFailure {
            source_id,
            reason,
            preserved_temporary_file,
        } => {
            set_failure(
                status,
                format!("capture source {source_id} failed: {reason}"),
            );
            record_unavailable(
                capture.session_id,
                capture.origin_nanoseconds,
                &source_id,
                &reason,
                preserved_temporary_file.as_deref(),
                journal,
                status,
            );
        }
        MacCaptureEvent::InputActivityWindow {
            started_at_ns,
            ended_at_ns,
            state,
            counts,
            reason,
        } => {
            let payload = serde_json::json!({
                "sourceId": "input:macos",
                "startedAtNs": started_at_ns,
                "endedAtNs": ended_at_ns,
                "state": state,
                "counts": counts,
                "reason": reason,
                "provenance": {
                    "componentId": "proctoring.native.activity",
                    "componentVersion": env!("CARGO_PKG_VERSION"),
                    "policyVersion": null,
                    "configurationId": "input-count-window-v1",
                },
            });
            let occurred_at_ms = ended_at_ns
                .checked_div(1_000_000)
                .unwrap_or(0)
                .min(i64::MAX as u64) as i64;
            let result = serde_json::to_vec(&payload)
                .map_err(|error| error.to_string())
                .and_then(|encoded| {
                    journal
                        .lock()
                        .map_err(|_| "local journal lock unavailable".to_owned())?
                        .append_event_next(
                            capture.session_id,
                            "analysis.input_activity",
                            occurred_at_ms.saturating_add(1).max(1),
                            &encoded,
                        )
                        .map(|_| ())
                        .map_err(|error| error.to_string())
                });
            if let Err(error) = result {
                set_failure(
                    status,
                    format!("could not persist macOS input activity: {error}"),
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn import_finalized_segment(
    session_id: Uuid,
    staging_directory: &Path,
    journal: &Arc<Mutex<Journal>>,
    object_id: Uuid,
    source_id: &str,
    segment_index: u64,
    started_at_ms: i64,
    ended_at_ms: i64,
    content_type: &str,
    path: &str,
    expected_size: i64,
) -> Result<(PathBuf, PathBuf), String> {
    let source_path = PathBuf::from(path);
    let sidecar_path = sidecar_path_for(&source_path)?;
    let sidecar_bytes = fs::read(&sidecar_path)
        .map_err(|error| format!("could not read finalized segment metadata sidecar: {error}"))?;
    if sidecar_bytes.len() > 64 * 1024 {
        return Err("segment metadata sidecar exceeds 64 KiB".into());
    }
    let sidecar: StagedSegmentMetadata = serde_json::from_slice(&sidecar_bytes)
        .map_err(|error| format!("segment metadata sidecar is malformed: {error}"))?;
    if sidecar.object_id != object_id
        || sidecar.source_id != source_id
        || sidecar.segment_index != segment_index
        || sidecar.started_at_ms != started_at_ms
        || sidecar.ended_at_ms != ended_at_ms
        || sidecar.content_type != content_type
        || sidecar.size_bytes != expected_size.max(0) as u64
    {
        return Err("native segment event does not match its durable metadata sidecar".into());
    }
    import_staged_pair(
        session_id,
        staging_directory,
        &source_path,
        &sidecar_path,
        &sidecar,
        journal,
    )
}

fn import_staged_pair(
    session_id: Uuid,
    staging_directory: &Path,
    media_path: &Path,
    sidecar_path: &Path,
    sidecar: &StagedSegmentMetadata,
    journal: &Arc<Mutex<Journal>>,
) -> Result<(PathBuf, PathBuf), String> {
    if sidecar.schema_version != 1 || sidecar.session_id != session_id {
        return Err("segment sidecar has an unsupported schema or session binding".into());
    }
    if sidecar.size_bytes == 0 {
        return Err("segment sidecar reports an empty MP4".into());
    }
    if sidecar.content_type != "video/mp4" && sidecar.content_type != "audio/mp4" {
        return Err(format!(
            "refusing sidecar content type {}",
            sidecar.content_type
        ));
    }
    if sidecar.started_at_ms < 0 || sidecar.ended_at_ms <= sidecar.started_at_ms {
        return Err("segment sidecar has an invalid timeline interval".into());
    }
    let media_name = media_path.file_name().and_then(|name| name.to_str());
    let media_object_id = media_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| Uuid::parse_str(stem).ok());
    if media_name != Some(sidecar.media_file_name.as_str())
        || media_object_id != Some(sidecar.object_id)
    {
        return Err("segment sidecar media filename does not match its object ID".into());
    }
    if sidecar_path != sidecar_path_for(media_path)? {
        return Err("segment metadata sidecar is not adjacent to its MP4".into());
    }
    let staging_directory = staging_directory
        .canonicalize()
        .map_err(|error| format!("could not resolve native capture directory: {error}"))?;
    let source_path = media_path
        .canonicalize()
        .map_err(|error| format!("could not resolve finalized native MP4: {error}"))?;
    let resolved_sidecar = sidecar_path
        .canonicalize()
        .map_err(|error| format!("could not resolve metadata sidecar: {error}"))?;
    if !source_path.starts_with(&staging_directory)
        || !resolved_sidecar.starts_with(&staging_directory)
    {
        return Err("segment pair is outside its session staging directory".into());
    }
    let file_metadata = fs::metadata(&source_path)
        .map_err(|error| format!("could not inspect finalized native MP4: {error}"))?;
    if !file_metadata.is_file() || file_metadata.len() != sidecar.size_bytes {
        return Err("finalized MP4 size does not match its durable sidecar".into());
    }
    let input = File::open(&source_path)
        .map_err(|error| format!("could not open finalized native MP4: {error}"))?;
    let started_at_ms = sidecar.started_at_ms.max(1);
    let ended_at_ms = sidecar.ended_at_ms.max(started_at_ms.saturating_add(1));
    journal
        .lock()
        .map_err(|_| "local journal lock unavailable")?
        .finalize_segment(
            session_id,
            sidecar.object_id,
            &sidecar.source_id,
            sidecar.segment_index,
            started_at_ms,
            ended_at_ms,
            &sidecar.content_type,
            input,
        )
        .map_err(|error| format!("could not import finalized MP4 into local journal: {error}"))?;
    Ok((source_path, resolved_sidecar))
}

fn sidecar_path_for(media_path: &Path) -> Result<PathBuf, String> {
    let stem = media_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| "staged MP4 has no valid filename".to_owned())?;
    Ok(media_path.with_file_name(format!("{stem}.metadata.json")))
}

fn remove_imported_staging_pair(media_path: &Path, sidecar_path: &Path) {
    // Journal has fsynced its own copy before this cleanup. Failures leave
    // either artifact available for idempotent recovery on the next launch.
    let _ = fs::remove_file(media_path);
    let _ = fs::remove_file(sidecar_path);
}

fn recover_staged_segments(
    journal: &Arc<Mutex<Journal>>,
    evidence_root: &Path,
    status: &Arc<Mutex<MacCaptureStatus>>,
) {
    let staging_root = evidence_root.join("native-capture");
    if !staging_root.exists() {
        return;
    }
    let entries = match fs::read_dir(&staging_root) {
        Ok(entries) => entries,
        Err(error) => {
            set_failure(
                status,
                format!("could not scan native capture recovery directory: {error}"),
            );
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                set_failure(
                    status,
                    format!("could not read native capture recovery entry: {error}"),
                );
                continue;
            }
        };
        let session_directory = entry.path();
        let is_directory = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        if !is_directory {
            set_failure(
                status,
                format!(
                    "orphan native staging artifact has no session directory: {}",
                    session_directory.display()
                ),
            );
            continue;
        }
        let session_id = entry
            .file_name()
            .to_str()
            .and_then(|name| Uuid::parse_str(name).ok());
        let Some(session_id) = session_id else {
            if contains_staged_artifacts(&session_directory).unwrap_or(true) {
                set_failure(
                    status,
                    format!(
                        "native staging directory has no valid session ID: {}",
                        session_directory.display()
                    ),
                );
            }
            continue;
        };
        recover_session_staging(session_id, &session_directory, journal, status, true);
    }
}

fn recover_session_staging(
    session_id: Uuid,
    session_directory: &Path,
    journal: &Arc<Mutex<Journal>>,
    status: &Arc<Mutex<MacCaptureStatus>>,
    recover_interruption: bool,
) {
    if recover_interruption {
        if let Err(error) = recover_abandoned_capture(session_id, session_directory, journal) {
            set_failure(
                status,
                format!("could not record interrupted macOS capture: {error}"),
            );
        }
    }
    let mut media_files = Vec::new();
    let mut sidecars = Vec::new();
    let mut pending_sidecars = Vec::new();
    if let Err(error) = collect_staged_files(
        session_directory,
        &mut media_files,
        &mut sidecars,
        &mut pending_sidecars,
    ) {
        set_failure(
            status,
            format!("could not inspect session staging files: {error}"),
        );
        return;
    }
    let mut matched_sidecars = std::collections::HashSet::new();
    for media_path in media_files {
        let file_name = media_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if file_name.ends_with(".pending.mp4") {
            set_failure(
                status,
                format!(
                    "unfinished native MP4 was preserved: {}",
                    media_path.display()
                ),
            );
            continue;
        }
        let sidecar_path = match sidecar_path_for(&media_path) {
            Ok(path) => path,
            Err(error) => {
                set_failure(status, error);
                continue;
            }
        };
        if !sidecar_path.is_file() {
            set_failure(
                status,
                format!(
                    "finalized native MP4 has no durable metadata sidecar: {}",
                    media_path.display()
                ),
            );
            continue;
        }
        matched_sidecars.insert(sidecar_path.clone());
        let sidecar_bytes = match fs::read(&sidecar_path) {
            Ok(bytes) if bytes.len() <= 64 * 1024 => bytes,
            Ok(_) => {
                set_failure(
                    status,
                    format!(
                        "metadata sidecar exceeds 64 KiB: {}",
                        sidecar_path.display()
                    ),
                );
                continue;
            }
            Err(error) => {
                set_failure(
                    status,
                    format!(
                        "could not read metadata sidecar {}: {error}",
                        sidecar_path.display()
                    ),
                );
                continue;
            }
        };
        let sidecar: StagedSegmentMetadata = match serde_json::from_slice(&sidecar_bytes) {
            Ok(sidecar) => sidecar,
            Err(error) => {
                set_failure(
                    status,
                    format!(
                        "malformed metadata sidecar {}: {error}",
                        sidecar_path.display()
                    ),
                );
                continue;
            }
        };
        let imported = import_staged_pair(
            session_id,
            session_directory,
            &media_path,
            &sidecar_path,
            &sidecar,
            journal,
        );
        match imported {
            Ok((resolved_media, resolved_sidecar)) => {
                let range = normalized_coverage(
                    sidecar.source_id.clone(),
                    sidecar.started_at_ms,
                    sidecar.ended_at_ms,
                    CoverageState::Captured,
                );
                match record_coverage(session_id, &range, journal) {
                    Ok(()) => {
                        increment_counter(status, |state| {
                            state.imported_segments += 1;
                            state.coverage_records += 1;
                        });
                        remove_imported_staging_pair(&resolved_media, &resolved_sidecar);
                    }
                    Err(error) => set_failure(
                        status,
                        format!(
                            "imported segment coverage remains unjournaled; staging pair preserved: {error}"
                        ),
                    ),
                }
            }
            Err(error) => set_failure(
                status,
                format!("staged MP4/metadata pair was preserved and not imported: {error}"),
            ),
        }
    }
    for sidecar in sidecars {
        if !matched_sidecars.contains(&sidecar) {
            set_failure(
                status,
                format!(
                    "orphan segment metadata sidecar was preserved: {}",
                    sidecar.display()
                ),
            );
        }
    }
    for sidecar in pending_sidecars {
        set_failure(
            status,
            format!(
                "incomplete segment metadata sidecar was preserved: {}",
                sidecar.display()
            ),
        );
    }
}

/// Turn an abandoned start marker into durable interruption/stop events. The
/// event timestamp is persisted to the marker before either outbox write, so a
/// second crash cannot create a duplicate event at a later timestamp.
fn recover_abandoned_capture(
    session_id: Uuid,
    session_directory: &Path,
    journal: &Arc<Mutex<Journal>>,
) -> Result<(), String> {
    let marker_path = session_directory.join(".capture-started.json");
    if !marker_path.exists() {
        return Ok(());
    }
    let bytes = fs::read(&marker_path)
        .map_err(|error| format!("could not read capture recovery marker: {error}"))?;
    if bytes.len() > 64 * 1024 {
        return Err("capture recovery marker exceeds 64 KiB".into());
    }
    let mut marker: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("capture recovery marker is malformed: {error}"))?;
    let session_text = session_id.to_string();
    if marker.get("sessionId").and_then(serde_json::Value::as_str) != Some(session_text.as_str()) {
        return Err("capture recovery marker session binding does not match".into());
    }
    if marker.get("stopped").and_then(serde_json::Value::as_bool) == Some(true) {
        remove_stale_capture_marker_temps(session_directory)?;
        return Ok(());
    }
    if marker.get("stopped").and_then(serde_json::Value::as_bool) != Some(false) {
        return Err("capture recovery marker has no valid stopped state".into());
    }

    let source_ids = marker
        .get("sourceIds")
        .and_then(serde_json::Value::as_array)
        .map(|values| {
            values
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .filter(|source| !source.is_empty() && source.len() <= 128)
                        .map(str::to_owned)
                        .ok_or_else(|| {
                            "capture recovery marker has an invalid source ID".to_owned()
                        })
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?
        .unwrap_or_default();
    if source_ids.len() > 32 {
        return Err("capture recovery marker has too many sources".into());
    }
    let event_at_ms = match marker
        .get("interruptionEventAtMs")
        .and_then(serde_json::Value::as_i64)
    {
        Some(value) if value > 0 => value,
        Some(_) => {
            return Err("capture recovery marker has an invalid interruption timestamp".into())
        }
        None => {
            let mut journal = journal
                .lock()
                .map_err(|_| "local journal lock unavailable")?;
            let timestamp = journal
                .latest_event_time_ms(session_id)
                .map_err(|error| error.to_string())?
                .saturating_add(1)
                .max(1);
            drop(journal);
            marker["interruptionEventAtMs"] = serde_json::Value::from(timestamp);
            persist_capture_marker(session_directory, &marker)?;
            timestamp
        }
    };
    remove_stale_capture_marker_temps(session_directory)?;

    let interrupted = serde_json::to_vec(&serde_json::json!({
        "reason": "application_restart",
        "sourceIds": source_ids,
        "intervalKnown": false,
        "stoppedAtMs": event_at_ms,
    }))
    .map_err(|error| error.to_string())?;
    let stopped = serde_json::to_vec(&serde_json::json!({
        "stoppedAtMs": event_at_ms,
        "reason": "process_restart",
    }))
    .map_err(|error| error.to_string())?;
    let mut journal = journal
        .lock()
        .map_err(|_| "local journal lock unavailable")?;
    if !journal
        .event_exists_exact(session_id, "capture.interrupted", event_at_ms, &interrupted)
        .map_err(|error| error.to_string())?
    {
        journal
            .append_event_next(session_id, "capture.interrupted", event_at_ms, &interrupted)
            .map_err(|error| format!("could not persist capture interruption: {error}"))?;
    }
    if !journal
        .event_exists_exact(session_id, "capture.stopped", event_at_ms, &stopped)
        .map_err(|error| error.to_string())?
    {
        journal
            .append_event_next(session_id, "capture.stopped", event_at_ms, &stopped)
            .map_err(|error| format!("could not persist interrupted capture stop: {error}"))?;
    }
    let sequence = journal
        .final_event_sequence(session_id)
        .map_err(|error| error.to_string())?;
    drop(journal);
    write_stopped_marker(
        session_directory,
        session_id,
        &StopEventMetadata {
            stopped_at_ms: event_at_ms,
            reason: "process_restart",
            sequence: Some(sequence),
        },
        sequence,
    )
}

fn persist_capture_marker(
    session_directory: &Path,
    marker: &serde_json::Value,
) -> Result<(), String> {
    let marker_path = session_directory.join(".capture-started.json");
    let bytes = serde_json::to_vec(marker).map_err(|error| error.to_string())?;
    let temporary_path = session_directory.join(format!(".capture-marker-{}.tmp", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary_path)
        .map_err(|error| format!("could not create recovery marker temporary file: {error}"))?;
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|error| format!("could not persist recovery marker: {error}"))?;
    drop(file);
    fs::rename(&temporary_path, &marker_path)
        .map_err(|error| format!("could not atomically update recovery marker: {error}"))?;
    File::open(session_directory)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| format!("could not sync recovery marker directory: {error}"))
}

fn remove_stale_capture_marker_temps(session_directory: &Path) -> Result<(), String> {
    for entry in fs::read_dir(session_directory)
        .map_err(|error| format!("could not inspect capture marker directory: {error}"))?
    {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if (name.starts_with(".capture-stop-") && name.ends_with(".pending"))
            || (name.starts_with(".capture-marker-") && name.ends_with(".tmp"))
        {
            fs::remove_file(entry.path()).map_err(|error| {
                format!("could not remove stale capture marker temporary file: {error}")
            })?;
        }
    }
    Ok(())
}

fn collect_staged_files(
    directory: &Path,
    media_files: &mut Vec<PathBuf>,
    sidecars: &mut Vec<PathBuf>,
    pending_sidecars: &mut Vec<PathBuf>,
) -> Result<(), String> {
    for entry in fs::read_dir(directory)
        .map_err(|error| format!("could not read {}: {error}", directory.display()))?
    {
        let entry = entry.map_err(|error| format!("could not read staging entry: {error}"))?;
        let file_type = entry.file_type().map_err(|error| error.to_string())?;
        let path = entry.path();
        if file_type.is_dir() {
            collect_staged_files(&path, media_files, sidecars, pending_sidecars)?;
        } else if file_type.is_file() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.ends_with(".metadata.json") {
                sidecars.push(path);
            } else if name.ends_with(".metadata.pending")
                || (name.starts_with(".capture-stop-") && name.ends_with(".pending"))
            {
                pending_sidecars.push(path);
            } else if name.ends_with(".mp4") {
                media_files.push(path);
            }
        } else if file_type.is_symlink() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.ends_with(".mp4")
                || name.ends_with(".metadata.json")
                || name.ends_with(".metadata.pending")
            {
                return Err(format!(
                    "staged evidence symlink requires manual reconciliation: {}",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

fn contains_staged_artifacts(directory: &Path) -> Result<bool, String> {
    let mut media = Vec::new();
    let mut sidecars = Vec::new();
    let mut pending_sidecars = Vec::new();
    collect_staged_files(directory, &mut media, &mut sidecars, &mut pending_sidecars)?;
    Ok(!media.is_empty() || !sidecars.is_empty() || !pending_sidecars.is_empty())
}

fn record_unavailable(
    session_id: Uuid,
    origin_nanoseconds: u64,
    source_id: &str,
    reason: &str,
    preserved_file: Option<&str>,
    journal: &Arc<Mutex<Journal>>,
    status: &Arc<Mutex<MacCaptureStatus>>,
) {
    let now = MacCaptureEngine::host_time_nanoseconds();
    let offset_ms = now.saturating_sub(origin_nanoseconds) / 1_000_000;
    let started_at_ms = offset_ms.min(i64::MAX as u64) as i64;
    let range = normalized_coverage(
        source_id.to_owned(),
        started_at_ms,
        started_at_ms.saturating_add(1),
        CoverageState::Unavailable,
    );
    record_coverage_event(
        session_id,
        &range,
        "capture.source_failure",
        reason,
        preserved_file,
        journal,
        status,
    );
}

fn normalized_coverage(
    source_id: String,
    started_at_ms: i64,
    ended_at_ms: i64,
    state: CoverageState,
) -> CoverageRange {
    let started_at_ms = started_at_ms.max(1);
    CoverageRange {
        source_id,
        started_at_ms,
        ended_at_ms: ended_at_ms.max(started_at_ms.saturating_add(1)),
        state,
    }
}

fn record_coverage(
    session_id: Uuid,
    range: &CoverageRange,
    journal: &Arc<Mutex<Journal>>,
) -> Result<(), String> {
    journal
        .lock()
        .map_err(|_| "local journal lock unavailable".to_owned())?
        .record_coverage(session_id, range)
        .map_err(|error| error.to_string())
}

fn record_coverage_event(
    session_id: Uuid,
    range: &CoverageRange,
    kind: &str,
    reason: &str,
    preserved_file: Option<&str>,
    journal: &Arc<Mutex<Journal>>,
    status: &Arc<Mutex<MacCaptureStatus>>,
) {
    let mut payload = serde_json::json!({
        "sourceId": range.source_id,
        "startedAtMs": range.started_at_ms,
        "endedAtMs": range.ended_at_ms,
        "state": match &range.state {
            CoverageState::Captured => "captured",
            CoverageState::Gap => "gap",
            CoverageState::Unavailable => "unavailable",
        },
        "reason": reason,
    });
    if let Some(path) = preserved_file {
        payload["preservedTemporaryFile"] = serde_json::Value::String(path.to_owned());
    }
    let encoded = serde_json::to_vec(&payload).map_err(|error| error.to_string());
    let result = journal
        .lock()
        .map_err(|_| "local journal lock unavailable".to_owned())
        .and_then(|mut journal| {
            journal
                .record_coverage(session_id, range)
                .map_err(|error| error.to_string())?;
            let encoded = encoded?;
            journal
                .append_event_next(session_id, kind, range.started_at_ms.max(1), &encoded)
                .map(|_| ())
                .map_err(|error| error.to_string())
        });
    match result {
        Ok(()) => increment_counter(status, |state| state.coverage_records += 1),
        Err(error) => set_failure(
            status,
            format!("could not persist capture coverage/event: {error}"),
        ),
    }
}

fn set_status(
    status: &Arc<Mutex<MacCaptureStatus>>,
    state_name: &str,
    session_id: Option<Uuid>,
    origin_nanoseconds: Option<u64>,
    last_error: Option<String>,
) {
    if let Ok(mut status) = status.lock() {
        status.state = state_name.into();
        status.session_id = session_id.map(|id| id.to_string());
        status.origin_nanoseconds = origin_nanoseconds;
        status.last_error = last_error;
    }
}

fn set_failure(status: &Arc<Mutex<MacCaptureStatus>>, message: String) {
    if let Ok(mut status) = status.lock() {
        status.last_error = Some(message);
        if status.state == "starting" || status.state == "stopping" || status.state == "recovering"
        {
            status.state = "failed".into();
        }
    }
}

fn increment_counter(
    status: &Arc<Mutex<MacCaptureStatus>>,
    update: impl FnOnce(&mut MacCaptureStatus),
) {
    if let Ok(mut status) = status.lock() {
        update(&mut status);
    }
}

fn snapshot_status(status: &Arc<Mutex<MacCaptureStatus>>) -> Result<MacCaptureStatus, String> {
    status
        .lock()
        .map(|status| status.clone())
        .map_err(|_| "macOS capture status lock unavailable".into())
}

fn unix_time_seconds() -> Result<i64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .map_err(|error| format!("system clock is before Unix epoch: {error}"))
}

fn write_stopped_marker(
    session_directory: &Path,
    session_id: Uuid,
    stop_event: &StopEventMetadata,
    event_sequence: i64,
) -> Result<(), String> {
    let session_text = session_id.to_string();
    let marker_path = session_directory.join(".capture-started.json");
    let marker_bytes = fs::read(&marker_path)
        .map_err(|error| format!("could not read capture recovery marker before stop: {error}"))?;
    let mut marker: serde_json::Value = serde_json::from_slice(&marker_bytes)
        .map_err(|error| format!("capture recovery marker is malformed: {error}"))?;
    if marker.get("sessionId").and_then(serde_json::Value::as_str) != Some(session_text.as_str()) {
        return Err("capture recovery marker session binding does not match".into());
    }
    marker["stopped"] = serde_json::Value::Bool(true);
    marker["stoppedAtMs"] = serde_json::Value::from(stop_event.stopped_at_ms);
    marker["stopReason"] = serde_json::Value::String(stop_event.reason.into());
    marker["captureStoppedSequence"] = serde_json::Value::from(event_sequence);
    let encoded = serde_json::to_vec(&marker).map_err(|error| error.to_string())?;
    let temporary_path =
        session_directory.join(format!(".capture-stop-{}.pending", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary_path)
        .map_err(|error| format!("could not create stopped marker temporary file: {error}"))?;
    file.write_all(&encoded)
        .and_then(|_| file.sync_all())
        .map_err(|error| format!("could not persist stopped marker: {error}"))?;
    drop(file);
    fs::rename(&temporary_path, &marker_path)
        .map_err(|error| format!("could not atomically finalize stopped marker: {error}"))?;
    File::open(session_directory)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| format!("could not sync stopped marker directory: {error}"))
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    use proctoring_client_core::Journal;

    fn scratch_dir() -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("proctoring-macos-recovery-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn abandoned_capture_is_sealed_with_idempotent_interruption_events() {
        let scratch = scratch_dir();
        let session_id = Uuid::new_v4();
        let session_directory = scratch.join(session_id.to_string());
        fs::create_dir_all(&session_directory).unwrap();
        let mut local = Journal::open_with_media_root(
            scratch.join("journal.sqlite3"),
            scratch.join("evidence"),
        )
        .unwrap();
        local.admit(session_id, 10_000, 20_000).unwrap();
        local
            .append_event_next(session_id, "session.admitted", 1_000, b"{}")
            .unwrap();
        let journal = Arc::new(Mutex::new(local));
        fs::write(
            session_directory.join(".capture-started.json"),
            serde_json::to_vec(&serde_json::json!({
                "schemaVersion": 1,
                "sessionId": session_id,
                "originNanoseconds": 123,
                "recordingDeadline": 10_000,
                "sourceIds": ["display:1", "camera:front"],
                "stopped": false,
            }))
            .unwrap(),
        )
        .unwrap();

        recover_abandoned_capture(session_id, &session_directory, &journal).unwrap();
        let mut local = journal.lock().unwrap();
        let first_sequence = local.final_event_sequence(session_id).unwrap();
        assert_eq!(first_sequence, 3);
        let events = local.pending_session_events(session_id, 10).unwrap();
        assert_eq!(events[1].kind, "capture.interrupted");
        assert_eq!(events[1].occurred_at_ms, 1_001);
        assert_eq!(events[1].payload["intervalKnown"], false);
        assert_eq!(
            events[1].payload["sourceIds"],
            serde_json::json!(["display:1", "camera:front"])
        );
        assert_eq!(events[2].kind, "capture.stopped");
        drop(local);

        recover_abandoned_capture(session_id, &session_directory, &journal).unwrap();
        let local = journal.lock().unwrap();
        assert_eq!(
            local.final_event_sequence(session_id).unwrap(),
            first_sequence
        );
        let marker: serde_json::Value = serde_json::from_slice(
            &fs::read(session_directory.join(".capture-started.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(marker["stopped"], true);
        assert_eq!(marker["stopReason"], "process_restart");
        assert_eq!(marker["captureStoppedSequence"], first_sequence);
        drop(local);
        fs::remove_dir_all(scratch).unwrap();
    }
}
