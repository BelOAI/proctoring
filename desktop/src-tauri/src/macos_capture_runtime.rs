//! macOS-only capture lifecycle and finalized-media import runtime.
//!
//! The runtime owns `MacCaptureEngine` on one dedicated std worker thread.
//! Tauri commands communicate with that worker through a bounded-latency
//! command channel; the Tauri async executor never performs capture, encoding,
//! or segment file hashing.

use crate::macos_capture::{
    MacCaptureEngine, MacCaptureEvent, MacLiveAudio, MacLiveFrame, MacSource,
};
#[path = "macos_ocr.rs"]
mod macos_ocr;
use crate::participant_error::ParticipantError;
use macos_ocr::MacOcrSampler;
use proctoring_analysis_runtime::gaze::{
    CalibrationTarget, GazeAnalyzer, GazeBackend, GazeBackendAvailability, GazeCalibration,
    GazeCalibrationCollector, GazeFeatures, GazeObservation, GazeProvenance, GazeState,
    MediaPipeGazeBackend,
};
use proctoring_client_core::{FailureReason, Journal};
use proctoring_contracts::{
    fmp4::{self, TrackKind},
    CoverageRange, CoverageState, ProcessRiskPolicySpec,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender, SyncSender, TrySendError},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tauri::{Manager, State};
use uuid::Uuid;

const NATIVE_EVENT_POLL_MS: u32 = 100;
pub(crate) const MAC_LIVE_FRAME_QUEUE_CAPACITY: usize = 2;
const MAC_LIVE_AUDIO_QUEUE_CAPACITY: usize = 25;
const MAC_LIVE_CAMERA_QUEUE_CAPACITY: usize = 2;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MacCaptureStatus {
    pub state: String,
    pub session_id: Option<String>,
    pub origin_nanoseconds: Option<u64>,
    pub recording_id: Option<String>,
    pub source_ids: Vec<String>,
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
            recording_id: None,
            source_ids: Vec::new(),
            last_error: None,
            imported_segments: 0,
            coverage_records: 0,
        }
    }
}

pub struct MacCaptureState {
    commands: Sender<WorkerCommand>,
    preview_requested: Arc<AtomicBool>,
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
    pub backend_availability: GazeBackendAvailability,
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
            backend_availability: MediaPipeGazeBackend::availability(),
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
            preview_requested: Arc::new(AtomicBool::new(false)),
            status,
            journal,
            evidence_root,
            worker: Mutex::new(Some(worker)),
            gaze_calibration,
            active_source_ids,
        })
    }

    pub(crate) async fn preview(
        &self,
        recording_id: String,
        source_ids: Vec<String>,
    ) -> Result<Vec<(String, crate::recording_preview::Sample)>, String> {
        if self.preview_requested.swap(true, Ordering::AcqRel) {
            return Ok(Vec::new());
        }
        let (response, receiver) = mpsc::sync_channel(1);
        if self
            .commands
            .send(WorkerCommand::Preview {
                recording_id,
                source_ids,
                response,
                pending: self.preview_requested.clone(),
            })
            .is_err()
        {
            self.preview_requested.store(false, Ordering::Release);
            return Err("macOS capture worker has stopped.".into());
        }
        tauri::async_runtime::spawn_blocking(move || {
            receiver.recv_timeout(Duration::from_millis(500))
        })
        .await
        .map_err(|_| "macOS preview worker is unavailable.".to_owned())?
        .unwrap_or(Ok(Vec::new()))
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
        recording_id: String,
        source_id: String,
        include_microphone: bool,
        include_camera: bool,
        include_system_audio: bool,
    ) -> Result<MacLiveFrameFeed, String> {
        let (sender, receiver) = mpsc::sync_channel(MAC_LIVE_FRAME_QUEUE_CAPACITY);
        let enabled = Arc::new(AtomicBool::new(true));
        let submit_gate = Arc::new(Mutex::new(()));
        let (audio_sender, audio_receiver) = if include_microphone {
            let (sender, receiver) = mpsc::sync_channel(MAC_LIVE_AUDIO_QUEUE_CAPACITY);
            (Some(sender), Some(receiver))
        } else {
            (None, None)
        };
        let audio_dropped = Arc::new(AtomicU64::new(0));
        let (camera_sender, camera_receiver) = if include_camera {
            let (sender, receiver) = mpsc::sync_channel(MAC_LIVE_CAMERA_QUEUE_CAPACITY);
            (Some(sender), Some(receiver))
        } else {
            (None, None)
        };
        let camera_dropped = Arc::new(AtomicU64::new(0));
        let (system_audio_sender, system_audio_receiver) = if include_system_audio {
            let (sender, receiver) = mpsc::sync_channel(MAC_LIVE_AUDIO_QUEUE_CAPACITY);
            (Some(sender), Some(receiver))
        } else {
            (None, None)
        };
        let system_audio_dropped = Arc::new(AtomicU64::new(0));
        let (response, result) = mpsc::sync_channel(1);
        self.commands
            .send(WorkerCommand::StartLiveFrameFeed {
                session_id,
                recording_id,
                source_id,
                sender,
                enabled: Arc::clone(&enabled),
                submit_gate: Arc::clone(&submit_gate),
                audio_sender,
                audio_dropped: Arc::clone(&audio_dropped),
                camera_sender,
                camera_dropped: Arc::clone(&camera_dropped),
                system_audio_sender,
                system_audio_dropped: Arc::clone(&system_audio_dropped),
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
            audio_receiver,
            audio_dropped,
            camera_receiver,
            camera_dropped,
            system_audio_receiver,
            system_audio_dropped,
        })
    }
}

pub struct MacLiveFrameFeed {
    pub receiver: Receiver<MacLiveFrame>,
    pub enabled: Arc<AtomicBool>,
    pub submit_gate: Arc<Mutex<()>>,
    pub audio_receiver: Option<Receiver<MacLiveAudio>>,
    pub audio_dropped: Arc<AtomicU64>,
    pub camera_receiver: Option<Receiver<MacLiveFrame>>,
    pub camera_dropped: Arc<AtomicU64>,
    pub system_audio_receiver: Option<Receiver<MacLiveAudio>>,
    pub system_audio_dropped: Arc<AtomicU64>,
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
        reviewer_feed: crate::reviewer_live::ReviewerLive,
        session_id: String,
        source_ids: Vec<String>,
        process_risk_policy: Option<ProcessRiskPolicySpec>,
        process_risk_unavailable_reason: Option<String>,
        response: SyncSender<Result<MacCaptureStatus, String>>,
    },
    Stop {
        recording_id: String,
        response: SyncSender<Result<MacCaptureStatus, String>>,
    },
    Preview {
        recording_id: String,
        source_ids: Vec<String>,
        response: SyncSender<Result<Vec<(String, crate::recording_preview::Sample)>, String>>,
        pending: Arc<AtomicBool>,
    },
    StartLiveFrameFeed {
        session_id: Uuid,
        recording_id: String,
        source_id: String,
        sender: SyncSender<MacLiveFrame>,
        enabled: Arc<AtomicBool>,
        submit_gate: Arc<Mutex<()>>,
        audio_sender: Option<SyncSender<MacLiveAudio>>,
        audio_dropped: Arc<AtomicU64>,
        camera_sender: Option<SyncSender<MacLiveFrame>>,
        camera_dropped: Arc<AtomicU64>,
        system_audio_sender: Option<SyncSender<MacLiveAudio>>,
        system_audio_dropped: Arc<AtomicU64>,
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
    _monitor: crate::analysis_budget::Monitor,
    session_id: Uuid,
    recording_id: String,
    source_ids: Vec<String>,
    origin_nanoseconds: u64,
    recording_deadline: i64,
    staging_directory: PathBuf,
    engine: MacCaptureEngine,
    camera_source_id: String,
    stop_event: Option<StopEventMetadata>,
    live_frame_tap: Option<MacLiveFrameTap>,
    live_audio_tap: Option<MacLiveAudioTap>,
    live_camera_tap: Option<MacLiveCameraTap>,
    live_system_audio_tap: Option<MacLiveSystemAudioTap>,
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

struct MacLiveAudioTap {
    sender: SyncSender<MacLiveAudio>,
    enabled: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
}

struct MacLiveCameraTap {
    sender: SyncSender<MacLiveFrame>,
    enabled: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
}

struct MacLiveSystemAudioTap {
    sender: SyncSender<MacLiveAudio>,
    enabled: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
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
                let mut loaded = None;
                while !worker_stop.load(Ordering::Acquire) {
                    if !crate::analysis_budget::camera() { loaded = None; }
                    let input = match receiver.recv_timeout(Duration::from_millis(100)) {
                        Ok(input) => input,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    if worker_stop.load(Ordering::Acquire) {
                        break;
                    }
                    if !crate::analysis_budget::camera() { continue; }
                    let backend = &*loaded.get_or_insert_with(MediaPipeGazeBackend::discover_from_env);
                    if !crate::analysis_budget::camera() { continue; }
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

#[derive(Clone, Debug, Deserialize, Serialize)]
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

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SegmentRecoveryMetadata {
    schema_version: u32,
    state: String,
    session_id: Uuid,
    object_id: Uuid,
    source_id: String,
    segment_index: u64,
    timeline_origin_nanoseconds: u64,
    first_timestamp_nanoseconds: u64,
    last_accepted_timestamp_nanoseconds: u64,
    started_at_ms: i64,
    content_type: String,
    pending_media_file_name: String,
    final_media_file_name: String,
    interruption_event_at_ms: Option<i64>,
    partial_media_present: Option<bool>,
    #[serde(default)]
    safe_byte_length: Option<u64>,
    #[serde(default)]
    safe_end_timestamp_nanoseconds: Option<u64>,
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
    app: tauri::AppHandle,
    state: State<'_, MacCaptureState>,
    session_id: String,
    source_ids: Vec<String>,
    capture_all: Option<bool>,
    reviewer_live: Option<bool>,
    expected_policy: Option<crate::live_policy::RecordingPolicy>,
) -> Result<MacCaptureStatus, ParticipantError> {
    let session_uuid =
        Uuid::parse_str(&session_id).map_err(|error| format!("invalid session ID: {error}"))?;
    let _transition = crate::recording_start_guard(&app, session_uuid)?;
    let live_settings = crate::live_policy::check_start(
        session_uuid,
        capture_all == Some(true),
        reviewer_live == Some(true),
        expected_policy.as_ref(),
    )
    .await?;
    let mut source_ids = source_ids;
    let rules = live_settings.policy.device_policy;
    let mut skipped = Vec::new();
    if capture_all == Some(true) {
        let inventory = mac_capture_devices().await?;
        let displays = inventory
            .iter()
            .filter(|d| d.id.starts_with("display:"))
            .map(|d| &d.id)
            .collect::<std::collections::HashSet<_>>();
        if displays
            != source_ids
                .iter()
                .filter(|id| id.starts_with("display:"))
                .collect()
        {
            return Err(ParticipantError::new(
                FailureReason::DevicesChanged,
                "The displays changed. Refresh devices and try again.",
            ));
        }
        for (kind, prefix, required) in [
            ("camera", "camera:", rules.require_camera),
            ("microphone", "microphone:", rules.require_microphone),
        ] {
            let available = inventory
                .iter()
                .filter(|d| !d.unavailable)
                .filter_map(|d| d.id.strip_prefix(prefix))
                .collect::<std::collections::HashSet<_>>();
            skipped.extend(crate::live_policy::reconcile_inputs(
                kind,
                source_ids.iter().filter_map(|id| id.strip_prefix(prefix)),
                available.iter().copied(),
                required,
                rules.strict,
            )?);
            source_ids.retain(|id| {
                id.strip_prefix(prefix)
                    .is_none_or(|id| available.contains(id))
            });
        }
    }
    let count = |prefix: &str| {
        source_ids
            .iter()
            .filter(|id| id.starts_with(prefix) && id.len() > prefix.len())
            .count()
    };
    rules.check(
        count("display:"),
        count("camera:"),
        count("microphone:"),
        !skipped.is_empty(),
    )?;
    crate::live_policy::report_skipped(&state.journal, session_uuid, &skipped)?;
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
    let reviewer = app
        .state::<crate::reviewer_live::ReviewerLive>()
        .inner()
        .clone();
    let reviewer_feed = reviewer.clone();
    let capture_status = request_worker(state.commands.clone(), move |response| {
        WorkerCommand::Start {
            reviewer_feed,
            session_id,
            source_ids: command_source_ids,
            process_risk_policy,
            process_risk_unavailable_reason,
            response,
        }
    })
    .await?;
    if capture_status.state == "recording" {
        if capture_all == Some(true) {
            if let Some(id) = capture_status.recording_id.clone() {
                use proctoring_contracts::LiveMediaSource as Kind;
                let system_display = source_ids
                    .iter()
                    .filter_map(|source| source.strip_prefix("display:")?.parse::<u32>().ok())
                    .min();
                let inputs = source_ids
                    .iter()
                    .filter_map(|source| {
                        let (id, kind) = if source.starts_with("display:") {
                            (source.clone(), Kind::ScreenShare)
                        } else if source.starts_with("camera:") {
                            (source.clone(), Kind::Camera)
                        } else if source.starts_with("microphone:") {
                            (source.clone(), Kind::Microphone)
                        } else if source == "systemAudio:auto" {
                            (
                                format!("systemAudio:{}", system_display?),
                                Kind::SystemAudio,
                            )
                        } else {
                            return None;
                        };
                        Some(crate::reviewer_live::Source { id, kind })
                    })
                    .collect();
                reviewer.arm(app, session_uuid, id, inputs, live_settings);
            }
        }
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
    recording_id: String,
) -> Result<MacCaptureStatus, ParticipantError> {
    if state.status()?.recording_id.as_deref() != Some(recording_id.as_str()) {
        return Err(ParticipantError::new(
            FailureReason::RecordingChanged,
            "The recording changed before it could be stopped.",
        ));
    }
    window
        .state::<crate::reviewer_live::ReviewerLive>()
        .stop_capture(&recording_id);
    let publisher_result = crate::macos_live_publisher::stop_for_capture(&publisher).await;
    let mut capture_status = request_worker(state.commands.clone(), move |response| {
        WorkerCommand::Stop {
            recording_id,
            response,
        }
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
    MediaPipeGazeBackend::require_available()
        .map_err(|reason| format!("Gaze calibration is unavailable: {reason}"))?;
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
                poll_live_audio_tap(capture);
                poll_live_camera_tap(capture);
                poll_live_system_audio_tap(capture);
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
            reviewer_feed,
            session_id,
            source_ids,
            process_risk_policy,
            process_risk_unavailable_reason,
            response,
        } => {
            let result = start_capture(
                reviewer_feed,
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
        WorkerCommand::Stop {
            recording_id,
            response,
        } => {
            let result = if active
                .as_ref()
                .is_some_and(|capture| capture.recording_id == recording_id)
            {
                stop_capture(active, journal, status, "user")
            } else {
                Err("The recording changed before it could be stopped.".into())
            };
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
        WorkerCommand::Preview {
            recording_id,
            source_ids,
            response,
            pending,
        } => {
            let result = (|| {
                let mut samples = Vec::new();
                if let Some(capture) = active
                    .as_mut()
                    .filter(|capture| capture.recording_id == recording_id)
                {
                    for source_id in source_ids {
                        if let Some(sample) = capture
                            .engine
                            .preview(&source_id)
                            .map_err(|error| error.to_string())?
                        {
                            samples.push((source_id, sample));
                        }
                    }
                }
                Ok(samples)
            })();
            pending.store(false, Ordering::Release);
            let _ = response.send(result);
            false
        }
        WorkerCommand::StartLiveFrameFeed {
            session_id,
            recording_id,
            source_id,
            sender,
            enabled,
            submit_gate,
            audio_sender,
            audio_dropped,
            camera_sender,
            camera_dropped,
            system_audio_sender,
            system_audio_dropped,
            response,
        } => {
            let result = match active.as_mut() {
                Some(capture)
                    if capture.session_id == session_id && capture.recording_id == recording_id =>
                {
                    if !source_id.starts_with("display:")
                        || !capture.source_ids.contains(&source_id)
                    {
                        let _ = response
                            .send(Err("Choose a display from the active recording.".into()));
                        return false;
                    }
                    if capture.live_frame_tap.is_some()
                        || capture.live_audio_tap.is_some()
                        || capture.live_camera_tap.is_some()
                        || capture.live_system_audio_tap.is_some()
                    {
                        Err("a macOS live-frame publisher is already attached".into())
                    } else {
                        capture
                            .engine
                            .select_live_display(&source_id)
                            .and_then(|()| capture.engine.set_live_frames_enabled(true))
                            .map_err(|error| error.to_string())
                            .and_then(|()| {
                                if audio_sender.is_some() {
                                    if let Err(error) = capture.engine.set_live_audio_enabled(true)
                                    {
                                        let _ = capture.engine.set_live_frames_enabled(false);
                                        return Err(error.to_string());
                                    }
                                }
                                if camera_sender.is_some() {
                                    if let Err(error) = capture.engine.set_live_camera_enabled(true)
                                    {
                                        let _ = capture.engine.set_live_audio_enabled(false);
                                        let _ = capture.engine.set_live_frames_enabled(false);
                                        return Err(error.to_string());
                                    }
                                }
                                if system_audio_sender.is_some() {
                                    if let Err(error) =
                                        capture.engine.set_live_system_audio_enabled(true)
                                    {
                                        let _ = capture.engine.set_live_camera_enabled(false);
                                        let _ = capture.engine.set_live_audio_enabled(false);
                                        let _ = capture.engine.set_live_frames_enabled(false);
                                        return Err(error.to_string());
                                    }
                                }
                                capture.live_frame_tap = Some(MacLiveFrameTap {
                                    sender,
                                    enabled: Arc::clone(&enabled),
                                    submit_gate,
                                });
                                if let Some(sender) = audio_sender {
                                    capture.live_audio_tap = Some(MacLiveAudioTap {
                                        sender,
                                        enabled: Arc::clone(&enabled),
                                        dropped: audio_dropped,
                                    });
                                }
                                if let Some(sender) = camera_sender {
                                    capture.live_camera_tap = Some(MacLiveCameraTap {
                                        sender,
                                        enabled: Arc::clone(&enabled),
                                        dropped: camera_dropped,
                                    });
                                }
                                if let Some(sender) = system_audio_sender {
                                    capture.live_system_audio_tap = Some(MacLiveSystemAudioTap {
                                        sender,
                                        enabled: Arc::clone(&enabled),
                                        dropped: system_audio_dropped,
                                    });
                                }
                                Ok(())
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
    reviewer_feed: crate::reviewer_live::ReviewerLive,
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
    let host_time_now = MacCaptureEngine::host_time_nanoseconds();
    if host_time_now == 0 {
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
    recover_session_staging(session_id, &staging_directory, journal, status, true);
    if contains_staged_artifacts(&staging_directory)? {
        return Err(
            "native staging contains unresolved MP4/metadata artifacts; automatic continuation is unsafe and files were preserved"
                .into(),
        );
    }
    let session_marker = staging_directory.join(".capture-started.json");
    let prior_marker = if session_marker.exists() {
        let session_id_text = session_id.to_string();
        let bytes = fs::read(&session_marker)
            .map_err(|error| format!("could not read prior macOS capture marker: {error}"))?;
        if bytes.len() > 64 * 1024 {
            return Err("prior macOS capture marker exceeds 64 KiB".into());
        }
        let marker: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|error| format!("prior macOS capture marker is malformed: {error}"))?;
        let marker_origin = marker
            .get("originNanoseconds")
            .and_then(serde_json::Value::as_u64)
            .filter(|value| *value > 0)
            .ok_or_else(|| "prior macOS capture marker has no valid clock origin".to_owned())?;
        if marker.get("sessionId").and_then(serde_json::Value::as_str)
            != Some(session_id_text.as_str())
            || marker
                .get("recordingDeadline")
                .and_then(serde_json::Value::as_i64)
                != Some(recording_deadline)
            || marker.get("stopped").and_then(serde_json::Value::as_bool) != Some(true)
        {
            return Err(
                "prior macOS capture marker is not a stopped marker for this admitted session"
                    .into(),
            );
        }
        if host_time_now < marker_origin {
            return Err(
                "macOS host monotonic clock reset since the previous capture; preserving evidence and refusing unsafe timeline restart".into(),
            );
        }
        Some(marker)
    } else {
        None
    };
    if prior_marker.is_none() {
        let journal = journal
            .lock()
            .map_err(|_| "local journal lock unavailable")?;
        if !journal
            .session_segments(session_id)
            .map_err(|error| error.to_string())?
            .is_empty()
        {
            return Err(
                "macOS session has journaled segments but no durable timeline origin; preserving evidence and refusing timestamp reset".into(),
            );
        }
    }
    let origin_nanoseconds = prior_marker
        .as_ref()
        .and_then(|marker| marker.get("originNanoseconds"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(host_time_now);
    if prior_marker.is_some() {
        let latest_event = journal
            .lock()
            .map_err(|_| "local journal lock unavailable")?
            .latest_event_time_ms(session_id)
            .map_err(|error| error.to_string())?;
        let current_timeline_ms = host_time_now
            .saturating_sub(origin_nanoseconds)
            .checked_div(1_000_000)
            .unwrap_or(0)
            .min(i64::MAX as u64) as i64;
        if current_timeline_ms <= latest_event {
            return Err(
                "macOS host clock has not advanced beyond the durable session timeline; refusing timestamp regression".into(),
            );
        }
    }
    let mut selected_source_ids = source_ids.to_vec();
    if prior_marker.is_some() {
        let (_, prior_sources) = capture_timeline_context(session_id, &staging_directory)?
            .ok_or_else(|| "prior capture marker has no selected source set".to_owned())?;
        selected_source_ids.extend(prior_sources);
    }
    selected_source_ids.sort();
    selected_source_ids.dedup();
    if selected_source_ids.is_empty() || selected_source_ids.len() > 32 {
        return Err("macOS capture source selection is empty or exceeds 32 unique sources".into());
    }
    let recovery_sources = selected_source_ids.iter().cloned().collect();
    let next_segment_indices = next_segment_indices(
        session_id,
        &staging_directory,
        origin_nanoseconds,
        &recovery_sources,
        journal,
    )?;
    let marker_payload = serde_json::json!({
        "schemaVersion": 1,
        "sessionId": session_id,
        "originNanoseconds": origin_nanoseconds,
        "recordingDeadline": recording_deadline,
        "sourceIds": selected_source_ids,
        "stopped": false,
    });
    if prior_marker.is_some() {
        persist_capture_marker(&staging_directory, &marker_payload)?;
    } else {
        let marker_bytes =
            serde_json::to_vec(&marker_payload).map_err(|error| error.to_string())?;
        let mut marker = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&session_marker)
            .map_err(|error| format!("could not create native session recovery marker: {error}"))?;
        marker
            .write_all(&marker_bytes)
            .and_then(|_| marker.sync_all())
            .map_err(|error| {
                format!("could not persist native session recovery marker: {error}")
            })?;
        drop(marker);
        File::open(&staging_directory)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| format!("could not sync native session recovery marker: {error}"))?;
    }
    let mut engine = match MacCaptureEngine::create(
        session_id,
        &staging_directory,
        origin_nanoseconds,
        &next_segment_indices,
    ) {
        Ok(engine) => engine,
        Err(error) => {
            let message = format!("could not create native capture engine: {error}");
            set_failure(status, message.clone());
            restore_marker_after_start_failure(
                &staging_directory,
                &session_marker,
                prior_marker.as_ref(),
            );
            return Err(message);
        }
    };
    let recording_id = Uuid::new_v4().to_string();
    engine.set_reviewer_feed(reviewer_feed, recording_id.clone());
    if let Err(error) = engine.start(source_ids) {
        let message = format!("native capture failed to start: {error}");
        let _ = engine.stop();
        set_failure(status, message.clone());
        restore_marker_after_start_failure(
            &staging_directory,
            &session_marker,
            prior_marker.as_ref(),
        );
        return Err(message);
    }
    if let Err(error) = engine
        .set_gaze_analysis_enabled(source_ids.iter().any(|id| id.starts_with("camera:")), 5_000)
    {
        let message = format!("could not enable bounded macOS gaze sampling: {error}");
        let _ = engine.stop();
        set_failure(status, message.clone());
        restore_marker_after_start_failure(
            &staging_directory,
            &session_marker,
            prior_marker.as_ref(),
        );
        return Err(message);
    }
    let camera_source_id = source_ids
        .iter()
        .find(|source| source.starts_with("camera:"))
        .cloned()
        .unwrap_or_default();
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
    let monitor = crate::analysis_budget::Monitor::start(
        session_id,
        Arc::clone(journal),
        (MacCaptureEngine::host_time_nanoseconds().saturating_sub(origin_nanoseconds) / 1_000_000)
            as i64,
    );
    let gaze_analysis = (!camera_source_id.is_empty()).then(|| {
        MacGazeAnalysisWorker::start(
            session_id,
            camera_source_id.clone(),
            origin_nanoseconds,
            Arc::clone(journal),
            Arc::clone(gaze_calibration),
        )
    });
    let ocr_analysis = MacOcrSampler::start(session_id, origin_nanoseconds, Arc::clone(journal));
    *active = Some(ActiveCapture {
        _monitor: monitor,
        session_id,
        recording_id: recording_id.clone(),
        source_ids: source_ids.to_vec(),
        origin_nanoseconds,
        recording_deadline,
        staging_directory,
        engine,
        camera_source_id,
        stop_event: None,
        live_frame_tap: None,
        live_audio_tap: None,
        live_camera_tap: None,
        live_system_audio_tap: None,
        gaze_analysis,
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
    if let Ok(mut state) = status.lock() {
        state.state = "recording".into();
        state.session_id = Some(session_id.to_string());
        state.origin_nanoseconds = Some(origin_nanoseconds);
        state.recording_id = Some(recording_id);
        state.source_ids = source_ids.to_vec();
        state.last_error = None;
    }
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
    capture.engine.stop_reviewer_feed();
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
    if let Some(tap) = capture.live_audio_tap.take() {
        tap.enabled.store(false, Ordering::Release);
    }
    let _ = capture.engine.set_live_audio_enabled(false);
    if let Some(tap) = capture.live_camera_tap.take() {
        tap.enabled.store(false, Ordering::Release);
    }
    let _ = capture.engine.set_live_camera_enabled(false);
    if let Some(tap) = capture.live_system_audio_tap.take() {
        tap.enabled.store(false, Ordering::Release);
    }
    let _ = capture.engine.set_live_system_audio_enabled(false);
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

fn poll_live_audio_tap(capture: &mut ActiveCapture) {
    let Some(tap) = capture.live_audio_tap.as_ref() else {
        return;
    };
    if !tap.enabled.load(Ordering::Acquire) {
        capture.live_audio_tap.take();
        let _ = capture.engine.set_live_audio_enabled(false);
        return;
    }
    for _ in 0..8 {
        match capture.engine.next_live_audio() {
            Ok(Some(chunk)) => match tap.sender.try_send(chunk) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(_)) => {
                    tap.dropped.fetch_add(1, Ordering::Relaxed);
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    tap.enabled.store(false, Ordering::Release);
                    capture.live_audio_tap.take();
                    let _ = capture.engine.set_live_audio_enabled(false);
                    break;
                }
            },
            Ok(None) => break,
            Err(_) => {
                tap.enabled.store(false, Ordering::Release);
                capture.live_audio_tap.take();
                let _ = capture.engine.set_live_audio_enabled(false);
                break;
            }
        }
    }
}

fn poll_live_camera_tap(capture: &mut ActiveCapture) {
    let Some(tap) = capture.live_camera_tap.as_ref() else {
        return;
    };
    if !tap.enabled.load(Ordering::Acquire) {
        capture.live_camera_tap.take();
        let _ = capture.engine.set_live_camera_enabled(false);
        return;
    }
    for _ in 0..2 {
        match capture.engine.next_live_camera_frame() {
            Ok(Some(frame)) => match tap.sender.try_send(frame) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(_)) => {
                    tap.dropped.fetch_add(1, Ordering::Relaxed);
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    tap.enabled.store(false, Ordering::Release);
                    capture.live_camera_tap.take();
                    let _ = capture.engine.set_live_camera_enabled(false);
                    break;
                }
            },
            Ok(None) => break,
            Err(_) => {
                tap.enabled.store(false, Ordering::Release);
                capture.live_camera_tap.take();
                let _ = capture.engine.set_live_camera_enabled(false);
                break;
            }
        }
    }
}

fn poll_live_system_audio_tap(capture: &mut ActiveCapture) {
    let Some(tap) = capture.live_system_audio_tap.as_ref() else {
        return;
    };
    if !tap.enabled.load(Ordering::Acquire) {
        capture.live_system_audio_tap.take();
        let _ = capture.engine.set_live_system_audio_enabled(false);
        return;
    }
    for _ in 0..8 {
        match capture.engine.next_live_system_audio() {
            Ok(Some(chunk)) => match tap.sender.try_send(chunk) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(_)) => {
                    tap.dropped.fetch_add(1, Ordering::Relaxed);
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    tap.enabled.store(false, Ordering::Release);
                    capture.live_system_audio_tap.take();
                    let _ = capture.engine.set_live_system_audio_enabled(false);
                    break;
                }
            },
            Ok(None) => break,
            Err(_) => {
                tap.enabled.store(false, Ordering::Release);
                capture.live_system_audio_tap.take();
                let _ = capture.engine.set_live_system_audio_enabled(false);
                break;
            }
        }
    }
}

fn poll_ocr_frame_tap(capture: &mut ActiveCapture) {
    if !crate::analysis_budget::screen() {
        return;
    }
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
    let media = read_bounded_file(
        &source_path,
        fmp4::MAX_OBJECT_BYTES as u64,
        "finalized native fMP4",
    )?;
    let track_kind = match sidecar.content_type.as_str() {
        "video/mp4" => TrackKind::Video,
        "audio/mp4" => TrackKind::Audio,
        _ => return Err("staged media content type is not supported".into()),
    };
    validate_finalized_fmp4_window(
        &media,
        track_kind,
        sidecar.started_at_ms,
        sidecar.ended_at_ms,
    )?;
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

fn recovery_sidecar_path_for(media_path: &Path) -> Result<PathBuf, String> {
    let name = media_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "staged MP4 has no valid filename".to_owned())?;
    let object_id = if let Some(stem) = name.strip_suffix(".pending.mp4") {
        stem.strip_prefix('.')
    } else {
        name.strip_suffix(".mp4")
    }
    .filter(|id| Uuid::parse_str(id).is_ok())
    .ok_or_else(|| "staged MP4 filename has no valid object UUID".to_owned())?;
    Ok(media_path.with_file_name(format!(".{object_id}.recovery.json")))
}

fn stable_recovery_path_for_temp(temp_path: &Path) -> Result<PathBuf, String> {
    let name = temp_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "recovery temp filename is invalid".to_owned())?;
    let object_id = name
        .strip_prefix('.')
        .and_then(|name| name.strip_suffix(".recovery.pending"))
        .filter(|id| Uuid::parse_str(id).is_ok())
        .ok_or_else(|| "recovery temp filename has no valid object UUID".to_owned())?;
    Ok(temp_path.with_file_name(format!(".{object_id}.recovery.json")))
}

fn matching_recovery_media<'a>(recovery_path: &Path, media: &'a [PathBuf]) -> Vec<&'a PathBuf> {
    media
        .iter()
        .filter(|path| {
            recovery_sidecar_path_for(path).is_ok_and(|candidate| candidate == recovery_path)
        })
        .collect()
}

fn remove_imported_staging_pair(media_path: &Path, sidecar_path: &Path) {
    // Journal has fsynced its own copy before this cleanup. Failures leave
    // either artifact available for idempotent recovery on the next launch.
    let _ = fs::remove_file(media_path);
    let _ = fs::remove_file(sidecar_path);
    if let Ok(recovery_sidecar) = recovery_sidecar_path_for(media_path) {
        let _ = fs::remove_file(recovery_sidecar);
    }
}

fn validate_recovery_record(
    marker: &SegmentRecoveryMetadata,
    session_id: Uuid,
    expected_origin_nanoseconds: u64,
    expected_sources: &std::collections::HashSet<String>,
) -> Result<(), String> {
    if marker.schema_version != 1
        || !matches!(
            marker.state.as_str(),
            "active" | "salvage_ready" | "interrupted_pending_journal" | "interrupted"
        )
        || marker.session_id != session_id
        || marker.object_id == Uuid::nil()
        || marker.source_id.trim().is_empty()
        || marker.source_id.len() > 128
        || !expected_sources.contains(&marker.source_id)
        || marker.segment_index > i64::MAX as u64
        || marker.timeline_origin_nanoseconds == 0
        || marker.timeline_origin_nanoseconds != expected_origin_nanoseconds
        || marker.first_timestamp_nanoseconds < marker.timeline_origin_nanoseconds
        || marker.last_accepted_timestamp_nanoseconds < marker.first_timestamp_nanoseconds
        || marker.safe_byte_length.is_some() != marker.safe_end_timestamp_nanoseconds.is_some()
        || marker
            .safe_byte_length
            .is_some_and(|length| length == 0 || length > fmp4::MAX_OBJECT_BYTES as u64)
        || marker.safe_end_timestamp_nanoseconds.is_some_and(|end| {
            end < marker.first_timestamp_nanoseconds
                || end > marker.last_accepted_timestamp_nanoseconds
        })
        || marker
            .last_accepted_timestamp_nanoseconds
            .saturating_sub(marker.first_timestamp_nanoseconds)
            > 30_100_000_000
        || marker.started_at_ms
            != ((marker.first_timestamp_nanoseconds - marker.timeline_origin_nanoseconds)
                / 1_000_000)
                .min(i64::MAX as u64)
                .max(1) as i64
        || !matches!(marker.content_type.as_str(), "audio/mp4" | "video/mp4")
    {
        return Err("segment recovery sidecar failed identity or timeline validation".into());
    }
    let expected_pending = format!(
        ".{}.pending.mp4",
        marker.object_id.to_string().to_uppercase()
    );
    let expected_final = format!("{}.mp4", marker.object_id.to_string().to_uppercase());
    if marker.pending_media_file_name != expected_pending
        || marker.final_media_file_name != expected_final
    {
        return Err("segment recovery sidecar has inconsistent media filenames".into());
    }
    Ok(())
}

fn validate_recovery_identity(
    marker: &SegmentRecoveryMetadata,
    marker_path: &Path,
    session_id: Uuid,
    expected_origin_nanoseconds: u64,
    expected_sources: &std::collections::HashSet<String>,
) -> Result<(), String> {
    validate_recovery_record(
        marker,
        session_id,
        expected_origin_nanoseconds,
        expected_sources,
    )?;
    let marker_name = marker_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "segment recovery filename is invalid".to_owned())?;
    let expected_recovery = format!(
        ".{}.recovery.json",
        marker.object_id.to_string().to_uppercase()
    );
    if marker_name != expected_recovery.as_str() {
        return Err("segment recovery sidecar filename does not match its object ID".into());
    }
    Ok(())
}

fn validate_segment_recovery_metadata(
    marker: &SegmentRecoveryMetadata,
    marker_path: &Path,
    media_path: &Path,
    session_id: Uuid,
    expected_origin_nanoseconds: u64,
    expected_sources: &std::collections::HashSet<String>,
) -> Result<(), String> {
    validate_recovery_identity(
        marker,
        marker_path,
        session_id,
        expected_origin_nanoseconds,
        expected_sources,
    )?;
    let media_name = media_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "staged media filename is invalid".to_owned())?;
    if media_name != marker.pending_media_file_name && media_name != marker.final_media_file_name {
        return Err("segment recovery sidecar does not match its media pair".into());
    }
    Ok(())
}

fn read_segment_recovery_metadata(path: &Path) -> Result<SegmentRecoveryMetadata, String> {
    let bytes = fs::read(path)
        .map_err(|error| format!("could not read segment recovery sidecar: {error}"))?;
    if bytes.len() > 64 * 1024 {
        return Err("segment recovery sidecar exceeds 64 KiB".into());
    }
    serde_json::from_slice(&bytes)
        .map_err(|error| format!("segment recovery sidecar is malformed: {error}"))
}

fn account_interrupted_segment(
    session_id: Uuid,
    media_path: Option<&Path>,
    recovery_path: &Path,
    expected_origin_nanoseconds: u64,
    expected_sources: &std::collections::HashSet<String>,
    journal: &Arc<Mutex<Journal>>,
) -> Result<(), String> {
    let mut marker = read_segment_recovery_metadata(recovery_path)?;
    validate_recovery_identity(
        &marker,
        recovery_path,
        session_id,
        expected_origin_nanoseconds,
        expected_sources,
    )?;
    if let Some(media_path) = media_path {
        validate_segment_recovery_metadata(
            &marker,
            recovery_path,
            media_path,
            session_id,
            expected_origin_nanoseconds,
            expected_sources,
        )?;
        let media_metadata = fs::symlink_metadata(media_path)
            .map_err(|error| format!("could not inspect interrupted MP4: {error}"))?;
        if !media_metadata.file_type().is_file() || media_metadata.len() > 5 * 1024 * 1024 * 1024 {
            return Err("interrupted MP4 is not a bounded regular file".into());
        }
        if marker.state == "interrupted" && marker.partial_media_present != Some(true) {
            return Err("interrupted recovery sidecar does not confirm its partial media".into());
        }
        if marker.partial_media_present == Some(false) {
            return Err(
                "recovery sidecar says partial media is absent, but a media file exists".into(),
            );
        }
    } else if marker.partial_media_present == Some(true) {
        return Err(
            "recovery sidecar says partial media exists, but no media file is present".into(),
        );
    }
    let started_at_ms = marker.started_at_ms;
    let last_accepted_ms = marker
        .last_accepted_timestamp_nanoseconds
        .saturating_sub(marker.timeline_origin_nanoseconds)
        .checked_div(1_000_000)
        .unwrap_or(0)
        .min(i64::MAX as u64) as i64;
    let salvaged_through_ns = if matches!(
        marker.state.as_str(),
        "salvage_ready" | "interrupted_pending_journal" | "interrupted"
    ) {
        marker.safe_end_timestamp_nanoseconds
    } else {
        None
    };
    if salvaged_through_ns.is_none() {
        marker.safe_byte_length = None;
        marker.safe_end_timestamp_nanoseconds = None;
    }
    let salvage_end_ms = salvaged_through_ns.map(|end| {
        end.saturating_sub(marker.timeline_origin_nanoseconds)
            .saturating_add(999_999)
            .checked_div(1_000_000)
            .unwrap_or(0)
            .min(i64::MAX as u64) as i64
    });
    let unavailable_start_ms = salvage_end_ms.unwrap_or(started_at_ms).max(started_at_ms);
    let unavailable_end_ms = if salvage_end_ms.is_some() {
        last_accepted_ms.max(unavailable_start_ms)
    } else {
        last_accepted_ms.max(started_at_ms).saturating_add(1)
    };
    let event_at_ms = match marker.interruption_event_at_ms {
        Some(value) if value > 0 => value,
        Some(_) => return Err("interruption event timestamp is invalid".into()),
        None => {
            let journal = journal
                .lock()
                .map_err(|_| "local journal lock unavailable")?;
            journal
                .latest_event_time_ms(session_id)
                .map_err(|error| error.to_string())?
                .saturating_add(1)
                .max(started_at_ms)
                .max(1)
        }
    };
    marker.state = "interrupted_pending_journal".into();
    marker.interruption_event_at_ms = Some(event_at_ms);
    marker.partial_media_present = Some(media_path.is_some());
    persist_segment_recovery_metadata(recovery_path, &marker)?;

    let range = (unavailable_end_ms > unavailable_start_ms).then(|| {
        normalized_coverage(
            marker.source_id.clone(),
            unavailable_start_ms,
            unavailable_end_ms,
            CoverageState::Unavailable,
        )
    });
    let event = serde_json::to_vec(&serde_json::json!({
        "objectId": marker.object_id,
        "sourceId": &marker.source_id,
        "segmentIndex": marker.segment_index,
        "startedAtMs": unavailable_start_ms,
        "endedAtMs": unavailable_end_ms,
        "lastAcceptedTimestampNanoseconds": marker.last_accepted_timestamp_nanoseconds,
        "salvagedThroughTimestampNanoseconds": salvaged_through_ns,
        "state": if salvaged_through_ns.is_some() { "salvaged_with_unavailable_tail" } else { "unavailable" },
        "intervalKnown": salvaged_through_ns.is_some(),
        "partialMediaPresent": media_path.is_some(),
        "reason": if media_path.is_some() { "AVAssetWriter was interrupted; a validated complete prefix was salvaged when available and original bytes were preserved locally" } else { "AVAssetWriter was interrupted after its recovery marker was written but before an MP4 was created" }
    }))
    .map_err(|error| error.to_string())?;
    let mut journal = journal
        .lock()
        .map_err(|_| "local journal lock unavailable")?;
    if let Some(range) = range.as_ref() {
        journal
            .record_coverage(session_id, range)
            .map_err(|error| format!("could not persist interrupted segment coverage: {error}"))?;
    }
    if !journal
        .event_exists_exact(session_id, "capture.interrupted", event_at_ms, &event)
        .map_err(|error| error.to_string())?
    {
        journal
            .append_event_next(session_id, "capture.interrupted", event_at_ms, &event)
            .map_err(|error| format!("could not persist interrupted segment event: {error}"))?;
    }
    drop(journal);
    marker.state = "interrupted".into();
    persist_segment_recovery_metadata(recovery_path, &marker)?;
    Ok(())
}

/// Materialize only the writer-reported complete CMAF prefix. The original
/// staging bytes are retained under a non-importable name for audit/replay.
fn prepare_interrupted_salvage(
    marker: &mut SegmentRecoveryMetadata,
    media_path: &Path,
    recovery_path: &Path,
) -> Result<Option<(PathBuf, PathBuf)>, String> {
    let (Some(byte_length), Some(end_ns)) = (
        marker.safe_byte_length,
        marker.safe_end_timestamp_nanoseconds,
    ) else {
        return Ok(None);
    };
    if byte_length == 0 || byte_length > fmp4::MAX_OBJECT_BYTES as u64 {
        return Ok(None);
    }
    let original_metadata = fs::metadata(media_path)
        .map_err(|error| format!("could not inspect interrupted MP4: {error}"))?;
    if !original_metadata.is_file() || original_metadata.len() > 5 * 1024 * 1024 * 1024 {
        return Ok(None);
    }
    let end = usize::try_from(byte_length).map_err(|_| "safe fMP4 boundary is too large")?;
    if original_metadata.len() < byte_length {
        return Ok(None);
    }
    let prefix = read_prefix_file(media_path, byte_length, "interrupted fMP4 prefix")?;
    if prefix.len() != end {
        return Ok(None);
    }
    let kind = if marker.content_type == "video/mp4" {
        TrackKind::Video
    } else {
        TrackKind::Audio
    };
    let session_elapsed_ns = end_ns.saturating_sub(marker.timeline_origin_nanoseconds);
    let ended_at_ms = session_elapsed_ns
        .saturating_add(999_999)
        .checked_div(1_000_000)
        .unwrap_or(0)
        .min(i64::MAX as u64) as i64;
    let started_at_ms = marker.started_at_ms.max(1);
    let ended_at_ms = ended_at_ms.max(started_at_ms.saturating_add(1));
    if validate_finalized_fmp4_window(&prefix, kind, started_at_ms, ended_at_ms).is_err() {
        return Ok(None);
    }

    let final_path = media_path.with_file_name(&marker.final_media_file_name);
    let metadata_path = sidecar_path_for(&final_path)?;
    let metadata = StagedSegmentMetadata {
        schema_version: 1,
        session_id: marker.session_id,
        object_id: marker.object_id,
        source_id: marker.source_id.clone(),
        segment_index: marker.segment_index,
        started_at_ms,
        ended_at_ms,
        content_type: marker.content_type.clone(),
        media_file_name: marker.final_media_file_name.clone(),
        size_bytes: byte_length,
    };
    let metadata_bytes = serde_json::to_vec(&metadata).map_err(|error| error.to_string())?;
    let final_exists = final_path.exists();
    let metadata_exists = metadata_path.exists();
    if final_exists {
        let existing_media = read_bounded_file(
            &final_path,
            fmp4::MAX_OBJECT_BYTES as u64,
            "previously salvaged fMP4",
        )?;
        if existing_media != prefix {
            return Err("existing salvage media conflicts with the trusted recovery prefix".into());
        }
    }
    if metadata_exists {
        let existing_metadata =
            read_bounded_file(&metadata_path, 64 * 1024, "previously salvaged metadata")?;
        if existing_metadata != metadata_bytes {
            return Err(
                "existing salvage metadata conflicts with the trusted recovery prefix".into(),
            );
        }
    }
    if !final_exists {
        write_recovery_artifact(
            &final_path,
            &prefix,
            &format!(".{}.salvage.pending", marker.object_id),
        )?;
    }
    if !metadata_exists {
        write_recovery_artifact(
            &metadata_path,
            &metadata_bytes,
            &format!(".{}.salvage-metadata.pending", marker.object_id),
        )?;
    }

    marker.state = "salvage_ready".into();
    marker.partial_media_present = Some(true);
    persist_segment_recovery_metadata(recovery_path, marker)?;
    let preserved_path =
        media_path.with_file_name(format!(".{}.interrupted-original", marker.object_id));
    if media_path.exists() {
        if preserved_path.exists() {
            if !files_identical(media_path, &preserved_path)? {
                return Err(
                    "preserved interrupted MP4 conflicts with original staging bytes".into(),
                );
            }
            fs::remove_file(media_path)
                .map_err(|error| format!("could not remove duplicate interrupted MP4: {error}"))?;
        } else {
            fs::rename(media_path, &preserved_path)
                .map_err(|error| format!("could not preserve interrupted MP4: {error}"))?;
        }
        sync_directory(
            media_path
                .parent()
                .ok_or("interrupted MP4 has no parent directory")?,
        )?;
    }
    Ok(Some((final_path, metadata_path)))
}

fn validate_finalized_fmp4_window(
    media: &[u8],
    kind: TrackKind,
    started_at_ms: i64,
    ended_at_ms: i64,
) -> Result<(), String> {
    let interval_ms = ended_at_ms
        .checked_sub(started_at_ms)
        .filter(|_| started_at_ms >= 0 && ended_at_ms > started_at_ms)
        .ok_or_else(|| "fMP4 capture interval is invalid".to_owned())?;
    if interval_ms > fmp4::MAX_OBJECT_DURATION_MS {
        return Err("fMP4 capture interval exceeds the 30-second profile limit".into());
    }
    let report = fmp4::inspect(media, kind)
        .map_err(|error| format!("finalized native segment is not valid fMP4: {error}"))?;
    validate_encoded_track_duration(kind, report.duration)
}

fn read_bounded_file(
    path: &Path,
    maximum_bytes: u64,
    description: &str,
) -> Result<Vec<u8>, String> {
    let file =
        File::open(path).map_err(|error| format!("could not open {description}: {error}"))?;
    let bytes_capacity = file
        .metadata()
        .map_err(|error| format!("could not inspect {description}: {error}"))?
        .len()
        .min(maximum_bytes) as usize;
    let mut bytes = Vec::with_capacity(bytes_capacity);
    file.take(maximum_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| format!("could not read {description}: {error}"))?;
    if bytes.len() as u64 > maximum_bytes {
        return Err(format!("{description} exceeds its size limit"));
    }
    Ok(bytes)
}

fn read_prefix_file(path: &Path, prefix_bytes: u64, description: &str) -> Result<Vec<u8>, String> {
    let file =
        File::open(path).map_err(|error| format!("could not open {description}: {error}"))?;
    let mut bytes = Vec::with_capacity(prefix_bytes as usize);
    file.take(prefix_bytes)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("could not read {description}: {error}"))?;
    if bytes.len() as u64 != prefix_bytes {
        return Err(format!("{description} ended before its recorded boundary"));
    }
    Ok(bytes)
}

fn files_identical(left: &Path, right: &Path) -> Result<bool, String> {
    let mut left =
        File::open(left).map_err(|error| format!("could not read original media: {error}"))?;
    let mut right =
        File::open(right).map_err(|error| format!("could not read preserved media: {error}"))?;
    let mut left_buffer = [0_u8; 64 * 1024];
    let mut right_buffer = [0_u8; 64 * 1024];
    loop {
        let left_len = read_chunk(&mut left, &mut left_buffer)
            .map_err(|error| format!("could not compare original media: {error}"))?;
        let right_len = read_chunk(&mut right, &mut right_buffer)
            .map_err(|error| format!("could not compare preserved media: {error}"))?;
        if left_len != right_len || left_buffer[..left_len] != right_buffer[..right_len] {
            return Ok(false);
        }
        if left_len == 0 {
            return Ok(true);
        }
    }
}

fn read_chunk(reader: &mut impl Read, buffer: &mut [u8]) -> std::io::Result<usize> {
    let mut length = 0;
    while length < buffer.len() {
        let read = reader.read(&mut buffer[length..])?;
        if read == 0 {
            break;
        }
        length += read;
    }
    Ok(length)
}

fn validate_encoded_track_duration(
    kind: TrackKind,
    duration: fmp4::TrackDuration,
) -> Result<(), String> {
    let too_long = match kind {
        TrackKind::Video => duration.exceeds_milliseconds(fmp4::MAX_OBJECT_DURATION_MS as u64),
        TrackKind::Audio => duration
            .exceeds_milliseconds_with_aac_codec_padding(fmp4::MAX_OBJECT_DURATION_MS as u64),
    };
    if too_long {
        return Err("fMP4 encoded track exceeds the 30-second profile limit".into());
    }
    Ok(())
}

fn write_recovery_artifact(path: &Path, bytes: &[u8], temp_name: &str) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "recovery artifact has no parent directory".to_owned())?;
    let temp_path = parent.join(temp_name);
    if temp_path.exists() {
        fs::remove_file(&temp_path)
            .map_err(|error| format!("could not replace recovery temp: {error}"))?;
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .map_err(|error| format!("could not create recovery artifact: {error}"))?;
    file.write_all(bytes)
        .map_err(|error| format!("could not write recovery artifact: {error}"))?;
    file.sync_all()
        .map_err(|error| format!("could not sync recovery artifact: {error}"))?;
    drop(file);
    fs::rename(&temp_path, path)
        .map_err(|error| format!("could not promote recovery artifact: {error}"))?;
    sync_directory(parent)
}

fn persist_segment_recovery_metadata(
    path: &Path,
    marker: &SegmentRecoveryMetadata,
) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "segment recovery sidecar has no parent directory".to_owned())?;
    let temp = parent.join(format!(
        ".{}.recovery.pending",
        marker.object_id.to_string().to_uppercase()
    ));
    let bytes = serde_json::to_vec(marker).map_err(|error| error.to_string())?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|error| format!("could not create recovery sidecar temp file: {error}"))?;
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|error| format!("could not sync recovery sidecar temp file: {error}"))?;
    drop(file);
    fs::rename(&temp, path)
        .map_err(|error| format!("could not atomically update recovery sidecar: {error}"))?;
    File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| format!("could not sync recovery sidecar directory: {error}"))
}

fn same_recovery_binding(left: &SegmentRecoveryMetadata, right: &SegmentRecoveryMetadata) -> bool {
    left.schema_version == right.schema_version
        && left.session_id == right.session_id
        && left.object_id == right.object_id
        && left.source_id == right.source_id
        && left.segment_index == right.segment_index
        && left.timeline_origin_nanoseconds == right.timeline_origin_nanoseconds
        && left.first_timestamp_nanoseconds == right.first_timestamp_nanoseconds
        && left.started_at_ms == right.started_at_ms
        && left.content_type == right.content_type
        && left.pending_media_file_name == right.pending_media_file_name
        && left.final_media_file_name == right.final_media_file_name
}

fn reconcile_recovery_temps(
    pending: &[PathBuf],
    session_id: Uuid,
    expected_origin_nanoseconds: u64,
    expected_sources: &std::collections::HashSet<String>,
) -> Result<(), String> {
    for temp_path in pending {
        let stable_path = stable_recovery_path_for_temp(temp_path)?;
        let stable = if stable_path.exists() {
            let marker = read_segment_recovery_metadata(&stable_path)?;
            validate_recovery_identity(
                &marker,
                &stable_path,
                session_id,
                expected_origin_nanoseconds,
                expected_sources,
            )?;
            Some(marker)
        } else {
            None
        };
        let temp = read_segment_recovery_metadata(temp_path);
        let temp = match temp {
            Ok(marker) => {
                validate_recovery_record(
                    &marker,
                    session_id,
                    expected_origin_nanoseconds,
                    expected_sources,
                )?;
                let temp_name = temp_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or_else(|| "recovery temp filename is invalid".to_owned())?;
                let expected_temp = format!(
                    ".{}.recovery.pending",
                    marker.object_id.to_string().to_uppercase()
                );
                if temp_name != expected_temp {
                    return Err("recovery temp does not match its object ID".into());
                }
                marker
            }
            Err(error) if stable.is_some() => {
                remove_recovery_temp(temp_path)?;
                tracing::warn!(%error, "removed partial recovery checkpoint with a valid stable marker");
                continue;
            }
            Err(error) => {
                return Err(format!(
                    "recovery temp is incomplete and no stable identity proves its checkpoint safe: {error}"
                ));
            }
        };

        match stable {
            None => {
                // The initial checkpoint may have been fully written and synced
                // before a crash interrupted its atomic rename.
                fs::rename(temp_path, &stable_path).map_err(|error| {
                    format!("could not promote complete initial recovery sidecar: {error}")
                })?;
                sync_directory(&stable_path)?;
            }
            Some(stable) => {
                if !same_recovery_binding(&stable, &temp) {
                    return Err(
                        "stable and temporary recovery sidecars bind different segments".into(),
                    );
                }
                if stable.state == "active" && temp.state != "active" {
                    // The temp contains an interruption transition written
                    // before its journal work. Preserve its event timestamp so
                    // replay can finish idempotently after the atomic rename.
                    fs::rename(temp_path, &stable_path).map_err(|error| {
                        format!("could not promote interrupted recovery checkpoint: {error}")
                    })?;
                    sync_directory(&stable_path)?;
                    continue;
                }
                if temp.last_accepted_timestamp_nanoseconds
                    <= stable.last_accepted_timestamp_nanoseconds
                {
                    // Stable has an equal or newer durable checkpoint, or has
                    // already advanced to the journaled interrupted state.
                    remove_recovery_temp(temp_path)?;
                    continue;
                }
                if stable.state != "active" || temp.state != "active" {
                    return Err(
                        "a newer recovery temp conflicts with a non-active stable marker".into(),
                    );
                }
                fs::rename(temp_path, &stable_path).map_err(|error| {
                    format!("could not promote newer recovery checkpoint: {error}")
                })?;
                sync_directory(&stable_path)?;
            }
        }
    }
    Ok(())
}

fn remove_recovery_temp(path: &Path) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "recovery temp has no parent directory".to_owned())?;
    fs::remove_file(path).map_err(|error| format!("could not remove recovery temp: {error}"))?;
    File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| format!("could not sync recovery temp cleanup: {error}"))
}

fn sync_directory(path: &Path) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "recovery sidecar has no parent directory".to_owned())?;
    File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| format!("could not sync recovery sidecar directory: {error}"))
}

fn capture_timeline_context(
    session_id: Uuid,
    session_directory: &Path,
) -> Result<Option<(u64, std::collections::HashSet<String>)>, String> {
    let path = session_directory.join(".capture-started.json");
    if !path.exists() {
        return Ok(None);
    }
    let bytes = fs::read(&path).map_err(|error| error.to_string())?;
    if bytes.len() > 64 * 1024 {
        return Err("capture recovery marker exceeds 64 KiB".into());
    }
    let marker: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("capture recovery marker is malformed: {error}"))?;
    if marker.get("sessionId").and_then(serde_json::Value::as_str)
        != Some(session_id.to_string().as_str())
    {
        return Err("capture recovery marker session binding does not match".into());
    }
    let origin = marker
        .get("originNanoseconds")
        .and_then(serde_json::Value::as_u64)
        .filter(|origin| *origin > 0)
        .ok_or_else(|| "capture recovery marker has no valid timeline origin".to_owned())?;
    let sources = marker
        .get("sourceIds")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "capture recovery marker has no selected source IDs".to_owned())?
        .iter()
        .map(|value| {
            value
                .as_str()
                .filter(|source| !source.trim().is_empty() && source.len() <= 128)
                .map(str::to_owned)
                .ok_or_else(|| "capture recovery marker has an invalid source ID".to_owned())
        })
        .collect::<Result<std::collections::HashSet<_>, _>>()?;
    if sources.is_empty() || sources.len() > 32 {
        return Err("capture recovery marker has an invalid selected source set".into());
    }
    Ok(Some((origin, sources)))
}

fn session_directory_context(
    session_directory: &Path,
) -> Option<(Uuid, u64, std::collections::HashSet<String>)> {
    let session_id = session_directory
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| Uuid::parse_str(name).ok())?;
    let (origin, sources) = capture_timeline_context(session_id, session_directory)
        .ok()
        .flatten()?;
    Some((session_id, origin, sources))
}

fn next_segment_indices(
    session_id: Uuid,
    session_directory: &Path,
    expected_origin_nanoseconds: u64,
    expected_sources: &std::collections::HashSet<String>,
    journal: &Arc<Mutex<Journal>>,
) -> Result<HashMap<String, u64>, String> {
    let mut next = HashMap::new();
    {
        let journal = journal
            .lock()
            .map_err(|_| "local journal lock unavailable")?;
        for segment in journal
            .session_segments(session_id)
            .map_err(|error| error.to_string())?
        {
            if !expected_sources.contains(&segment.registration.source_id) {
                return Err(
                    "journaled macOS segment source is missing from the recovery marker".into(),
                );
            }
            let index = segment
                .registration
                .segment_index
                .checked_add(1)
                .ok_or_else(|| "macOS segment index is exhausted".to_owned())?;
            next.entry(segment.registration.source_id)
                .and_modify(|prior: &mut u64| *prior = (*prior).max(index))
                .or_insert(index);
        }
    }
    let mut media = Vec::new();
    let mut sidecars = Vec::new();
    let mut pending_sidecars = Vec::new();
    let mut recovery_sidecars = Vec::new();
    let mut pending_recovery_sidecars = Vec::new();
    collect_staged_files(
        session_directory,
        &mut media,
        &mut sidecars,
        &mut pending_sidecars,
        &mut recovery_sidecars,
        &mut pending_recovery_sidecars,
    )?;
    for recovery_path in recovery_sidecars {
        let marker = read_segment_recovery_metadata(&recovery_path)?;
        let matching_media = matching_recovery_media(&recovery_path, &media);
        if matching_media.len() > 1 {
            return Err("segment recovery sidecar matches multiple media files".into());
        }
        if let Some(media_path) = matching_media.first() {
            validate_segment_recovery_metadata(
                &marker,
                &recovery_path,
                media_path,
                session_id,
                expected_origin_nanoseconds,
                expected_sources,
            )?;
            if marker.partial_media_present != Some(true) {
                return Err(
                    "recovery marker does not confirm its single matching partial media file"
                        .into(),
                );
            }
        } else {
            validate_recovery_identity(
                &marker,
                &recovery_path,
                session_id,
                expected_origin_nanoseconds,
                expected_sources,
            )?;
            if marker.partial_media_present != Some(false) {
                return Err(
                    "segment recovery sidecar has no matching media and does not prove its absence"
                        .into(),
                );
            }
        }
        if marker.state != "interrupted" {
            return Err("segment recovery sidecar is not reconciled".into());
        }
        let index = marker
            .segment_index
            .checked_add(1)
            .ok_or_else(|| "macOS segment index is exhausted".to_owned())?;
        next.entry(marker.source_id)
            .and_modify(|prior: &mut u64| *prior = (*prior).max(index))
            .or_insert(index);
    }
    if !pending_sidecars.is_empty() || !pending_recovery_sidecars.is_empty() {
        return Err("macOS staging has incomplete metadata and cannot safely resume".into());
    }
    Ok(next)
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
    let mut recovery_sidecars = Vec::new();
    let mut pending_recovery_sidecars = Vec::new();
    if let Err(error) = collect_staged_files(
        session_directory,
        &mut media_files,
        &mut sidecars,
        &mut pending_sidecars,
        &mut recovery_sidecars,
        &mut pending_recovery_sidecars,
    ) {
        set_failure(
            status,
            format!("could not inspect session staging files: {error}"),
        );
        return;
    }
    let expected_context = match capture_timeline_context(session_id, session_directory) {
        Ok(context) => context,
        Err(error) => {
            if !media_files.is_empty()
                || !sidecars.is_empty()
                || !pending_sidecars.is_empty()
                || !recovery_sidecars.is_empty()
                || !pending_recovery_sidecars.is_empty()
            {
                set_failure(status, error);
                return;
            }
            None
        }
    };
    let (expected_origin, expected_sources) = match expected_context {
        Some((origin, sources)) => (Some(origin), Some(sources)),
        None => (None, None),
    };
    if !pending_recovery_sidecars.is_empty() {
        let (Some(origin), Some(sources)) = (expected_origin, expected_sources.as_ref()) else {
            set_failure(
                status,
                "recovery checkpoint temp has no trusted session identity; preserving it".into(),
            );
            return;
        };
        if let Err(error) =
            reconcile_recovery_temps(&pending_recovery_sidecars, session_id, origin, sources)
        {
            set_failure(
                status,
                format!("could not reconcile recovery checkpoint temp: {error}"),
            );
            return;
        }
        media_files.clear();
        sidecars.clear();
        pending_sidecars.clear();
        recovery_sidecars.clear();
        pending_recovery_sidecars.clear();
        if let Err(error) = collect_staged_files(
            session_directory,
            &mut media_files,
            &mut sidecars,
            &mut pending_sidecars,
            &mut recovery_sidecars,
            &mut pending_recovery_sidecars,
        ) {
            set_failure(
                status,
                format!("could not rescan recovered staging files: {error}"),
            );
            return;
        }
    }
    if let (Some(origin), Some(sources)) = (expected_origin, expected_sources.as_ref()) {
        let pending_media: Vec<PathBuf> = media_files
            .iter()
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(".pending.mp4"))
            })
            .cloned()
            .collect();
        for pending_path in pending_media {
            let recovery_path = match recovery_sidecar_path_for(&pending_path) {
                Ok(path) => path,
                Err(error) => {
                    set_failure(status, error);
                    continue;
                }
            };
            let prepared = read_segment_recovery_metadata(&recovery_path).and_then(|mut marker| {
                validate_segment_recovery_metadata(
                    &marker,
                    &recovery_path,
                    &pending_path,
                    session_id,
                    origin,
                    sources,
                )?;
                prepare_interrupted_salvage(&mut marker, &pending_path, &recovery_path)
            });
            match prepared {
                Ok(Some((final_path, _))) => {
                    media_files.retain(|path| path != &pending_path);
                    if !media_files.contains(&final_path) {
                        media_files.push(final_path);
                    }
                }
                Ok(None) => {}
                Err(error) => set_failure(
                    status,
                    format!("could not salvage interrupted native MP4: {error}"),
                ),
            }
        }
    }
    let mut matched_recovery_sidecars = std::collections::HashSet::new();
    let mut matched_sidecars = std::collections::HashSet::new();
    let media_paths_for_recovery = media_files.clone();
    for recovery_path in &recovery_sidecars {
        if matching_recovery_media(recovery_path, &media_paths_for_recovery).len() > 1 {
            set_failure(
                status,
                format!(
                    "recovery sidecar matches multiple media files: {}",
                    recovery_path.display()
                ),
            );
            return;
        }
    }
    for media_path in media_files {
        let file_name = media_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if file_name.ends_with(".pending.mp4") {
            let recovery_path = match recovery_sidecar_path_for(&media_path) {
                Ok(path) => path,
                Err(error) => {
                    set_failure(status, error);
                    continue;
                }
            };
            let (Some(origin), Some(expected_sources)) =
                (expected_origin, expected_sources.as_ref())
            else {
                set_failure(
                    status,
                    "interrupted MP4 has no trusted session timeline origin".into(),
                );
                continue;
            };
            match read_segment_recovery_metadata(&recovery_path).and_then(|marker| {
                validate_segment_recovery_metadata(
                    &marker,
                    &recovery_path,
                    &media_path,
                    session_id,
                    origin,
                    expected_sources,
                )?;
                account_interrupted_segment(
                    session_id,
                    Some(&media_path),
                    &recovery_path,
                    origin,
                    expected_sources,
                    journal,
                )
            }) {
                Ok(()) => {
                    matched_recovery_sidecars.insert(recovery_path);
                }
                Err(error) => set_failure(
                    status,
                    format!("unfinished native MP4 was preserved and not reconciled: {error}"),
                ),
            }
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
            if let (Some(origin), Some(expected_sources), Ok(recovery_path)) = (
                expected_origin,
                expected_sources.as_ref(),
                recovery_sidecar_path_for(&media_path),
            ) {
                match read_segment_recovery_metadata(&recovery_path).and_then(|marker| {
                    validate_segment_recovery_metadata(
                        &marker,
                        &recovery_path,
                        &media_path,
                        session_id,
                        origin,
                        expected_sources,
                    )?;
                    account_interrupted_segment(
                        session_id,
                        Some(&media_path),
                        &recovery_path,
                        origin,
                        expected_sources,
                        journal,
                    )
                }) {
                    Ok(()) => {
                        matched_recovery_sidecars.insert(recovery_path);
                        continue;
                    }
                    Err(error) => set_failure(
                        status,
                        format!(
                            "finalized MP4 without metadata was preserved and not reconciled: {error}"
                        ),
                    ),
                }
            }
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
        let recovery_path = recovery_sidecar_path_for(&media_path).ok();
        if let Some(path) = recovery_path.as_ref().filter(|path| path.exists()) {
            let (Some(origin), Some(expected_sources)) =
                (expected_origin, expected_sources.as_ref())
            else {
                set_failure(
                    status,
                    "staged MP4 has no trusted session timeline origin".into(),
                );
                continue;
            };
            let marker = match read_segment_recovery_metadata(path) {
                Ok(marker) => marker,
                Err(error) => {
                    set_failure(status, error);
                    continue;
                }
            };
            if validate_segment_recovery_metadata(
                &marker,
                path,
                &media_path,
                session_id,
                origin,
                expected_sources,
            )
            .is_err()
                || !matches!(
                    marker.state.as_str(),
                    "active" | "salvage_ready" | "interrupted_pending_journal" | "interrupted"
                )
                || marker.source_id != sidecar.source_id
                || marker.segment_index != sidecar.segment_index
                || marker.started_at_ms != sidecar.started_at_ms
                || (marker.state != "active" && marker.safe_end_timestamp_nanoseconds.is_none())
            {
                set_failure(
                    status,
                    "finalized MP4 and recovery sidecars do not match".into(),
                );
                continue;
            }
        }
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
                        if let Some(path) = recovery_path.as_ref().filter(|path| path.exists()) {
                            let marker = read_segment_recovery_metadata(path);
                            if marker.is_ok_and(|marker| {
                                marker.safe_end_timestamp_nanoseconds.is_some()
                                    && marker.state != "active"
                            }) {
                                if let (Some(origin), Some(expected_sources)) =
                                    (expected_origin, expected_sources.as_ref())
                                {
                                    if let Err(error) = account_interrupted_segment(
                                        session_id, Some(&media_path), path, origin,
                                        expected_sources, journal,
                                    ) {
                                        set_failure(status, format!("salvaged MP4 tail remains unreconciled: {error}"));
                                        continue;
                                    }
                                }
                            }
                        }
                        if let Some(path) = recovery_path.filter(|path| path.exists()) {
                            matched_recovery_sidecars.insert(path);
                        }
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
    for recovery_path in &recovery_sidecars {
        if matched_recovery_sidecars.contains(recovery_path) {
            continue;
        }
        let has_media =
            !matching_recovery_media(recovery_path, &media_paths_for_recovery).is_empty();
        if has_media {
            continue;
        }
        let (Some(origin), Some(expected_sources)) = (expected_origin, expected_sources.as_ref())
        else {
            set_failure(
                status,
                "orphan recovery marker has no trusted session timeline".into(),
            );
            continue;
        };
        match account_interrupted_segment(
            session_id,
            None,
            recovery_path,
            origin,
            expected_sources,
            journal,
        ) {
            Ok(()) => {
                matched_recovery_sidecars.insert(recovery_path.clone());
            }
            Err(error) => set_failure(
                status,
                format!("recovery marker without media was preserved and not reconciled: {error}"),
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
    for sidecar in recovery_sidecars {
        if !matched_recovery_sidecars.contains(&sidecar) {
            set_failure(
                status,
                format!(
                    "orphan segment recovery sidecar was preserved: {}",
                    sidecar.display()
                ),
            );
        }
    }
    for sidecar in pending_recovery_sidecars {
        set_failure(
            status,
            format!(
                "incomplete segment recovery sidecar was preserved: {}",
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
            let journal = journal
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

fn restore_marker_after_start_failure(
    session_directory: &Path,
    marker_path: &Path,
    prior_marker: Option<&serde_json::Value>,
) {
    if contains_staged_artifacts(session_directory).unwrap_or(true) {
        // Leave the current start marker unstopped so the next launch records
        // an interruption before deciding whether staged media can be paired.
        return;
    }
    if let Some(marker) = prior_marker {
        let _ = persist_capture_marker(session_directory, marker);
    } else {
        let _ = fs::remove_file(marker_path);
        let _ = File::open(session_directory).and_then(|directory| directory.sync_all());
    }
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
    recovery_sidecars: &mut Vec<PathBuf>,
    pending_recovery_sidecars: &mut Vec<PathBuf>,
) -> Result<(), String> {
    for entry in fs::read_dir(directory)
        .map_err(|error| format!("could not read {}: {error}", directory.display()))?
    {
        let entry = entry.map_err(|error| format!("could not read staging entry: {error}"))?;
        let file_type = entry.file_type().map_err(|error| error.to_string())?;
        let path = entry.path();
        if file_type.is_dir() {
            collect_staged_files(
                &path,
                media_files,
                sidecars,
                pending_sidecars,
                recovery_sidecars,
                pending_recovery_sidecars,
            )?;
        } else if file_type.is_file() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.ends_with(".metadata.json") {
                sidecars.push(path);
            } else if name.ends_with(".recovery.json") {
                recovery_sidecars.push(path);
            } else if name.ends_with(".recovery.pending") {
                pending_recovery_sidecars.push(path);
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
                || name.ends_with(".recovery.json")
                || name.ends_with(".recovery.pending")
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
    let mut recovery_sidecars = Vec::new();
    let mut pending_recovery_sidecars = Vec::new();
    collect_staged_files(
        directory,
        &mut media,
        &mut sidecars,
        &mut pending_sidecars,
        &mut recovery_sidecars,
        &mut pending_recovery_sidecars,
    )?;
    if !sidecars.is_empty() || !pending_sidecars.is_empty() || !pending_recovery_sidecars.is_empty()
    {
        return Ok(true);
    }
    let Some((session_id, expected_origin, expected_sources)) =
        session_directory_context(directory)
    else {
        return Ok(!media.is_empty() || !recovery_sidecars.is_empty());
    };
    let mut allowed_media = std::collections::HashSet::new();
    let mut allowed_sidecars = std::collections::HashSet::new();
    for recovery_path in &recovery_sidecars {
        let Ok(marker) = read_segment_recovery_metadata(recovery_path) else {
            return Ok(true);
        };
        if marker.state != "interrupted" {
            return Ok(true);
        }
        let matching_media = matching_recovery_media(recovery_path, &media);
        if matching_media.len() > 1 {
            return Ok(true);
        }
        if let Some(media_path) = matching_media.first() {
            if marker.partial_media_present != Some(true)
                || validate_segment_recovery_metadata(
                    &marker,
                    recovery_path,
                    media_path,
                    session_id,
                    expected_origin,
                    &expected_sources,
                )
                .is_err()
            {
                return Ok(true);
            }
            allowed_media.insert((*media_path).clone());
        } else if marker.partial_media_present != Some(false)
            || validate_recovery_identity(
                &marker,
                recovery_path,
                session_id,
                expected_origin,
                &expected_sources,
            )
            .is_err()
        {
            return Ok(true);
        }
        allowed_sidecars.insert(recovery_path.clone());
    }
    Ok(media.iter().any(|path| !allowed_media.contains(path))
        || recovery_sidecars
            .iter()
            .any(|path| !allowed_sidecars.contains(path)))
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
            CoverageState::Pending => unreachable!(),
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
        if !matches!(state_name, "recording" | "stopping") {
            status.recording_id = None;
            status.source_ids.clear();
        }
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

    const TEST_ORIGIN_NS: u64 = 1_000_000_000;
    const TEST_FIRST_NS: u64 = 2_234_000_000;
    const TEST_SOURCE_ID: &str = "display:1";
    const VIDEO_FRAGMENT: &[u8] =
        include_bytes!("../../../crates/contracts/tests/fixtures/fmp4-video.mp4");
    const AUDIO_FRAGMENT: &[u8] =
        include_bytes!("../../../crates/contracts/tests/fixtures/fmp4-audio.mp4");

    #[test]
    fn native_import_rejects_overlong_capture_intervals_and_accepts_profile_fixtures() {
        assert!(
            validate_finalized_fmp4_window(VIDEO_FRAGMENT, TrackKind::Video, 1_000, 2_000).is_ok()
        );
        assert!(
            validate_finalized_fmp4_window(AUDIO_FRAGMENT, TrackKind::Audio, 1_000, 2_000).is_ok()
        );
        assert!(
            validate_finalized_fmp4_window(VIDEO_FRAGMENT, TrackKind::Video, 1_000, 31_000).is_ok()
        );
        assert!(
            validate_finalized_fmp4_window(VIDEO_FRAGMENT, TrackKind::Video, 1_000, 31_001)
                .is_err()
        );
        assert!(
            validate_finalized_fmp4_window(VIDEO_FRAGMENT, TrackKind::Video, -1, 1_000).is_err()
        );
        assert!(
            validate_finalized_fmp4_window(VIDEO_FRAGMENT, TrackKind::Video, 1_000, 1_000).is_err()
        );
    }

    #[test]
    fn native_audio_duration_allows_codec_padding_but_video_does_not() {
        let audio_with_padding = fmp4::TrackDuration {
            ticks: 30 * 48_000 + 2_048,
            timescale: 48_000,
            aac_sample_rate: Some(48_000),
        };
        assert!(validate_encoded_track_duration(TrackKind::Audio, audio_with_padding).is_ok());
        assert!(validate_encoded_track_duration(
            TrackKind::Audio,
            fmp4::TrackDuration {
                ticks: 30 * 48_000 + 2_049,
                ..audio_with_padding
            }
        )
        .is_err());

        let video_over = fmp4::TrackDuration {
            ticks: 30 * 10_240 + 1,
            timescale: 10_240,
            aac_sample_rate: None,
        };
        assert!(validate_encoded_track_duration(TrackKind::Video, video_over).is_err());
    }

    #[test]
    fn interrupted_salvage_rejects_overlong_window_and_preserves_source_bytes() {
        let directory = scratch_dir();
        let session_id = Uuid::new_v4();
        let mut marker = recovery_marker(session_id);
        marker.safe_byte_length = Some(VIDEO_FRAGMENT.len() as u64);
        marker.safe_end_timestamp_nanoseconds = Some(TEST_ORIGIN_NS + 31_235_000_000);
        let (recovery_path, _) = recovery_paths(&directory, &marker);
        let pending_path = directory.join(&marker.pending_media_file_name);
        fs::write(&pending_path, VIDEO_FRAGMENT).unwrap();
        persist_segment_recovery_metadata(&recovery_path, &marker).unwrap();

        assert!(
            prepare_interrupted_salvage(&mut marker, &pending_path, &recovery_path)
                .unwrap()
                .is_none()
        );
        assert_eq!(fs::read(&pending_path).unwrap(), VIDEO_FRAGMENT);
        assert!(!directory.join(&marker.final_media_file_name).exists());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn interrupted_segment_salvage_uses_only_reported_prefix_and_is_replay_safe() {
        let directory = scratch_dir();
        let session_id = Uuid::new_v4();
        let mut marker = recovery_marker(session_id);
        marker.safe_byte_length = Some(VIDEO_FRAGMENT.len() as u64);
        marker.safe_end_timestamp_nanoseconds = Some(TEST_FIRST_NS + 2_000_000_000);
        marker.last_accepted_timestamp_nanoseconds = TEST_FIRST_NS + 2_000_000_000;
        let (recovery_path, _) = recovery_paths(&directory, &marker);
        let pending_path = directory.join(&marker.pending_media_file_name);
        let mut original_bytes = VIDEO_FRAGMENT.to_vec();
        original_bytes.extend_from_slice(b"truncated fragment tail");
        fs::write(&pending_path, &original_bytes).unwrap();
        persist_segment_recovery_metadata(&recovery_path, &marker).unwrap();

        let (final_path, metadata_path) =
            prepare_interrupted_salvage(&mut marker, &pending_path, &recovery_path)
                .unwrap()
                .unwrap();
        let salvaged = fs::read(&final_path).unwrap();
        assert_eq!(salvaged, VIDEO_FRAGMENT);
        assert_eq!(fmp4::validate(&salvaged, TrackKind::Video), Ok(()));
        let preserved_path = directory.join(format!(".{}.interrupted-original", marker.object_id));
        assert_eq!(fs::read(preserved_path).unwrap(), original_bytes);
        let metadata: StagedSegmentMetadata =
            serde_json::from_slice(&fs::read(metadata_path).unwrap()).unwrap();
        assert_eq!(metadata.ended_at_ms, 3_234);
        assert_eq!(marker.state, "salvage_ready");

        // Recreate the crash window where the stable original was preserved
        // but the pending name had not yet been cleaned up.
        fs::write(&pending_path, &original_bytes).unwrap();
        let replayed = prepare_interrupted_salvage(&mut marker, &pending_path, &recovery_path)
            .unwrap()
            .unwrap();
        assert_eq!(replayed.0, final_path);
        assert_eq!(fs::read(final_path).unwrap(), VIDEO_FRAGMENT);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn interrupted_salvage_preflights_conflicting_existing_artifacts_before_writing() {
        let directory = scratch_dir();
        let session_id = Uuid::new_v4();
        let mut marker = recovery_marker(session_id);
        marker.safe_byte_length = Some(VIDEO_FRAGMENT.len() as u64);
        marker.safe_end_timestamp_nanoseconds = Some(TEST_FIRST_NS + 2_000_000_000);
        let (recovery_path, _) = recovery_paths(&directory, &marker);
        let pending_path = directory.join(&marker.pending_media_file_name);
        let final_path = directory.join(&marker.final_media_file_name);
        let metadata_path = sidecar_path_for(&final_path).unwrap();
        let conflicting = b"preexisting conflicting artifact";
        fs::write(&pending_path, VIDEO_FRAGMENT).unwrap();
        fs::write(&metadata_path, b"conflicting metadata").unwrap();
        persist_segment_recovery_metadata(&recovery_path, &marker).unwrap();

        assert!(prepare_interrupted_salvage(&mut marker, &pending_path, &recovery_path).is_err());
        assert!(!final_path.exists());
        assert_eq!(fs::read(&metadata_path).unwrap(), b"conflicting metadata");

        fs::write(&final_path, conflicting).unwrap();
        assert!(prepare_interrupted_salvage(&mut marker, &pending_path, &recovery_path).is_err());
        assert_eq!(fs::read(&final_path).unwrap(), conflicting);
        assert_eq!(fs::read(&metadata_path).unwrap(), b"conflicting metadata");
        assert_eq!(fs::read(&pending_path).unwrap(), VIDEO_FRAGMENT);
        fs::remove_dir_all(directory).unwrap();
    }

    fn scratch_dir() -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("proctoring-macos-recovery-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn write_capture_context(session_directory: &Path, session_id: Uuid) {
        fs::write(
            session_directory.join(".capture-started.json"),
            serde_json::to_vec(&serde_json::json!({
                "schemaVersion": 1,
                "sessionId": session_id,
                "originNanoseconds": TEST_ORIGIN_NS,
                "recordingDeadline": 10_000,
                "sourceIds": [TEST_SOURCE_ID],
                "stopped": true,
            }))
            .unwrap(),
        )
        .unwrap();
    }

    fn recovery_marker(session_id: Uuid) -> SegmentRecoveryMetadata {
        let object_id = Uuid::new_v4();
        let object_name = object_id.to_string().to_uppercase();
        SegmentRecoveryMetadata {
            schema_version: 1,
            state: "active".into(),
            session_id,
            object_id,
            source_id: TEST_SOURCE_ID.into(),
            segment_index: 7,
            timeline_origin_nanoseconds: TEST_ORIGIN_NS,
            first_timestamp_nanoseconds: TEST_FIRST_NS,
            last_accepted_timestamp_nanoseconds: TEST_FIRST_NS,
            started_at_ms: 1_234,
            content_type: "video/mp4".into(),
            pending_media_file_name: format!(".{object_name}.pending.mp4"),
            final_media_file_name: format!("{object_name}.mp4"),
            interruption_event_at_ms: None,
            partial_media_present: None,
            safe_byte_length: None,
            safe_end_timestamp_nanoseconds: None,
        }
    }

    fn recovery_paths(
        session_directory: &Path,
        marker: &SegmentRecoveryMetadata,
    ) -> (PathBuf, PathBuf) {
        let object_name = marker.object_id.to_string().to_uppercase();
        (
            session_directory.join(format!(".{object_name}.recovery.json")),
            session_directory.join(format!(".{object_name}.recovery.pending")),
        )
    }

    fn recovery_sources() -> std::collections::HashSet<String> {
        [TEST_SOURCE_ID.to_owned()].into_iter().collect()
    }

    fn journal_for(scratch: &Path, session_id: Uuid) -> Arc<Mutex<Journal>> {
        let mut journal = Journal::open_with_media_root(
            scratch.join("journal.sqlite3"),
            scratch.join("evidence"),
        )
        .unwrap();
        journal.admit(session_id, 10_000, 20_000).unwrap();
        journal
            .append_event_next(session_id, "session.admitted", 1_000, b"{}")
            .unwrap();
        Arc::new(Mutex::new(journal))
    }

    #[test]
    fn marker_only_interruption_records_unavailable_point_and_advances_source_index() {
        let scratch = scratch_dir();
        let session_id = Uuid::new_v4();
        let session_directory = scratch.join(session_id.to_string());
        fs::create_dir_all(&session_directory).unwrap();
        write_capture_context(&session_directory, session_id);
        let journal = journal_for(&scratch, session_id);
        let marker = recovery_marker(session_id);
        let (stable_path, _) = recovery_paths(&session_directory, &marker);
        fs::write(&stable_path, serde_json::to_vec(&marker).unwrap()).unwrap();
        account_interrupted_segment(
            session_id,
            None,
            &stable_path,
            TEST_ORIGIN_NS,
            &recovery_sources(),
            &journal,
        )
        .unwrap();

        let marker = read_segment_recovery_metadata(&stable_path).unwrap();
        assert_eq!(marker.state, "interrupted");
        assert_eq!(marker.partial_media_present, Some(false));
        let indices = next_segment_indices(
            session_id,
            &session_directory,
            TEST_ORIGIN_NS,
            &recovery_sources(),
            &journal,
        )
        .unwrap();
        assert_eq!(indices.get(TEST_SOURCE_ID), Some(&8));
        assert!(!contains_staged_artifacts(&session_directory).unwrap());

        let local = journal.lock().unwrap();
        let coverage = local.coverage_ranges(session_id).unwrap();
        assert_eq!(coverage.len(), 1);
        assert_eq!(coverage[0].started_at_ms, 1_234);
        assert_eq!(coverage[0].ended_at_ms, 1_235);
        assert_eq!(coverage[0].state, CoverageState::Unavailable);
        let event = local
            .pending_session_events(session_id, 10)
            .unwrap()
            .into_iter()
            .find(|event| event.kind == "capture.interrupted")
            .unwrap();
        assert_eq!(event.payload["partialMediaPresent"], false);
        assert_eq!(event.payload["startedAtMs"], 1_234);
        assert_eq!(event.payload["endedAtMs"], 1_235);
        drop(local);
        fs::remove_dir_all(scratch).unwrap();
    }

    #[test]
    fn complete_recovery_temp_without_stable_marker_is_promoted() {
        let scratch = scratch_dir();
        let session_id = Uuid::new_v4();
        let session_directory = scratch.join(session_id.to_string());
        fs::create_dir_all(&session_directory).unwrap();
        write_capture_context(&session_directory, session_id);
        let marker = recovery_marker(session_id);
        let (stable_path, temp_path) = recovery_paths(&session_directory, &marker);
        fs::write(&temp_path, serde_json::to_vec(&marker).unwrap()).unwrap();

        reconcile_recovery_temps(
            std::slice::from_ref(&temp_path),
            session_id,
            TEST_ORIGIN_NS,
            &recovery_sources(),
        )
        .unwrap();

        assert!(!temp_path.exists());
        assert_eq!(
            read_segment_recovery_metadata(&stable_path)
                .unwrap()
                .object_id,
            marker.object_id
        );
        fs::remove_dir_all(scratch).unwrap();
    }

    #[test]
    fn partial_recovery_temp_is_removed_only_with_valid_stable_identity() {
        let scratch = scratch_dir();
        let session_id = Uuid::new_v4();
        let session_directory = scratch.join(session_id.to_string());
        fs::create_dir_all(&session_directory).unwrap();
        write_capture_context(&session_directory, session_id);
        let marker = recovery_marker(session_id);
        let (stable_path, temp_path) = recovery_paths(&session_directory, &marker);
        fs::write(&stable_path, serde_json::to_vec(&marker).unwrap()).unwrap();
        fs::write(&temp_path, br#"{"schemaVersion":1"#).unwrap();

        reconcile_recovery_temps(
            std::slice::from_ref(&temp_path),
            session_id,
            TEST_ORIGIN_NS,
            &recovery_sources(),
        )
        .unwrap();

        assert!(!temp_path.exists());
        assert_eq!(
            read_segment_recovery_metadata(&stable_path).unwrap().state,
            "active"
        );
        fs::remove_dir_all(scratch).unwrap();
    }

    #[test]
    fn incomplete_recovery_temp_without_stable_identity_fails_closed() {
        let scratch = scratch_dir();
        let session_id = Uuid::new_v4();
        let session_directory = scratch.join(session_id.to_string());
        fs::create_dir_all(&session_directory).unwrap();
        write_capture_context(&session_directory, session_id);
        let marker = recovery_marker(session_id);
        let (stable_path, temp_path) = recovery_paths(&session_directory, &marker);
        fs::write(&temp_path, b"partial").unwrap();

        let result = reconcile_recovery_temps(
            std::slice::from_ref(&temp_path),
            session_id,
            TEST_ORIGIN_NS,
            &recovery_sources(),
        );

        assert!(result.is_err());
        assert!(!stable_path.exists());
        assert!(temp_path.exists());
        fs::remove_dir_all(scratch).unwrap();
    }

    #[test]
    fn recovery_temp_with_conflicting_segment_binding_fails_closed() {
        let scratch = scratch_dir();
        let session_id = Uuid::new_v4();
        let session_directory = scratch.join(session_id.to_string());
        fs::create_dir_all(&session_directory).unwrap();
        write_capture_context(&session_directory, session_id);
        let stable = recovery_marker(session_id);
        let (stable_path, temp_path) = recovery_paths(&session_directory, &stable);
        let mut conflicting = stable.clone();
        conflicting.segment_index += 1;
        fs::write(&stable_path, serde_json::to_vec(&stable).unwrap()).unwrap();
        fs::write(&temp_path, serde_json::to_vec(&conflicting).unwrap()).unwrap();

        let result = reconcile_recovery_temps(
            std::slice::from_ref(&temp_path),
            session_id,
            TEST_ORIGIN_NS,
            &recovery_sources(),
        );

        assert!(result.is_err());
        assert_eq!(
            read_segment_recovery_metadata(&stable_path)
                .unwrap()
                .segment_index,
            7
        );
        assert!(temp_path.exists());
        fs::remove_dir_all(scratch).unwrap();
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
        let local = journal.lock().unwrap();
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
