//! Bounded Windows Media Foundation segment recorder.
//!
//! Capture packets arrive through the native backend's bounded queue. The
//! recorder owns no more than eight Media Foundation encoders at once and each
//! encoder has bounded input queues in the vendored windows-capture fork. If
//! encoding falls behind, native queues report drops and this module persists
//! explicit coverage gaps.

use super::{
    finalize_media_segment_with_object, record_source_state, AdmittedRecordingWindow,
    CapturePacket, CaptureRuntime, WindowsRecordingStatus,
};
use proctoring_analysis_runtime::activity::{
    InputActivityAccumulator, InputActivityObservation, ProcessRiskEvaluator, ProcessRiskPolicy,
    ProcessRule,
};
use proctoring_analysis_runtime::face_presence::{
    FacePresenceAnalyzer, FacePresenceBackend, FacePresenceObservation, FacePresenceProvenance,
    FacePresenceState, YuNetCliBackend,
};
use proctoring_analysis_runtime::gaze::{
    CalibrationTarget, GazeAnalyzer, GazeBackend, GazeFeatures, GazeObservation, GazeProvenance,
    GazeState, MediaPipeGazeCliBackend,
};
use proctoring_client_core::Journal;
use proctoring_contracts::ProcessRiskPolicySpec;
use proctoring_contracts::{CoverageState, EvidenceReceipt, EvidenceState};
use proctoring_windows_capture::{
    evaluate_process_snapshot, AudioSampleType, AudioSettingsBuilder, AudioSettingsSubType,
    ContainerSettingsBuilder, VideoEncoder, VideoSettingsBuilder, VideoSettingsSubType,
    WindowsInputSampler,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender, TrySendError},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

#[path = "windows_ocr.rs"]
mod windows_ocr;
use windows_ocr::WindowsOcrSampler;

const SEGMENT_NS: u64 = 30_000_000_000;
const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
const MAX_DIMENSION: u32 = 8_192;
const MAX_ENCODERS: usize = 8;
const MAX_STAGING_METADATA_BYTES: u64 = 64 * 1024;
const CAMERA_SAMPLE_INTERVAL_NS: u64 = 5_000_000_000;
const CALIBRATION_SAMPLE_INTERVAL_NS: u64 = 1_000_000_000;
const CAMERA_SAMPLE_QUEUE_DEPTH: usize = 1;
const CAMERA_SAMPLE_WIDTH: u32 = 320;
const CAMERA_SAMPLE_HEIGHT: u32 = 320;

struct CameraSampleTask {
    timestamp_ns: u64,
    capture_offset_ms: i64,
    bgr: Vec<u8>,
}

struct CameraAnalysisWorker {
    sender: Option<SyncSender<CameraSampleTask>>,
    worker: Option<JoinHandle<()>>,
}

const INPUT_ACTIVITY_TICK: Duration = Duration::from_secs(1);

struct InputActivityWorker {
    stop: Option<SyncSender<()>>,
    worker: Option<JoinHandle<()>>,
    inline_unavailable: Option<UnavailableInputTicker>,
    capture_origin_ns: u64,
    timer_origin: Instant,
}

struct ProcessRiskWorker {
    stop: Option<SyncSender<()>>,
    worker: Option<JoinHandle<()>>,
}

struct UnavailableInputTicker {
    window_start_ns: u64,
    next_tick_ns: u64,
    reason: String,
}

impl UnavailableInputTicker {
    fn new(start_ns: u64, reason: String) -> Self {
        Self {
            window_start_ns: start_ns.max(1),
            next_tick_ns: start_ns.saturating_add(1_000_000_000),
            reason,
        }
    }

    fn tick(&mut self, now_ns: u64) -> Result<Option<InputActivityObservation>, String> {
        if now_ns < self.next_tick_ns || now_ns <= self.window_start_ns {
            return Ok(None);
        }
        let observation = unavailable_input_activity(self.window_start_ns, now_ns, &self.reason)?;
        self.window_start_ns = now_ns;
        self.next_tick_ns = now_ns.saturating_add(1_000_000_000);
        Ok(Some(observation))
    }

    fn finish(&mut self, now_ns: u64) -> Result<Option<InputActivityObservation>, String> {
        if now_ns <= self.window_start_ns {
            return Ok(None);
        }
        let observation = unavailable_input_activity(self.window_start_ns, now_ns, &self.reason)?;
        self.window_start_ns = now_ns;
        Ok(Some(observation))
    }
}

impl InputActivityWorker {
    fn start(
        session_id: Uuid,
        journal: Arc<Mutex<Journal>>,
        timeline_offset_ms: i64,
        capture_origin_ns: u64,
    ) -> Result<Self, String> {
        let timer_origin = Instant::now();
        let sampler = match WindowsInputSampler::start(capture_origin_ns) {
            Ok(sampler) => sampler,
            Err(error) => {
                return Self::start_unavailable(
                    session_id,
                    journal,
                    timeline_offset_ms,
                    capture_origin_ns,
                    format!("Windows input hook startup failed: {error}"),
                );
            }
        };
        let (stop, stopped) = mpsc::sync_channel(1);
        let worker_origin = timer_origin;
        let fallback_journal = Arc::clone(&journal);
        let worker = match thread::Builder::new()
            .name("proctoring-windows-input-activity".into())
            .spawn(move || {
                let mut sampler = sampler;
                loop {
                    match stopped.recv_timeout(INPUT_ACTIVITY_TICK) {
                        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                    let now_ns = capture_origin_ns.saturating_add(
                        worker_origin
                            .elapsed()
                            .as_nanos()
                            .min(u64::MAX as u128) as u64,
                    );
                    match sampler.poll(now_ns) {
                        Ok(observations) => {
                            if let Err(error) = append_input_activity_events(
                                &journal,
                                session_id,
                                timeline_offset_ms,
                                &observations,
                            ) {
                                tracing::warn!(%error, "could not persist Windows input activity");
                            }
                        }
                        Err(error) => {
                            let reason = format!("Windows input activity timer failed: {error}");
                            tracing::warn!(%error, "Windows input activity timer failed");
                            let observation = sampler.stop(
                                now_ns,
                                &reason,
                            );
                            if let Ok(observation) = observation {
                                if let Err(error) = append_input_activity_event(
                                    &journal,
                                    session_id,
                                    timeline_offset_ms,
                                    &observation,
                                ) {
                                    tracing::warn!(%error, "could not persist Windows input timer failure");
                                }
                            }
                            let mut unavailable = UnavailableInputTicker::new(now_ns, reason);
                            loop {
                                let stopping = match stopped.recv_timeout(INPUT_ACTIVITY_TICK) {
                                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => true,
                                    Err(mpsc::RecvTimeoutError::Timeout) => false,
                                };
                                let tick_ns = capture_origin_ns.saturating_add(
                                    worker_origin
                                        .elapsed()
                                        .as_nanos()
                                        .min(u64::MAX as u128)
                                        as u64,
                                );
                                let result = if stopping {
                                    unavailable.finish(tick_ns)
                                } else {
                                    unavailable.tick(tick_ns)
                                };
                                if let Ok(Some(observation)) = result {
                                    if let Err(error) = append_input_activity_event(
                                        &journal,
                                        session_id,
                                        timeline_offset_ms,
                                        &observation,
                                    ) {
                                        tracing::warn!(%error, "could not persist unavailable Windows timer interval");
                                    }
                                }
                                if stopping {
                                    break;
                                }
                            }
                            return;
                        }
                    }
                }

                let now_ns = capture_origin_ns.saturating_add(
                    worker_origin
                        .elapsed()
                        .as_nanos()
                        .min(u64::MAX as u128) as u64,
                );
                match sampler.poll(now_ns) {
                    Ok(observations) => {
                        if let Err(error) = append_input_activity_events(
                            &journal,
                            session_id,
                            timeline_offset_ms,
                            &observations,
                        ) {
                            tracing::warn!(%error, "could not persist final Windows input activity");
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "final Windows input activity poll failed");
                    }
                }
                match sampler.stop(now_ns, "Windows input activity sampling stopped") {
                    Ok(observation) => {
                        if let Err(error) = append_input_activity_event(
                            &journal,
                            session_id,
                            timeline_offset_ms,
                            &observation,
                        ) {
                            tracing::warn!(%error, "could not persist Windows input sampler stop");
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "Windows input hook shutdown failed");
                        if let Ok(observation) = unavailable_input_activity(
                            now_ns.saturating_sub(1),
                            now_ns,
                            &format!("Windows input hook shutdown failed: {error}"),
                        ) {
                            if let Err(error) = append_input_activity_event(
                                &journal,
                                session_id,
                                timeline_offset_ms,
                                &observation,
                            ) {
                                tracing::warn!(%error, "could not persist Windows hook shutdown failure");
                            }
                        }
                    }
                }
            }) {
            Ok(worker) => worker,
            Err(error) => {
                return Self::start_unavailable(
                    session_id,
                    fallback_journal,
                    timeline_offset_ms,
                    capture_origin_ns,
                    format!("Windows input activity sampler thread could not start: {error}"),
                );
            }
        };
        Ok(Self {
            stop: Some(stop),
            worker: Some(worker),
            inline_unavailable: None,
            capture_origin_ns,
            timer_origin,
        })
    }

    fn start_unavailable(
        session_id: Uuid,
        journal: Arc<Mutex<Journal>>,
        timeline_offset_ms: i64,
        capture_origin_ns: u64,
        reason: String,
    ) -> Result<Self, String> {
        let timer_origin = Instant::now();
        let worker_origin = timer_origin;
        let (stop, stopped) = mpsc::sync_channel(1);
        let fallback_reason = reason.clone();
        let worker = thread::Builder::new()
            .name("proctoring-windows-input-unavailable".into())
            .spawn(move || {
                let mut unavailable =
                    UnavailableInputTicker::new(capture_origin_ns, reason.clone());
                loop {
                    let stopping = match stopped.recv_timeout(INPUT_ACTIVITY_TICK) {
                        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => true,
                        Err(mpsc::RecvTimeoutError::Timeout) => false,
                    };
                    let now_ns = capture_origin_ns.saturating_add(
                        worker_origin
                            .elapsed()
                            .as_nanos()
                            .min(u64::MAX as u128) as u64,
                    );
                    let result = if stopping {
                        unavailable.finish(now_ns)
                    } else {
                        unavailable.tick(now_ns)
                    };
                    match result {
                        Ok(Some(observation)) => {
                            if let Err(error) = append_input_activity_event(
                                &journal,
                                session_id,
                                timeline_offset_ms,
                                &observation,
                            ) {
                                tracing::warn!(%error, "could not persist unavailable Windows input activity");
                            }
                        }
                        Ok(None) => {}
                        Err(error) => tracing::warn!(%error, "could not close unavailable Windows input window"),
                    }
                    if stopping {
                        break;
                    }
                }
            });
        match worker {
            Ok(worker) => Ok(Self {
                stop: Some(stop),
                worker: Some(worker),
                inline_unavailable: None,
                capture_origin_ns,
                timer_origin,
            }),
            Err(error) => Ok(Self {
                stop: None,
                worker: None,
                inline_unavailable: Some(UnavailableInputTicker::new(
                    capture_origin_ns,
                    format!("{fallback_reason}; unavailable timer thread could not start: {error}"),
                )),
                capture_origin_ns,
                timer_origin,
            }),
        }
    }

    fn finish(&mut self, journal: &Arc<Mutex<Journal>>, session_id: Uuid, timeline_offset_ms: i64) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            if worker.join().is_err() {
                let now_ns = self.capture_origin_ns.saturating_add(
                    self.timer_origin.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                );
                if let Ok(observation) = unavailable_input_activity(
                    now_ns.saturating_sub(1),
                    now_ns,
                    "Windows input activity timer thread stopped unexpectedly",
                ) {
                    if let Err(error) = append_input_activity_event(
                        journal,
                        session_id,
                        timeline_offset_ms,
                        &observation,
                    ) {
                        tracing::warn!(%error, "could not persist Windows timer thread failure");
                    }
                }
            }
        }
        if let Some(unavailable) = self.inline_unavailable.as_mut() {
            let now_ns =
                self.capture_origin_ns.saturating_add(
                    self.timer_origin.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                );
            match unavailable.finish(now_ns) {
                Ok(Some(observation)) => {
                    if let Err(error) = append_input_activity_event(
                        journal,
                        session_id,
                        timeline_offset_ms,
                        &observation,
                    ) {
                        tracing::warn!(%error, "could not persist final inline unavailable activity");
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, "could not close final inline unavailable activity")
                }
            }
        }
    }

    fn tick_inline(
        &mut self,
        journal: &Arc<Mutex<Journal>>,
        session_id: Uuid,
        timeline_offset_ms: i64,
    ) {
        let Some(unavailable) = self.inline_unavailable.as_mut() else {
            return;
        };
        let now_ns = self
            .capture_origin_ns
            .saturating_add(self.timer_origin.elapsed().as_nanos().min(u64::MAX as u128) as u64);
        match unavailable.tick(now_ns) {
            Ok(Some(observation)) => {
                if let Err(error) = append_input_activity_event(
                    journal,
                    session_id,
                    timeline_offset_ms,
                    &observation,
                ) {
                    tracing::warn!(%error, "could not persist inline unavailable activity");
                }
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, "could not create inline unavailable activity"),
        }
    }
}

impl Drop for InputActivityWorker {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl ProcessRiskWorker {
    fn start(
        session_id: Uuid,
        journal: Arc<Mutex<Journal>>,
        timeline_offset_ms: i64,
        capture_origin_ns: u64,
        policy_spec: Option<ProcessRiskPolicySpec>,
    ) -> Self {
        let (stop, stopped) = mpsc::sync_channel(1);
        let fallback_journal = Arc::clone(&journal);
        let worker = thread::Builder::new()
            .name("proctoring-windows-process-risk".into())
            .spawn(move || {
                let mut evaluator = ProcessRiskEvaluator::default();
                let Some(spec) = policy_spec else {
                    let observation = evaluator.unavailable(
                        capture_origin_ns.max(1),
                        None,
                        "host process-risk policy is not authorized or configured",
                    );
                    if let Ok(observation) = observation {
                        if let Err(error) = append_process_risk_event(
                            &journal,
                            session_id,
                            timeline_offset_ms,
                            capture_origin_ns,
                            &observation,
                        ) {
                            tracing::warn!(%error, "could not persist unavailable process-risk status");
                        }
                    }
                    return;
                };
                let rules: Vec<ProcessRule> = spec
                    .rules
                    .iter()
                    .map(|rule| ProcessRule {
                        id: rule.id.clone(),
                        executable_names: rule.executable_names.clone(),
                    })
                    .collect();
                let policy = match ProcessRiskPolicy::new(&spec.version, &rules) {
                    Ok(policy) => policy,
                    Err(_) => {
                        if let Ok(observation) = evaluator.unavailable(
                            capture_origin_ns.max(1),
                            Some(&spec.version),
                            "host process-risk policy failed local validation",
                        ) {
                            let _ = append_process_risk_event(
                                &journal,
                                session_id,
                                timeline_offset_ms,
                                capture_origin_ns,
                                &observation,
                            );
                        }
                        return;
                    }
                };
                let cadence = Duration::from_secs(spec.snapshot_interval_secs.clamp(30, 3600) as u64);
                let origin = Instant::now();
                loop {
                    let timestamp_ns = capture_origin_ns.saturating_add(
                        origin.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                    );
                    let observation = match evaluate_process_snapshot(
                        &mut evaluator,
                        timestamp_ns,
                        &policy,
                    ) {
                        Ok(observation) => observation,
                        Err(_) => match evaluator.unavailable(
                            timestamp_ns,
                            Some(&spec.version),
                            "Windows process snapshot failed",
                        ) {
                            Ok(observation) => observation,
                            Err(_) => continue,
                        },
                    };
                    if let Err(error) = append_process_risk_event(
                        &journal,
                        session_id,
                        timeline_offset_ms,
                        capture_origin_ns,
                        &observation,
                    ) {
                        tracing::warn!(%error, "could not persist Windows process-risk observation");
                    }
                    match stopped.recv_timeout(cadence) {
                        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                }
            })
            .ok();
        if worker.is_none() {
            let mut evaluator = ProcessRiskEvaluator::default();
            if let Ok(observation) = evaluator.unavailable(
                capture_origin_ns.max(1),
                None,
                "Windows process-risk worker could not start",
            ) {
                if let Err(error) = append_process_risk_event(
                    &fallback_journal,
                    session_id,
                    timeline_offset_ms,
                    capture_origin_ns,
                    &observation,
                ) {
                    tracing::warn!(%error, "could not persist process-risk worker startup failure");
                }
            }
        }
        Self {
            stop: worker.as_ref().map(|_| stop),
            worker,
        }
    }
}

impl Drop for ProcessRiskWorker {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn append_process_risk_event(
    journal: &Arc<Mutex<Journal>>,
    session_id: Uuid,
    timeline_offset_ms: i64,
    capture_origin_ns: u64,
    observation: &proctoring_analysis_runtime::activity::ProcessRiskObservation,
) -> Result<(), String> {
    let payload = serde_json::to_vec(observation).map_err(|error| error.to_string())?;
    let elapsed_ms = observation
        .captured_at_ns
        .saturating_sub(capture_origin_ns)
        .checked_div(1_000_000)
        .unwrap_or(0)
        .min(i64::MAX as u64) as i64;
    journal
        .lock()
        .map_err(|_| "local journal lock unavailable")?
        .append_event_next(
            session_id,
            "analysis.process_risk",
            timeline_offset_ms
                .saturating_add(elapsed_ms)
                .saturating_add(1)
                .max(1),
            &payload,
        )
        .map(|_| ())
        .map_err(|error| format!("could not persist Windows process-risk observation: {error}"))
}

fn unavailable_input_activity(
    start_ns: u64,
    ended_ns: u64,
    reason: &str,
) -> Result<InputActivityObservation, String> {
    if ended_ns <= start_ns {
        return Err("unavailable activity interval must have positive duration".into());
    }
    let mut accumulator =
        InputActivityAccumulator::new("input:windows", start_ns.max(1), 5_000_000_000)
            .map_err(|error| error.to_string())?;
    accumulator
        .mark_unavailable(ended_ns, reason)
        .map_err(|error| error.to_string())
}

fn append_input_activity_events(
    journal: &Arc<Mutex<Journal>>,
    session_id: Uuid,
    timeline_offset_ms: i64,
    observations: &[InputActivityObservation],
) -> Result<(), String> {
    for observation in observations {
        append_input_activity_event(journal, session_id, timeline_offset_ms, observation)?;
    }
    Ok(())
}

fn append_input_activity_event(
    journal: &Arc<Mutex<Journal>>,
    session_id: Uuid,
    timeline_offset_ms: i64,
    observation: &InputActivityObservation,
) -> Result<(), String> {
    let payload = serde_json::to_vec(observation).map_err(|error| error.to_string())?;
    let occurred_at_ms = timeline_offset_ms
        .saturating_add((observation.ended_at_ns / 1_000_000).min(i64::MAX as u64) as i64)
        .saturating_add(1)
        .max(1);
    journal
        .lock()
        .map_err(|_| "local journal lock unavailable")?
        .append_event_next(
            session_id,
            "analysis.input_activity",
            occurred_at_ms,
            &payload,
        )
        .map(|_| ())
        .map_err(|error| format!("could not persist Windows input activity event: {error}"))
}

impl CameraAnalysisWorker {
    fn start(
        session_id: Uuid,
        journal: Arc<Mutex<Journal>>,
        gaze_calibration: Arc<Mutex<super::WindowsGazeCalibration>>,
    ) -> Self {
        let (sender, receiver) = mpsc::sync_channel::<CameraSampleTask>(CAMERA_SAMPLE_QUEUE_DEPTH);
        let worker = thread::Builder::new()
            .name("proctoring-windows-camera-analysis".into())
            .spawn(move || {
                let mut face_analyzer = FacePresenceAnalyzer::new("camera:primary")
                    .expect("static camera source identifier is valid");
                let face_backend = YuNetCliBackend::discover_from_env().ok();
                let mut gaze_analyzer = GazeAnalyzer::new("camera:primary")
                    .expect("static camera source identifier is valid");
                let gaze_backend = MediaPipeGazeCliBackend::discover_from_env().ok();
                while let Ok(sample) = receiver.recv() {
                    let face_observation = match face_backend.as_ref() {
                        Some(backend) => face_analyzer.analyze(
                            sample.timestamp_ns,
                            &sample.bgr,
                            backend as &dyn FacePresenceBackend,
                        ),
                        None => face_analyzer.mark_unavailable(
                            sample.timestamp_ns,
                            "approved face helper or model is not configured",
                        ),
                    };
                    let face_payload = match face_observation {
                        Ok(observation) => observation,
                        Err(error) => FacePresenceObservation {
                            source_id: "camera:primary".into(),
                            timeline_offset_ns: sample.timestamp_ns,
                            frame_width: CAMERA_SAMPLE_WIDTH,
                            frame_height: CAMERA_SAMPLE_HEIGHT,
                            state: FacePresenceState::Failed,
                            face_count: None,
                            strongest_score: None,
                            reason: Some(format!("face analysis input rejected: {error}")),
                            provenance: FacePresenceProvenance {
                                component_id: "proctoring.native.face-presence",
                                component_version: env!("CARGO_PKG_VERSION"),
                                model_id: None,
                                model_version: None,
                                model_sha256: None,
                                configuration_id: None,
                            },
                        },
                    };
                    if let Err(error) = append_face_presence_event(
                        &journal,
                        session_id,
                        sample.capture_offset_ms,
                        &face_payload,
                    ) {
                        tracing::warn!(%error, "could not persist Windows face analysis result");
                    }

                    let calibration = gaze_calibration
                        .lock()
                        .ok()
                        .and_then(|state| state.calibration.clone());
                    let gaze_analysis = match gaze_backend.as_ref() {
                        Some(backend) => gaze_analyzer.analyze_with_features(
                            sample.timestamp_ns,
                            &sample.bgr,
                            backend as &dyn GazeBackend,
                            calibration.as_ref(),
                        ),
                        None => gaze_analyzer
                            .mark_unavailable(
                                sample.timestamp_ns,
                                "approved gaze helper or model is not configured",
                            )
                            .map(|observation| proctoring_analysis_runtime::gaze::GazeAnalysis {
                                observation,
                                features: None,
                            }),
                    };
                    let (gaze_payload, features) = match gaze_analysis {
                        Ok(analysis) => (analysis.observation, analysis.features),
                        Err(error) => (GazeObservation {
                            source_id: "camera:primary".into(),
                            timeline_offset_ns: sample.timestamp_ns,
                            state: GazeState::Failed,
                            screen_x: None,
                            screen_y: None,
                            confidence: None,
                            calibration_id: None,
                            reason: Some(format!("gaze analysis input rejected: {error}")),
                            provenance: GazeProvenance {
                                component_id: "proctoring.native.gaze",
                                component_version: env!("CARGO_PKG_VERSION").into(),
                                runtime_version: None,
                                model_id: None,
                                model_version: None,
                                model_sha256: None,
                                configuration_id: None,
                            },
                        }, None),
                    };
                    if let Ok(mut calibration_state) = gaze_calibration.lock() {
                        if calibration_state.status == "calibrating" {
                            if gaze_payload.state == GazeState::Unavailable {
                                calibration_state.status = "unavailable".into();
                                calibration_state.message = gaze_payload.reason.clone();
                                calibration_state.collector = None;
                            } else if gaze_payload.state == GazeState::Failed {
                                calibration_state.status = "failed".into();
                                calibration_state.message = gaze_payload.reason.clone();
                                calibration_state.collector = None;
                            } else if let Some(features) = features {
                                record_gaze_calibration_sample(
                                    session_id,
                                    &mut calibration_state,
                                    features,
                                );
                            } else if gaze_payload.state == GazeState::LowConfidence {
                                calibration_state.message = Some(
                                    "Gaze confidence is low. Keep looking at the target; the sample was not counted.".into(),
                                );
                            }
                        }
                    }
                    if let Err(error) = append_gaze_event(
                        &journal,
                        session_id,
                        sample.capture_offset_ms,
                        &gaze_payload,
                    ) {
                        tracing::warn!(%error, "could not persist Windows gaze analysis result");
                    }
                }
            })
            .ok();
        Self {
            sender: worker.as_ref().map(|_| sender),
            worker,
        }
    }

    fn submit(&self, sample: CameraSampleTask) -> Result<(), CameraSampleTask> {
        let Some(sender) = &self.sender else {
            return Err(sample);
        };
        match sender.try_send(sample) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(sample) | TrySendError::Disconnected(sample)) => Err(sample),
        }
    }

    fn finish(&mut self) {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }

    fn is_running(&self) -> bool {
        self.worker.is_some()
    }
}

fn record_gaze_calibration_sample(
    session_id: Uuid,
    state: &mut super::WindowsGazeCalibration,
    features: GazeFeatures,
) {
    if state
        .target_started
        .is_none_or(|started| started.elapsed() < Duration::from_secs(2))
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
            state.target_started = Some(Instant::now());
            if target_completed {
                state.message = Some(match collector.progress().next_target {
                    Some(next) => format!(
                        "Target complete. Look at the next target: {}.",
                        calibration_target_label(next)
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
                            let display_id = state.display_id.as_deref().unwrap_or_default();
                            match crate::auth::store_gaze_calibration(
                                session_id,
                                display_id,
                                &calibration,
                            ) {
                                Ok(()) => {
                                    state.calibration = Some(calibration);
                                    state.status = "calibrated".into();
                                    state.message = Some("Calibration saved for this session and display. Screen coordinates are now available.".into());
                                }
                                Err(error) => {
                                    state.calibration = None;
                                    state.status = "failed".into();
                                    state.message = Some(format!("Calibration could not be saved; screen coordinates remain unavailable. {error}"));
                                }
                            }
                        }
                        Err(error) => {
                            state.status = "failed".into();
                            state.calibration = None;
                            state.message = Some(format!("Calibration fit failed; screen coordinates remain unavailable. {error}"));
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
}

fn calibration_target_label(target: CalibrationTarget) -> &'static str {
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

impl Drop for CameraAnalysisWorker {
    fn drop(&mut self) {
        self.finish();
    }
}

struct SegmentEncoder {
    encoder: Option<VideoEncoder>,
    object_id: Uuid,
    pending_path: PathBuf,
    final_path: PathBuf,
    pending_metadata_path: PathBuf,
    final_metadata_path: PathBuf,
    source_id: String,
    content_type: &'static str,
    segment_index: u64,
    started_ns: u64,
    ended_ns: u64,
    video_dimensions: Option<(u32, u32)>,
    audio_sample_rate: Option<u32>,
}

struct Recorder {
    session_id: Uuid,
    admitted: AdmittedRecordingWindow,
    journal: Arc<Mutex<Journal>>,
    root: PathBuf,
    display_ids: HashMap<String, String>,
    writers: HashMap<String, SegmentEncoder>,
    next_indices: HashMap<String, u64>,
    last_timestamps: HashMap<String, u64>,
    timeline_offset_ms: i64,
    status: Arc<Mutex<WindowsRecordingStatus>>,
    camera_analysis: CameraAnalysisWorker,
    display_ocr: WindowsOcrSampler,
    input_activity: Option<InputActivityWorker>,
    process_risk: Option<ProcessRiskWorker>,
    gaze_calibration: Arc<Mutex<super::WindowsGazeCalibration>>,
    next_camera_sample_ns: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StagedSegmentMetadata {
    schema_version: u32,
    state: String,
    session_id: Uuid,
    object_id: Uuid,
    source_id: String,
    segment_index: u64,
    started_at_ms: i64,
    ended_at_ms: Option<i64>,
    content_type: String,
    recording_deadline_unix_ms: i64,
    size_bytes: Option<u64>,
    sha256: Option<String>,
    media_file_name: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RecoveryDisposition {
    schema_version: u32,
    object_key: String,
    classification: String,
    source_id: String,
    started_at_ms: i64,
    ended_at_ms: i64,
    artifact_name: String,
    reason: String,
}

#[derive(Default)]
struct RecoveryOutcome {
    timeline_offset_ms: i64,
    finalized_segments: u64,
    coverage_records: u64,
    next_indices: HashMap<String, u64>,
}

pub(crate) fn unix_time_ms() -> Result<i64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .map_err(|_| "system clock is before Unix epoch".into())
}

pub(crate) fn run_recording(
    session_id: Uuid,
    display_ids: Vec<String>,
    camera_device_id: String,
    system_audio: bool,
    microphone: bool,
    admitted: AdmittedRecordingWindow,
    journal: Arc<Mutex<Journal>>,
    evidence_root: PathBuf,
    live_tap: proctoring_windows_capture::LiveFrameTap,
    process_risk_policy: Option<ProcessRiskPolicySpec>,
    gaze_calibration: Arc<Mutex<super::WindowsGazeCalibration>>,
    status: Arc<Mutex<WindowsRecordingStatus>>,
    stop: Arc<AtomicBool>,
) {
    let started = Instant::now();
    let session_root = evidence_root.join(session_id.to_string());
    if let Err(error) = fs::create_dir_all(&session_root) {
        set_terminal_status(
            &status,
            "failed",
            Some(format!(
                "could not create Windows evidence directory: {error}"
            )),
            started.elapsed(),
        );
        return;
    }
    let mut recovery = match recover_staged_segments(session_id, admitted, &session_root, &journal)
    {
        Ok(recovery) => recovery,
        Err(error) => {
            set_terminal_status(
                &status,
                "failed",
                Some(format!("Windows evidence recovery failed safely: {error}")),
                started.elapsed(),
            );
            return;
        }
    };
    let runtime = CaptureRuntime::start_with_camera_and_live_tap(
        &display_ids,
        Some(&camera_device_id),
        system_audio,
        microphone,
        live_tap,
    );
    let mut runtime = match runtime {
        Ok(runtime) => runtime,
        Err(error) => {
            set_terminal_status(
                &status,
                "failed",
                Some(error.to_string()),
                started.elapsed(),
            );
            return;
        }
    };
    let mut admitted = admitted;
    match unix_time_ms() {
        Ok(capture_started_at) if capture_started_at < admitted.recording_deadline_unix_ms => {
            admitted.started_at_unix_ms =
                capture_started_at.saturating_sub(recovery.timeline_offset_ms.max(0));
            if admitted.started_at_unix_ms <= 0 {
                let _ = runtime.stop();
                set_terminal_status(
                    &status,
                    "failed",
                    Some("recovered Windows recording timeline could not be rebased safely".into()),
                    started.elapsed(),
                );
                return;
            }
        }
        Ok(_) => {
            let _ = runtime.stop();
            set_terminal_status(
                &status,
                "failed",
                Some("recording deadline passed while native capture was starting".into()),
                started.elapsed(),
            );
            return;
        }
        Err(error) => {
            let _ = runtime.stop();
            set_terminal_status(&status, "failed", Some(error), started.elapsed());
            return;
        }
    }
    let mut display_map = HashMap::new();
    for (index, id) in display_ids.iter().enumerate() {
        display_map.insert(id.clone(), format!("display:{index}"));
    }
    let mut sources = display_map.values().cloned().collect::<Vec<_>>();
    sources.push("camera:primary".into());
    sources.push("audio:microphone:default".into());
    if system_audio {
        sources.push("audio:system:default-render".into());
    }
    let started_event = serde_json::json!({
        "sessionId": session_id,
        "startedAtMs": recovery.timeline_offset_ms.saturating_add(1),
        "recoveredTimelineOffsetMs": recovery.timeline_offset_ms,
        "sources": sources,
        "recordingDeadline": admitted.recording_deadline_unix_ms / 1_000,
        "segmentDurationSeconds": SEGMENT_NS / 1_000_000_000,
        "encoder": "windows-media-foundation-h264-aac-bounded-v1",
    });
    match serde_json::to_vec(&started_event)
        .map_err(|error| error.to_string())
        .and_then(|payload| {
            journal
                .lock()
                .map_err(|_| "local journal lock unavailable".to_owned())?
                .append_event_next(
                    session_id,
                    "capture.started",
                    recovery.timeline_offset_ms.saturating_add(1),
                    &payload,
                )
                .map_err(|error| error.to_string())
        }) {
        Ok(_) => {}
        Err(error) => {
            let _ = runtime.stop();
            set_terminal_status(&status, "failed", Some(error), started.elapsed());
            return;
        }
    }
    if let Ok(mut value) = status.lock() {
        value.state = "recording".into();
        value.finalized_segments = recovery.finalized_segments;
        value.coverage_records = recovery.coverage_records;
    }

    let camera_analysis = CameraAnalysisWorker::start(
        session_id,
        Arc::clone(&journal),
        Arc::clone(&gaze_calibration),
    );
    let display_ocr = WindowsOcrSampler::start(session_id, Arc::clone(&journal));
    let capture_origin_ns = runtime.elapsed_ns().max(1);
    let process_risk = ProcessRiskWorker::start(
        session_id,
        Arc::clone(&journal),
        recovery.timeline_offset_ms,
        capture_origin_ns,
        process_risk_policy,
    );
    let input_activity = match InputActivityWorker::start(
        session_id,
        Arc::clone(&journal),
        recovery.timeline_offset_ms,
        capture_origin_ns,
    ) {
        Ok(worker) => Some(worker),
        Err(error) => {
            tracing::warn!(%error, "Windows input activity hooks are unavailable");
            Some(InputActivityWorker {
                stop: None,
                worker: None,
                inline_unavailable: Some(UnavailableInputTicker::new(capture_origin_ns, error)),
                capture_origin_ns,
                timer_origin: Instant::now(),
            })
        }
    };
    let mut recorder = Recorder {
        session_id,
        admitted,
        journal,
        root: session_root,
        display_ids: display_map,
        writers: HashMap::new(),
        next_indices: std::mem::take(&mut recovery.next_indices),
        last_timestamps: HashMap::new(),
        timeline_offset_ms: recovery.timeline_offset_ms,
        status: Arc::clone(&status),
        camera_analysis,
        display_ocr,
        input_activity,
        process_risk: Some(process_risk),
        gaze_calibration,
        next_camera_sample_ns: CAMERA_SAMPLE_INTERVAL_NS,
    };
    let deadline_unix_ms = admitted.recording_deadline_unix_ms;
    let mut terminal_state = "stopped";
    let mut first_error = None;
    while !stop.load(Ordering::Relaxed) {
        match unix_time_ms() {
            Ok(now) if now >= deadline_unix_ms => {
                terminal_state = "deadline_reached";
                break;
            }
            Ok(_) => {}
            Err(error) => {
                first_error.get_or_insert(error);
                terminal_state = "failed";
                break;
            }
        }
        match runtime.recv_timeout(Duration::from_millis(40)) {
            Ok(packet) => {
                if let Err(error) = recorder.consume(packet) {
                    first_error.get_or_insert(error);
                    terminal_state = "failed";
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                first_error.get_or_insert("native Windows capture queue disconnected".into());
                terminal_state = "failed";
                break;
            }
        }
        if let Err(error) =
            recorder.record_native_drops(runtime.take_drop_counts(), runtime.elapsed_ns())
        {
            first_error.get_or_insert(error);
            terminal_state = "failed";
            break;
        }
        let journal = Arc::clone(&recorder.journal);
        if let Some(input_activity) = recorder.input_activity.as_mut() {
            input_activity.tick_inline(&journal, recorder.session_id, recorder.timeline_offset_ms);
        }
        if let Ok(mut value) = status.lock() {
            value.elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        }
    }
    if stop.load(Ordering::Relaxed) && terminal_state == "stopped" {
        if let Ok(mut value) = status.lock() {
            value.state = "stopping".into();
        }
    }
    let mut drain_error = None;
    let (final_drops, stop_result) = runtime.stop_and_drain(|packet| {
        if let Err(error) = recorder.consume(packet) {
            drain_error.get_or_insert(error);
        }
    });
    let at_ns = recorder.elapsed_ns();
    if let Err(error) = recorder.record_native_drops(final_drops, at_ns) {
        drain_error.get_or_insert(error);
    }
    if let Err(error) = stop_result {
        drain_error.get_or_insert(error.to_string());
    }
    if let Some(error) = drain_error {
        first_error.get_or_insert(error);
        terminal_state = "failed";
    }
    if let Err(error) = recorder.finish_all() {
        first_error.get_or_insert(error);
        terminal_state = "failed";
    }
    recorder.camera_analysis.finish();
    for error in recorder.display_ocr.finish() {
        tracing::warn!(%error, "Windows display OCR event could not be persisted");
    }
    let finalized_segments = recorder.finalized_count();
    drop(recorder.process_risk.take());
    if let Some(mut input_activity) = recorder.input_activity.take() {
        input_activity.finish(&recorder.journal, session_id, recorder.timeline_offset_ms);
    }
    let payload = serde_json::json!({
        "state": terminal_state,
        "finalizedSegments": finalized_segments,
        "error": first_error,
    });
    if let Ok(encoded) = serde_json::to_vec(&payload) {
        if let Err(error) = recorder
            .journal
            .lock()
            .map_err(|_| "local journal lock unavailable".to_owned())
            .and_then(|mut journal| {
                journal
                    .append_event_next(
                        session_id,
                        "capture.stopped",
                        recorder
                            .timeline_ms(started.elapsed().as_nanos().min(u64::MAX as u128) as u64),
                        &encoded,
                    )
                    .map_err(|error| error.to_string())
            })
        {
            first_error.get_or_insert(error);
            terminal_state = "failed";
        }
    }
    set_terminal_status(&status, terminal_state, first_error, started.elapsed());
}

fn bgra_to_face_sample(
    width: u32,
    height: u32,
    row_pitch: u32,
    pixel_format: &str,
    pixels: &[u8],
) -> Result<Vec<u8>, String> {
    proctoring_analysis_runtime::face_presence::bgra_frame_to_bgr_320x320(
        width,
        height,
        row_pitch,
        pixel_format,
        pixels,
    )
}

fn unavailable_face_observation(timestamp_ns: u64, reason: &str) -> FacePresenceObservation {
    FacePresenceAnalyzer::new("camera:primary")
        .expect("static camera source identifier is valid")
        .mark_unavailable(timestamp_ns.max(1), reason)
        .expect("positive one-shot analysis timestamp is valid")
}

fn unavailable_gaze_observation(timestamp_ns: u64, reason: &str) -> GazeObservation {
    GazeAnalyzer::new("camera:primary")
        .expect("static camera source identifier is valid")
        .mark_unavailable(timestamp_ns.max(1), reason)
        .expect("positive one-shot analysis timestamp is valid")
}

fn append_face_presence_event(
    journal: &Arc<Mutex<Journal>>,
    session_id: Uuid,
    capture_offset_ms: i64,
    observation: &FacePresenceObservation,
) -> Result<(), String> {
    let payload = serde_json::to_vec(observation).map_err(|error| error.to_string())?;
    let mut journal = journal
        .lock()
        .map_err(|_| "local journal lock unavailable")?;
    let occurred_at_ms = capture_offset_ms.max(1);
    journal
        .append_event_next(
            session_id,
            "analysis.face_presence",
            occurred_at_ms,
            &payload,
        )
        .map_err(|error| format!("could not persist face presence observation: {error}"))?;
    Ok(())
}

fn append_gaze_event(
    journal: &Arc<Mutex<Journal>>,
    session_id: Uuid,
    capture_offset_ms: i64,
    observation: &GazeObservation,
) -> Result<(), String> {
    let payload = serde_json::to_vec(observation).map_err(|error| error.to_string())?;
    let mut journal = journal
        .lock()
        .map_err(|_| "local journal lock unavailable")?;
    journal
        .append_event_next(
            session_id,
            "analysis.gaze",
            capture_offset_ms.max(1),
            &payload,
        )
        .map_err(|error| format!("could not persist gaze observation: {error}"))?;
    Ok(())
}

fn set_terminal_status(
    status: &Arc<Mutex<WindowsRecordingStatus>>,
    state: &str,
    error: Option<String>,
    elapsed: Duration,
) {
    if let Ok(mut value) = status.lock() {
        value.state = state.to_owned();
        value.last_error = error;
        value.elapsed_ms = elapsed.as_millis().min(u64::MAX as u128) as u64;
    }
}

fn recover_staged_segments(
    session_id: Uuid,
    admitted: AdmittedRecordingWindow,
    root: &Path,
    journal: &Arc<Mutex<Journal>>,
) -> Result<RecoveryOutcome, String> {
    let mut outcome = RecoveryOutcome::default();
    let existing = {
        let mut journal = journal
            .lock()
            .map_err(|_| "local journal lock unavailable")?;
        let segments = journal
            .session_segments(session_id)
            .map_err(|error| error.to_string())?;
        outcome.finalized_segments = segments.len().min(u64::MAX as usize) as u64;
        for segment in &segments {
            let next = segment.registration.segment_index.saturating_add(1);
            outcome
                .next_indices
                .entry(segment.registration.source_id.clone())
                .and_modify(|index| *index = (*index).max(next))
                .or_insert(next);
            journal
                .record_coverage(
                    session_id,
                    &proctoring_contracts::CoverageRange {
                        source_id: segment.registration.source_id.clone(),
                        started_at_ms: segment.registration.started_at_ms,
                        ended_at_ms: segment.registration.ended_at_ms,
                        state: CoverageState::Captured,
                    },
                )
                .map_err(|error| error.to_string())?;
        }
        outcome.timeline_offset_ms = latest_timeline_ms(&journal, session_id)?;
        segments
    };

    let mut finalized_media = HashMap::<Uuid, PathBuf>::new();
    let mut pending_media = HashMap::<Uuid, PathBuf>::new();
    let mut finalized_sidecars = HashMap::<Uuid, PathBuf>::new();
    let mut pending_sidecars = HashMap::<Uuid, PathBuf>::new();
    let mut unknown = Vec::new();
    for entry in fs::read_dir(root)
        .map_err(|error| format!("could not inspect Windows evidence staging: {error}"))?
    {
        let entry = entry.map_err(|error| error.to_string())?;
        let path = entry.path();
        let kind = entry.file_type().map_err(|error| error.to_string())?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if kind.is_symlink() || kind.is_dir() || !kind.is_file() {
            unknown.push((name, path));
            continue;
        }
        if name.starts_with(".recovery-") && name.ends_with(".json") {
            continue;
        }
        if let Some(id) = uuid_between(&name, ".", ".pending.mp4") {
            pending_media.insert(id, path);
        } else if let Some(id) = uuid_between(&name, ".", ".pending.json") {
            pending_sidecars.insert(id, path);
        } else if name.ends_with(".mp4") {
            let id = name.trim_end_matches(".mp4");
            match Uuid::parse_str(id) {
                Ok(id) => {
                    finalized_media.insert(id, path);
                }
                Err(_) => unknown.push((name, path)),
            }
        } else if name.ends_with(".json") {
            let id = name.trim_end_matches(".json");
            match Uuid::parse_str(id) {
                Ok(id) => {
                    finalized_sidecars.insert(id, path);
                }
                Err(_) => unknown.push((name, path)),
            }
        } else {
            unknown.push((name, path));
        }
    }

    let finalized_ids = finalized_sidecars.keys().copied().collect::<Vec<_>>();
    let finalized_sidecar_ids = finalized_sidecars
        .keys()
        .copied()
        .collect::<std::collections::HashSet<_>>();
    let pending_sidecar_ids = pending_sidecars
        .keys()
        .copied()
        .collect::<std::collections::HashSet<_>>();
    for object_id in finalized_ids {
        let sidecar_path = finalized_sidecars
            .remove(&object_id)
            .expect("key collected");
        let pending_sidecar_path = pending_sidecars.remove(&object_id);
        let metadata = match read_staged_metadata(&sidecar_path) {
            Ok(metadata) => metadata,
            Err(error) => {
                let end = outcome.timeline_offset_ms.max(2);
                persist_disposition(
                    session_id,
                    root,
                    journal,
                    &mut outcome,
                    &format!("{object_id}"),
                    "corrupt",
                    "source:windows:staging-corrupt",
                    1,
                    end,
                    sidecar_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("sidecar"),
                    &format!("finalized sidecar is corrupt: {error}"),
                )?;
                continue;
            }
        };
        let metadata_error = validate_staged_metadata(&metadata, session_id, admitted, object_id);
        if let Some(error) = metadata_error {
            persist_metadata_disposition(
                session_id,
                root,
                journal,
                &mut outcome,
                &metadata,
                "corrupt",
                &sidecar_path,
                &error,
            )?;
            continue;
        }
        let final_file = finalized_media.remove(&object_id);
        let pending_file = pending_media.remove(&object_id);
        if final_file.is_some() && pending_file.is_some() {
            persist_metadata_disposition(
                session_id,
                root,
                journal,
                &mut outcome,
                &metadata,
                "corrupt",
                &sidecar_path,
                "both final and pending media files exist",
            )?;
            continue;
        }
        let media_path = match final_file.or(pending_file) {
            Some(path) => Some(path),
            None => None,
        };
        if let Some(media_path) = media_path.as_ref() {
            let media_name = media_path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default();
            if media_name != metadata.media_file_name {
                if media_name != format!(".{object_id}.pending.mp4") {
                    persist_metadata_disposition(
                        session_id,
                        root,
                        journal,
                        &mut outcome,
                        &metadata,
                        "corrupt",
                        &sidecar_path,
                        "media filename does not match finalized sidecar",
                    )?;
                    continue;
                }
            }
            match validate_and_hash_mp4(media_path) {
                Ok((size, sha))
                    if Some(size) == metadata.size_bytes
                        && Some(sha.as_str()) == metadata.sha256.as_deref() => {}
                Ok(_) => {
                    persist_metadata_disposition(
                        session_id,
                        root,
                        journal,
                        &mut outcome,
                        &metadata,
                        "corrupt",
                        &sidecar_path,
                        "media size or checksum does not match finalized sidecar",
                    )?;
                    continue;
                }
                Err(error) => {
                    persist_metadata_disposition(
                        session_id,
                        root,
                        journal,
                        &mut outcome,
                        &metadata,
                        "corrupt",
                        &sidecar_path,
                        &error,
                    )?;
                    continue;
                }
            }
        }
        let existing_segment = existing
            .iter()
            .find(|segment| segment.registration.object_id == object_id);
        if let Some(media_path) = media_path.as_ref() {
            let final_path = root.join(&metadata.media_file_name);
            if media_path != &final_path {
                if final_path.exists() {
                    persist_metadata_disposition(
                        session_id,
                        root,
                        journal,
                        &mut outcome,
                        &metadata,
                        "corrupt",
                        &sidecar_path,
                        "final media destination already exists",
                    )?;
                    continue;
                }
                fs::rename(media_path, &final_path)
                    .map_err(|error| format!("could not complete Windows media rename: {error}"))?;
                sync_directory(root)?;
            }
        }
        if let Some(segment) = existing_segment {
            if !registration_matches(&segment.registration, &metadata)
                || Some(segment.registration.size_bytes) != metadata.size_bytes
                || Some(segment.registration.sha256.as_str()) != metadata.sha256.as_deref()
            {
                persist_metadata_disposition(
                    session_id,
                    root,
                    journal,
                    &mut outcome,
                    &metadata,
                    "corrupt",
                    &sidecar_path,
                    "existing journal registration does not match staged sidecar",
                )?;
                continue;
            }
            ensure_recovered_event(session_id, &metadata, &segment.registration.sha256, journal)?;
        } else if media_path.is_some() {
            let final_path = root.join(&metadata.media_file_name);
            match finalize_media_segment_with_object(
                journal,
                admitted,
                object_id,
                &metadata.source_id,
                metadata.segment_index,
                metadata.started_at_ms,
                metadata.ended_at_ms.expect("validated ended timestamp"),
                &metadata.content_type,
                &final_path,
            ) {
                Ok(_) => outcome.finalized_segments = outcome.finalized_segments.saturating_add(1),
                Err(error) => {
                    persist_metadata_disposition(
                        session_id,
                        root,
                        journal,
                        &mut outcome,
                        &metadata,
                        "partial",
                        &sidecar_path,
                        &format!(
                            "finalized media remains staged because journal recovery failed: {error}"
                        ),
                    )?;
                    continue;
                }
            }
        } else {
            persist_metadata_disposition(
                session_id,
                root,
                journal,
                &mut outcome,
                &metadata,
                "orphan",
                &sidecar_path,
                "finalized media and matching journal registration are both missing",
            )?;
            continue;
        }
        if let Some(pending_path) = pending_sidecar_path {
            reconcile_pending_sidecar(
                session_id,
                root,
                journal,
                &mut outcome,
                object_id,
                &metadata,
                &pending_path,
            )?;
        }
        if let Some(next) = metadata.segment_index.checked_add(1) {
            outcome
                .next_indices
                .entry(metadata.source_id.clone())
                .and_modify(|value| *value = (*value).max(next))
                .or_insert(next);
        }
        let mut journal = journal
            .lock()
            .map_err(|_| "local journal lock unavailable")?;
        outcome.timeline_offset_ms = outcome
            .timeline_offset_ms
            .max(latest_timeline_ms(&journal, session_id)?);
    }

    for (object_id, sidecar_path) in pending_sidecars {
        if finalized_sidecars.contains_key(&object_id) {
            continue;
        }
        match read_staged_metadata(&sidecar_path) {
            Ok(metadata)
                if validate_staged_metadata(&metadata, session_id, admitted, object_id)
                    .is_none()
                    && metadata.state == "pending" =>
            {
                persist_metadata_disposition(
                    session_id,
                    root,
                    journal,
                    &mut outcome,
                    &metadata,
                    "partial",
                    &sidecar_path,
                    "encoder staging was interrupted before a finalized media sidecar was written; media was preserved",
                )?;
            }
            Ok(metadata) => persist_metadata_disposition(
                session_id,
                root,
                journal,
                &mut outcome,
                &metadata,
                "corrupt",
                &sidecar_path,
                "pending sidecar has invalid session binding or state",
            )?,
            Err(error) => {
                let end = outcome.timeline_offset_ms.max(2);
                persist_disposition(
                    session_id,
                    root,
                    journal,
                    &mut outcome,
                    &object_id.to_string(),
                    "corrupt",
                    "source:windows:staging-corrupt",
                    1,
                    end,
                    sidecar_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("sidecar"),
                    &format!("pending sidecar is corrupt: {error}"),
                )?
            }
        }
    }

    for (object_id, path) in pending_media.into_iter().chain(finalized_media) {
        if finalized_sidecar_ids.contains(&object_id) || pending_sidecar_ids.contains(&object_id) {
            continue;
        }
        let end = outcome.timeline_offset_ms.max(2);
        persist_disposition(
            session_id,
            root,
            journal,
            &mut outcome,
            &object_id.to_string(),
            "orphan",
            "source:windows:staging-orphan",
            1,
            end,
            path.file_name().and_then(|n| n.to_str()).unwrap_or("media"),
            "media file has no matching finalized or pending sidecar; file was preserved",
        )?;
    }
    for (name, path) in unknown {
        let key = stable_artifact_key(&name);
        let end = outcome.timeline_offset_ms.max(2);
        persist_disposition(
            session_id,
            root,
            journal,
            &mut outcome,
            &key,
            "orphan",
            "source:windows:staging-orphan",
            1,
            end,
            &name,
            &format!(
                "unrecognized Windows staging object was preserved: {}",
                path.display()
            ),
        )?;
    }

    let journal = journal
        .lock()
        .map_err(|_| "local journal lock unavailable")?;
    outcome.timeline_offset_ms = outcome
        .timeline_offset_ms
        .max(latest_timeline_ms(&journal, session_id)?);
    outcome.coverage_records = journal
        .coverage_ranges(session_id)
        .map_err(|error| error.to_string())?
        .len() as u64;
    Ok(outcome)
}

fn uuid_between(name: &str, prefix: &str, suffix: &str) -> Option<Uuid> {
    let id = name.strip_prefix(prefix)?.strip_suffix(suffix)?;
    Uuid::parse_str(id).ok()
}

fn validate_staged_metadata(
    metadata: &StagedSegmentMetadata,
    session_id: Uuid,
    admitted: AdmittedRecordingWindow,
    object_id: Uuid,
) -> Option<String> {
    if metadata.schema_version != 1
        || metadata.session_id != session_id
        || metadata.object_id != object_id
        || metadata.source_id.is_empty()
        || metadata.source_id.len() > 128
        || metadata.segment_index > i64::MAX as u64
        || metadata.started_at_ms <= 0
        || metadata.recording_deadline_unix_ms != admitted.recording_deadline_unix_ms
        || !matches!(metadata.content_type.as_str(), "video/mp4" | "audio/mp4")
        || metadata.media_file_name != format!("{object_id}.mp4")
    {
        return Some("staged sidecar binding or metadata is invalid".into());
    }
    if metadata.state == "finalized" {
        let Some(ended) = metadata.ended_at_ms else {
            return Some("finalized sidecar has no end timestamp".into());
        };
        if ended <= metadata.started_at_ms
            || ended.saturating_sub(metadata.started_at_ms) > 30_000
            || admitted.started_at_unix_ms.saturating_add(ended)
                > admitted.recording_deadline_unix_ms
            || metadata.size_bytes.is_none()
            || metadata.sha256.as_deref().is_none_or(|sha| sha.len() != 64)
        {
            return Some("finalized sidecar has invalid media bounds or digest".into());
        }
    } else if metadata.state == "pending" {
        if metadata.ended_at_ms.is_some()
            || metadata.size_bytes.is_some()
            || metadata.sha256.is_some()
        {
            return Some("pending sidecar unexpectedly claims finalized media".into());
        }
    } else {
        return Some("staged sidecar state is unknown".into());
    }
    None
}

fn pending_metadata_matches_finalized(
    pending: &StagedSegmentMetadata,
    finalized: &StagedSegmentMetadata,
) -> bool {
    pending.schema_version == 1
        && pending.state == "pending"
        && pending.session_id == finalized.session_id
        && pending.object_id == finalized.object_id
        && pending.source_id == finalized.source_id
        && pending.segment_index == finalized.segment_index
        && pending.started_at_ms == finalized.started_at_ms
        && pending.ended_at_ms.is_none()
        && pending.content_type == finalized.content_type
        && pending.recording_deadline_unix_ms == finalized.recording_deadline_unix_ms
        && pending.size_bytes.is_none()
        && pending.sha256.is_none()
        && pending.media_file_name == finalized.media_file_name
}

fn reconcile_pending_sidecar(
    session_id: Uuid,
    root: &Path,
    journal: &Arc<Mutex<Journal>>,
    outcome: &mut RecoveryOutcome,
    object_id: Uuid,
    finalized: &StagedSegmentMetadata,
    pending_path: &Path,
) -> Result<(), String> {
    let pending = match read_staged_metadata(pending_path) {
        Ok(pending) => pending,
        Err(error) => {
            let end = outcome
                .timeline_offset_ms
                .max(finalized.ended_at_ms.unwrap_or(2));
            return persist_disposition(
                session_id,
                root,
                journal,
                outcome,
                &format!("{object_id}:pending-sidecar"),
                "corrupt",
                &finalized.source_id,
                finalized.started_at_ms,
                end,
                pending_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("pending-sidecar"),
                &format!("stale pending sidecar is corrupt: {error}"),
            );
        }
    };
    if !pending_metadata_matches_finalized(&pending, finalized) {
        return persist_metadata_disposition(
            session_id,
            root,
            journal,
            outcome,
            &pending,
            "corrupt",
            pending_path,
            "pending sidecar does not match its finalized segment; file was preserved",
        );
    }
    remove_file_if_exists(pending_path, "Windows pending sidecar")?;
    Ok(())
}

fn read_staged_metadata(path: &Path) -> Result<StagedSegmentMetadata, String> {
    let bytes = read_bounded_metadata(path)?;
    serde_json::from_slice(&bytes)
        .map_err(|error| format!("could not parse staged sidecar: {error}"))
}

pub(crate) fn cleanup_confirmed_staging(
    session_id: Uuid,
    evidence_root: &Path,
    journal: &Arc<Mutex<Journal>>,
) -> Result<usize, String> {
    let session_root = evidence_root.join(session_id.to_string());
    if !session_root.exists() {
        return Ok(0);
    }
    let (confirmed, segments, receipts) = {
        let mut journal = journal
            .lock()
            .map_err(|_| "local journal lock unavailable")?;
        let confirmed = journal
            .confirmed_manifest_object_ids(session_id)
            .map_err(|error| error.to_string())?
            .into_iter()
            .collect::<std::collections::HashSet<_>>();
        let segments = journal
            .session_segments(session_id)
            .map_err(|error| error.to_string())?;
        let mut receipts = HashMap::new();
        for object_id in &confirmed {
            if let Ok(receipt) = journal.segment_receipt(*object_id) {
                receipts.insert(*object_id, receipt);
            }
        }
        (confirmed, segments, receipts)
    };
    let mut removed = 0;
    for object_id in confirmed {
        let Some(registration) = segments
            .iter()
            .find(|segment| segment.registration.object_id == object_id)
            .map(|segment| &segment.registration)
        else {
            continue;
        };
        let Some(receipt) = receipts.get(&object_id) else {
            continue;
        };
        if !matches!(receipt.state.as_str(), "confirmed" | "deleted") {
            continue;
        }
        let Some(receipt_json) = receipt.receipt_json.as_deref() else {
            continue;
        };
        let Ok(receipt) = serde_json::from_str::<EvidenceReceipt>(receipt_json) else {
            continue;
        };
        if receipt.object_id != object_id
            || !matches!(&receipt.state, EvidenceState::Verified)
            || receipt.size_bytes != registration.size_bytes
            || receipt.sha256 != registration.sha256
        {
            continue;
        }
        let media = session_root.join(format!("{object_id}.mp4"));
        if media.exists() {
            match validate_and_hash_mp4(&media) {
                Ok((size, sha))
                    if size == registration.size_bytes && sha == registration.sha256 => {}
                _ => continue,
            }
            if remove_file_if_exists(&media, "confirmed Windows staging media")? {
                removed += 1;
            }
        }
        let sidecar = session_root.join(format!("{object_id}.json"));
        if let Ok(metadata) = read_staged_metadata(&sidecar) {
            let matches_registration = metadata.schema_version == 1
                && metadata.session_id == session_id
                && metadata.object_id == object_id
                && metadata.state == "finalized"
                && metadata.media_file_name == format!("{object_id}.mp4")
                && metadata.source_id == registration.source_id
                && metadata.segment_index == registration.segment_index
                && metadata.started_at_ms == registration.started_at_ms
                && metadata.ended_at_ms == Some(registration.ended_at_ms)
                && metadata.content_type == registration.content_type
                && metadata.size_bytes == Some(registration.size_bytes)
                && metadata.sha256.as_deref() == Some(registration.sha256.as_str());
            if matches_registration
                && remove_file_if_exists(&sidecar, "confirmed Windows staging sidecar")?
            {
                removed += 1;
            }
        }
        let pending_sidecar = session_root.join(format!(".{object_id}.pending.json"));
        if let Ok(pending) = read_staged_metadata(&pending_sidecar) {
            let matches_registration = pending.schema_version == 1
                && pending.session_id == session_id
                && pending.object_id == object_id
                && pending.state == "pending"
                && pending.source_id == registration.source_id
                && pending.segment_index == registration.segment_index
                && pending.started_at_ms == registration.started_at_ms
                && pending.ended_at_ms.is_none()
                && pending.content_type == registration.content_type
                && pending.size_bytes.is_none()
                && pending.sha256.is_none()
                && pending.media_file_name == format!("{object_id}.mp4");
            if matches_registration
                && remove_file_if_exists(&pending_sidecar, "confirmed Windows pending sidecar")?
            {
                removed += 1;
            }
        }
    }
    if removed > 0 {
        sync_directory(&session_root)?;
    }
    Ok(removed)
}

fn read_bounded_metadata(path: &Path) -> Result<Vec<u8>, String> {
    let file =
        File::open(path).map_err(|error| format!("could not read recovery metadata: {error}"))?;
    let mut bytes = Vec::with_capacity(MAX_STAGING_METADATA_BYTES as usize + 1);
    file.take(MAX_STAGING_METADATA_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("could not read recovery metadata: {error}"))?;
    if bytes.len() as u64 > MAX_STAGING_METADATA_BYTES {
        return Err("recovery metadata exceeds the 64-KiB bound".into());
    }
    Ok(bytes)
}

fn remove_file_if_exists(path: &Path, label: &str) -> Result<bool, String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("could not remove {label}: {error}")),
    }
}

fn validate_and_hash_mp4(path: &Path) -> Result<(u64, String), String> {
    let mut file =
        File::open(path).map_err(|error| format!("could not open staged media: {error}"))?;
    let size = file.metadata().map_err(|error| error.to_string())?.len();
    if !(16..=5 * 1024 * 1024 * 1024).contains(&size) {
        return Err("staged media length is outside supported bounds".into());
    }
    let mut header = [0_u8; 12];
    file.read_exact(&mut header)
        .map_err(|error| format!("staged media header is incomplete: {error}"))?;
    let box_size = u32::from_be_bytes(header[..4].try_into().expect("fixed width")) as u64;
    if &header[4..8] != b"ftyp" || box_size < 16 || box_size > size {
        return Err("staged media is not a structurally valid MP4".into());
    }
    file.rewind().map_err(|error| error.to_string())?;
    let mut hash = Sha256::new();
    let mut buffer = [0_u8; 128 * 1024];
    let mut limited = Read::by_ref(&mut file).take(size);
    let mut total = 0_u64;
    loop {
        let count = limited
            .read(&mut buffer)
            .map_err(|error| error.to_string())?;
        if count == 0 {
            break;
        }
        total = total.saturating_add(count as u64);
        hash.update(&buffer[..count]);
    }
    drop(limited);
    if total != size {
        return Err("staged media changed length while it was being hashed".into());
    }
    // Catch growth that happened after the initial length snapshot. Read from
    // the same open handle so a path replacement cannot disguise the file we
    // just hashed, then check the handle's length again before authorizing any
    // recovery cleanup based on this digest.
    let current_size = file.metadata().map_err(|error| error.to_string())?.len();
    if current_size != size {
        return Err("staged media changed length while it was being hashed".into());
    }
    file.seek(SeekFrom::Start(size))
        .map_err(|error| error.to_string())?;
    let mut extra = [0_u8; 1];
    if file.read(&mut extra).map_err(|error| error.to_string())? != 0 {
        return Err("staged media grew while it was being hashed".into());
    }
    if file.metadata().map_err(|error| error.to_string())?.len() != size {
        return Err("staged media changed length while it was being hashed".into());
    }
    Ok((size, hex::encode(hash.finalize())))
}

fn registration_matches(
    registration: &proctoring_contracts::EvidenceRegistration,
    metadata: &StagedSegmentMetadata,
) -> bool {
    registration.object_id == metadata.object_id
        && registration.source_id == metadata.source_id
        && registration.segment_index == metadata.segment_index
        && registration.started_at_ms == metadata.started_at_ms
        && Some(registration.ended_at_ms) == metadata.ended_at_ms
        && registration.content_type == metadata.content_type
}

fn ensure_recovered_event(
    session_id: Uuid,
    metadata: &StagedSegmentMetadata,
    sha256: &str,
    journal: &Arc<Mutex<Journal>>,
) -> Result<(), String> {
    let end = metadata
        .ended_at_ms
        .ok_or("finalized sidecar has no end timestamp")?;
    let payload = serde_json::to_vec(&serde_json::json!({
        "objectId": metadata.object_id,
        "sourceId": metadata.source_id,
        "segmentIndex": metadata.segment_index,
        "startedAtMs": metadata.started_at_ms,
        "endedAtMs": end,
        "sha256": sha256,
        "storageState": "local_finalized",
        "mediaValidationState": "pending"
    }))
    .map_err(|error| error.to_string())?;
    let mut journal = journal
        .lock()
        .map_err(|_| "local journal lock unavailable")?;
    journal
        .record_coverage(
            session_id,
            &proctoring_contracts::CoverageRange {
                source_id: metadata.source_id.clone(),
                started_at_ms: metadata.started_at_ms,
                ended_at_ms: end,
                state: CoverageState::Captured,
            },
        )
        .map_err(|error| error.to_string())?;
    if !journal
        .event_exists_exact(session_id, "evidence.segment_finalized", end, &payload)
        .map_err(|error| error.to_string())?
    {
        journal
            .append_event_next(session_id, "evidence.segment_finalized", end, &payload)
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn persist_metadata_disposition(
    session_id: Uuid,
    root: &Path,
    journal: &Arc<Mutex<Journal>>,
    outcome: &mut RecoveryOutcome,
    metadata: &StagedSegmentMetadata,
    classification: &str,
    artifact: &Path,
    reason: &str,
) -> Result<(), String> {
    let start = metadata.started_at_ms.max(1);
    let end = metadata
        .ended_at_ms
        .unwrap_or_else(|| start.saturating_add(1))
        .max(start.saturating_add(1));
    persist_disposition(
        session_id,
        root,
        journal,
        outcome,
        &metadata.object_id.to_string(),
        classification,
        &metadata.source_id,
        start,
        end,
        artifact
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("staged-artifact"),
        reason,
    )
}

fn persist_disposition(
    session_id: Uuid,
    root: &Path,
    journal: &Arc<Mutex<Journal>>,
    outcome: &mut RecoveryOutcome,
    object_key: &str,
    classification: &str,
    source_id: &str,
    started_at_ms: i64,
    ended_at_ms: i64,
    artifact_name: &str,
    reason: &str,
) -> Result<(), String> {
    let digest = stable_artifact_key(object_key);
    let receipt_path = root.join(format!(".recovery-{digest}.json"));
    let disposition = if receipt_path.exists() {
        let bytes = read_bounded_metadata(&receipt_path)?;
        serde_json::from_slice::<RecoveryDisposition>(&bytes)
            .map_err(|error| format!("recovery receipt is corrupt: {error}"))?
    } else {
        let disposition = RecoveryDisposition {
            schema_version: 1,
            object_key: object_key.to_owned(),
            classification: classification.to_owned(),
            source_id: source_id.to_owned(),
            started_at_ms: started_at_ms.max(1),
            ended_at_ms: ended_at_ms.max(started_at_ms.saturating_add(1)),
            artifact_name: artifact_name.to_owned(),
            reason: reason.to_owned(),
        };
        write_json_atomic_new(&receipt_path, &disposition)?;
        disposition
    };
    let state = match disposition.classification.as_str() {
        "partial" => CoverageState::Gap,
        _ => CoverageState::Unavailable,
    };
    let event_payload = serde_json::to_vec(&serde_json::json!({
        "sourceId": disposition.source_id,
        "startedAtMs": disposition.started_at_ms,
        "endedAtMs": disposition.ended_at_ms,
        "coverageState": if disposition.classification == "partial" { "gap" } else { "unavailable" },
        "reason": disposition.reason,
        "recovery": { "classification": disposition.classification, "artifact": disposition.artifact_name }
    })).map_err(|error| error.to_string())?;
    let mut journal = journal
        .lock()
        .map_err(|_| "local journal lock unavailable")?;
    journal
        .record_coverage(
            session_id,
            &proctoring_contracts::CoverageRange {
                source_id: disposition.source_id.clone(),
                started_at_ms: disposition.started_at_ms,
                ended_at_ms: disposition.ended_at_ms,
                state,
            },
        )
        .map_err(|error| error.to_string())?;
    if !journal
        .event_exists_exact(
            session_id,
            "capture.source_state",
            disposition.ended_at_ms,
            &event_payload,
        )
        .map_err(|error| error.to_string())?
    {
        journal
            .append_event_next(
                session_id,
                "capture.source_state",
                disposition.ended_at_ms,
                &event_payload,
            )
            .map_err(|error| error.to_string())?;
    }
    outcome.coverage_records = outcome.coverage_records.saturating_add(1);
    outcome.timeline_offset_ms = outcome.timeline_offset_ms.max(disposition.ended_at_ms);
    Ok(())
}

fn stable_artifact_key(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

fn latest_timeline_ms(journal: &Journal, session_id: Uuid) -> Result<i64, String> {
    let event = journal
        .latest_event_time_ms(session_id)
        .map_err(|error| error.to_string())?;
    let coverage = journal
        .coverage_ranges(session_id)
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|range| range.ended_at_ms)
        .max()
        .unwrap_or_default();
    Ok(event.max(coverage))
}

fn write_json_atomic_new(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or("staged sidecar has no parent directory")?;
    let temp = parent.join(format!(".{}.tmp", Uuid::new_v4()));
    let bytes = serde_json::to_vec(value).map_err(|error| error.to_string())?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|error| format!("could not create staged sidecar temp: {error}"))?;
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|error| format!("could not persist staged sidecar: {error}"))?;
    drop(file);
    fs::rename(&temp, path)
        .map_err(|error| format!("could not atomically publish staged sidecar: {error}"))?;
    sync_directory(parent)
}

fn sync_directory(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|error| format!("could not sync evidence directory: {error}"))?;
    #[cfg(windows)]
    let _ = path;
    Ok(())
}

impl Recorder {
    fn maybe_sample_camera_analysis(
        &mut self,
        timestamp_ns: u64,
        width: u32,
        height: u32,
        row_pitch: u32,
        pixel_format: &str,
        pixels: &[u8],
    ) -> Result<(), String> {
        if timestamp_ns < self.next_camera_sample_ns {
            return Ok(());
        }
        let interval = self
            .gaze_calibration
            .lock()
            .ok()
            .filter(|state| state.status == "calibrating")
            .map_or(CAMERA_SAMPLE_INTERVAL_NS, |_| {
                CALIBRATION_SAMPLE_INTERVAL_NS
            });
        self.next_camera_sample_ns = timestamp_ns.saturating_add(interval);
        let capture_offset_ms = self.timeline_ms(timestamp_ns);
        let observation_timestamp_ns = self.timeline_ns(timestamp_ns);
        let bgr = match bgra_to_face_sample(width, height, row_pitch, pixel_format, pixels) {
            Ok(bgr) => bgr,
            Err(reason) => {
                let unavailable = unavailable_face_observation(
                    observation_timestamp_ns,
                    &format!("camera frame unavailable for face analysis: {reason}"),
                );
                append_face_presence_event(
                    &self.journal,
                    self.session_id,
                    capture_offset_ms,
                    &unavailable,
                )?;
                return append_gaze_event(
                    &self.journal,
                    self.session_id,
                    capture_offset_ms,
                    &unavailable_gaze_observation(
                        observation_timestamp_ns,
                        &format!("camera frame unavailable for gaze analysis: {reason}"),
                    ),
                );
            }
        };
        let sample = CameraSampleTask {
            timestamp_ns: observation_timestamp_ns,
            capture_offset_ms,
            bgr,
        };
        if !self.camera_analysis.is_running() {
            let unavailable = unavailable_face_observation(
                sample.timestamp_ns,
                "face analysis worker could not be started",
            );
            append_face_presence_event(
                &self.journal,
                self.session_id,
                sample.capture_offset_ms,
                &unavailable,
            )?;
            append_gaze_event(
                &self.journal,
                self.session_id,
                sample.capture_offset_ms,
                &unavailable_gaze_observation(
                    sample.timestamp_ns,
                    "camera analysis worker could not be started",
                ),
            )?;
        } else if let Err(sample) = self.camera_analysis.submit(sample) {
            let unavailable = unavailable_face_observation(
                sample.timestamp_ns,
                "face analysis helper is busy or unavailable; sample was not queued",
            );
            append_face_presence_event(
                &self.journal,
                self.session_id,
                sample.capture_offset_ms,
                &unavailable,
            )?;
            append_gaze_event(
                &self.journal,
                self.session_id,
                sample.capture_offset_ms,
                &unavailable_gaze_observation(
                    sample.timestamp_ns,
                    "camera analysis queue is full or unavailable; gaze sample was not queued",
                ),
            )?;
        }
        Ok(())
    }

    fn consume(&mut self, packet: CapturePacket) -> Result<(), String> {
        match packet {
            CapturePacket::SourceStarted {
                source_id,
                timestamp_ns,
            } => {
                let source = self.canonical_source(&source_id);
                let payload = serde_json::to_vec(&serde_json::json!({
                    "sourceId": source,
                    "startedAtMs": self.timeline_ms(timestamp_ns),
                }))
                .map_err(|error| error.to_string())?;
                self.journal
                    .lock()
                    .map_err(|_| "local journal lock unavailable")?
                    .append_event_next(
                        self.session_id,
                        "capture.source_started",
                        self.timeline_ms(timestamp_ns),
                        &payload,
                    )
                    .map_err(|error| error.to_string())?;
            }
            CapturePacket::DisplayFrame {
                source_id,
                timestamp_ns,
                width,
                height,
                row_pitch,
                pixel_format,
                pixels,
                dropped_before,
            } => {
                let source = self.canonical_source(&source_id);
                self.display_ocr.submit(
                    &source,
                    self.timeline_ns(timestamp_ns),
                    width,
                    height,
                    row_pitch,
                    &pixel_format,
                    &pixels,
                );
                self.push_video(
                    source,
                    timestamp_ns,
                    width,
                    height,
                    row_pitch,
                    pixel_format.as_str(),
                    pixels,
                    dropped_before,
                )?;
                if let Ok(mut status) = self.status.lock() {
                    status.display_frames = status.display_frames.saturating_add(1);
                }
            }
            CapturePacket::CameraFrame {
                source_id,
                timestamp_ns,
                width,
                height,
                row_pitch,
                pixel_format,
                pixels,
                dropped_before,
            } => {
                self.maybe_sample_camera_analysis(
                    timestamp_ns,
                    width,
                    height,
                    row_pitch,
                    pixel_format,
                    &pixels,
                )?;
                let source = self.canonical_source(&source_id);
                self.push_video(
                    source,
                    timestamp_ns,
                    width,
                    height,
                    row_pitch,
                    pixel_format,
                    pixels,
                    dropped_before,
                )?;
                if let Ok(mut status) = self.status.lock() {
                    status.camera_frames = status.camera_frames.saturating_add(1);
                }
            }
            CapturePacket::AudioChunk {
                source_id,
                timestamp_ns,
                sample_rate,
                channels,
                bits_per_sample,
                sample_type,
                block_align,
                samples,
                dropped_before,
            } => {
                self.push_audio(
                    source_id,
                    timestamp_ns,
                    sample_rate,
                    channels,
                    bits_per_sample,
                    sample_type,
                    block_align,
                    samples,
                    dropped_before,
                )?;
                if let Ok(mut status) = self.status.lock() {
                    status.audio_chunks = status.audio_chunks.saturating_add(1);
                }
            }
            CapturePacket::SourceUnavailable {
                source_id,
                timestamp_ns,
                reason,
            }
            | CapturePacket::PermissionDenied {
                source_id,
                timestamp_ns,
                reason,
            } => {
                let source = self.canonical_source(&source_id);
                let at = self.timeline_ms(timestamp_ns);
                record_source_state(
                    &self.journal,
                    self.session_id,
                    &source,
                    at,
                    at.saturating_add(1),
                    CoverageState::Unavailable,
                    &reason,
                )
                .map_err(|error| error.to_string())?;
                if let Ok(mut status) = self.status.lock() {
                    status.coverage_records = status.coverage_records.saturating_add(1);
                    status.last_error = Some(reason);
                    status.unavailable_sources = status.unavailable_sources.saturating_add(1);
                }
            }
        }
        Ok(())
    }

    fn canonical_source(&self, source: &str) -> String {
        if let Some(display) = self.display_ids.get(source) {
            return display.clone();
        }
        match source {
            "windows.camera.selected" => "camera:primary".into(),
            "windows.wasapi.microphone.default-capture" => "audio:microphone:default".into(),
            "windows.wasapi.system-loopback.default-render" => "audio:system:default-render".into(),
            _ => "source:unknown".into(),
        }
    }

    fn push_video(
        &mut self,
        source: String,
        timestamp_ns: u64,
        width: u32,
        height: u32,
        row_pitch: u32,
        pixel_format: &str,
        pixels: Vec<u8>,
        dropped_before: u64,
    ) -> Result<(), String> {
        if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
            return self.unavailable(
                &source,
                timestamp_ns,
                "Windows frame dimensions are outside bounds",
            );
        }
        let row_bytes = width.checked_mul(4).ok_or("Windows row size overflow")? as usize;
        let stride = row_pitch as usize;
        let expected = stride
            .checked_mul(height as usize)
            .ok_or("Windows frame size overflow")?;
        if stride < row_bytes || expected > MAX_FRAME_BYTES || pixels.len() < expected {
            return self.unavailable(
                &source,
                timestamp_ns,
                "Windows frame payload or row pitch is invalid",
            );
        }
        let prior = self.last_timestamps.get(&source).copied();
        if let Some(prior) = prior {
            if timestamp_ns <= prior {
                return self.unavailable(
                    &source,
                    timestamp_ns,
                    "Windows frame timestamp is not increasing",
                );
            }
            if dropped_before > 0 || timestamp_ns.saturating_sub(prior) > 3_000_000_000 {
                self.close_source(&source)?;
                self.gap(
                    &source,
                    prior,
                    timestamp_ns,
                    if dropped_before > 0 {
                        "bounded Windows capture queue dropped frames"
                    } else {
                        "Windows frame timestamp gap exceeded three seconds"
                    },
                )?;
            }
        } else if dropped_before > 0 {
            self.gap(
                &source,
                timestamp_ns.saturating_sub(dropped_before.saturating_mul(33_333_333)),
                timestamp_ns,
                "bounded Windows capture queue dropped frames before first encoded frame",
            )?;
        }
        let dimensions = (width + width % 2, height + height % 2);
        let writer_changed = self
            .writers
            .get(&source)
            .is_some_and(|writer| writer.video_dimensions != Some(dimensions));
        let frame_duration_ns = 33_333_333;
        let segment_due = self.writers.get(&source).is_some_and(|writer| {
            timestamp_ns
                .saturating_add(frame_duration_ns)
                .saturating_sub(writer.started_ns)
                > SEGMENT_NS
        });
        if writer_changed || segment_due {
            self.close_source(&source)?;
        }
        if !self.writers.contains_key(&source) {
            self.open_video(&source, dimensions.0, dimensions.1, timestamp_ns)?;
        }
        let packed =
            pack_bgra_bottom_up(width, height, row_pitch, pixel_format, &pixels, dimensions)?;
        let timestamp_ticks = (timestamp_ns / 100).min(i64::MAX as u64) as i64;
        let frame_end_ns = self.timeline_end(timestamp_ns, 33_333_333);
        let writer = self
            .writers
            .get_mut(&source)
            .ok_or("Windows video encoder was not initialized")?;
        writer
            .encoder
            .as_mut()
            .ok_or("Windows video encoder was finalized")?
            .send_frame_buffer(&packed, timestamp_ticks)
            .map_err(|error| format!("Media Foundation video encoder failed: {error}"))?;
        writer.ended_ns = frame_end_ns;
        self.last_timestamps.insert(source, frame_end_ns);
        Ok(())
    }

    fn push_audio(
        &mut self,
        source_id: String,
        timestamp_ns: u64,
        sample_rate: u32,
        channels: u16,
        bits_per_sample: u16,
        sample_type: AudioSampleType,
        block_align: u32,
        samples: Vec<u8>,
        dropped_before: u64,
    ) -> Result<(), String> {
        let source = self.canonical_source(&source_id);
        let pcm = match to_pcm16_stereo(
            &samples,
            channels,
            bits_per_sample,
            sample_type,
            block_align,
        ) {
            Ok(pcm) => pcm,
            Err(reason) => return self.unavailable(&source, timestamp_ns, &reason),
        };
        if pcm.is_empty() {
            return Ok(());
        }
        let packet_duration_ns =
            (pcm.len() as u64 / 2).saturating_mul(1_000_000_000) / u64::from(sample_rate.max(1));
        let prior = self.last_timestamps.get(&source).copied();
        if let Some(prior) = prior {
            if timestamp_ns <= prior {
                return self.unavailable(
                    &source,
                    timestamp_ns,
                    "WASAPI audio timestamp is not increasing",
                );
            }
            if dropped_before > 0 || timestamp_ns.saturating_sub(prior) > 250_000_000 {
                self.close_source(&source)?;
                self.gap(
                    &source,
                    prior,
                    timestamp_ns,
                    if dropped_before > 0 {
                        "bounded WASAPI queue dropped audio packets"
                    } else {
                        "WASAPI audio timestamp discontinuity"
                    },
                )?;
            }
        } else if dropped_before > 0 {
            self.gap(
                &source,
                timestamp_ns.saturating_sub(packet_duration_ns.saturating_mul(dropped_before)),
                timestamp_ns,
                "bounded WASAPI queue dropped audio packets before first encoded packet",
            )?;
        }
        let rate_changed = self
            .writers
            .get(&source)
            .is_some_and(|writer| writer.audio_sample_rate != Some(sample_rate));
        let segment_due = self.writers.get(&source).is_some_and(|writer| {
            timestamp_ns
                .saturating_add(packet_duration_ns)
                .saturating_sub(writer.started_ns)
                > SEGMENT_NS
        });
        if rate_changed || segment_due {
            self.close_source(&source)?;
        }
        if !self.writers.contains_key(&source) {
            self.open_audio(&source, sample_rate, timestamp_ns)?;
        }
        let bytes = pcm
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect::<Vec<_>>();
        let packet_end_ns = self.timeline_end(timestamp_ns, packet_duration_ns);
        let writer = self
            .writers
            .get_mut(&source)
            .ok_or("Windows audio encoder was not initialized")?;
        writer
            .encoder
            .as_mut()
            .ok_or("Windows audio encoder was finalized")?
            .send_audio_buffer(&bytes, (timestamp_ns / 100).min(i64::MAX as u64) as i64)
            .map_err(|error| format!("Media Foundation audio encoder failed: {error}"))?;
        writer.ended_ns = packet_end_ns;
        self.last_timestamps.insert(source, packet_end_ns);
        Ok(())
    }

    fn open_video(
        &mut self,
        source: &str,
        width: u32,
        height: u32,
        timestamp_ns: u64,
    ) -> Result<(), String> {
        if self.writers.len() >= MAX_ENCODERS {
            return self.unavailable(
                source,
                timestamp_ns,
                "Windows encoder concurrency bound reached",
            );
        }
        let (
            index,
            object_id,
            pending_path,
            final_path,
            pending_metadata_path,
            final_metadata_path,
        ) = self.create_segment(source, "video/mp4", timestamp_ns)?;
        let encoder = VideoEncoder::new(
            VideoSettingsBuilder::new(width, height)
                .sub_type(VideoSettingsSubType::H264)
                .frame_rate(30)
                .bitrate(4_000_000),
            AudioSettingsBuilder::new().disabled(true),
            ContainerSettingsBuilder::new(),
            &pending_path,
        )
        .map_err(|error| format!("could not create Media Foundation video encoder: {error}"))?;
        self.writers.insert(
            source.to_owned(),
            SegmentEncoder {
                encoder: Some(encoder),
                object_id,
                pending_path,
                final_path,
                pending_metadata_path,
                final_metadata_path,
                source_id: source.to_owned(),
                content_type: "video/mp4",
                segment_index: index,
                started_ns: timestamp_ns,
                ended_ns: timestamp_ns,
                video_dimensions: Some((width, height)),
                audio_sample_rate: None,
            },
        );
        Ok(())
    }

    fn open_audio(
        &mut self,
        source: &str,
        sample_rate: u32,
        timestamp_ns: u64,
    ) -> Result<(), String> {
        if !(8_000..=192_000).contains(&sample_rate) {
            return self.unavailable(
                source,
                timestamp_ns,
                "WASAPI sample rate is outside supported bounds",
            );
        }
        if self.writers.len() >= MAX_ENCODERS {
            return self.unavailable(
                source,
                timestamp_ns,
                "Windows encoder concurrency bound reached",
            );
        }
        let (
            index,
            object_id,
            pending_path,
            final_path,
            pending_metadata_path,
            final_metadata_path,
        ) = self.create_segment(source, "audio/mp4", timestamp_ns)?;
        let encoder = VideoEncoder::new(
            VideoSettingsBuilder::new(2, 2).disabled(true),
            AudioSettingsBuilder::new()
                .sample_rate(sample_rate)
                .channel_count(2)
                .bit_per_sample(16)
                .sub_type(AudioSettingsSubType::AAC),
            ContainerSettingsBuilder::new(),
            &pending_path,
        )
        .map_err(|error| format!("could not create Media Foundation audio encoder: {error}"))?;
        self.writers.insert(
            source.to_owned(),
            SegmentEncoder {
                encoder: Some(encoder),
                object_id,
                pending_path,
                final_path,
                pending_metadata_path,
                final_metadata_path,
                source_id: source.to_owned(),
                content_type: "audio/mp4",
                segment_index: index,
                started_ns: timestamp_ns,
                ended_ns: timestamp_ns,
                video_dimensions: None,
                audio_sample_rate: Some(sample_rate),
            },
        );
        Ok(())
    }

    fn create_segment(
        &mut self,
        source: &str,
        content_type: &str,
        timestamp_ns: u64,
    ) -> Result<(u64, Uuid, PathBuf, PathBuf, PathBuf, PathBuf), String> {
        let index = *self.next_indices.get(source).unwrap_or(&0);
        self.next_indices
            .insert(source.to_owned(), index.saturating_add(1));
        let object = Uuid::new_v4();
        let pending_path = self.root.join(format!(".{object}.pending.mp4"));
        let final_path = self.root.join(format!("{object}.mp4"));
        let pending_metadata_path = self.root.join(format!(".{object}.pending.json"));
        let final_metadata_path = self.root.join(format!("{object}.json"));
        let metadata = StagedSegmentMetadata {
            schema_version: 1,
            state: "pending".into(),
            session_id: self.session_id,
            object_id: object,
            source_id: source.to_owned(),
            segment_index: index,
            started_at_ms: self.timeline_ms(timestamp_ns),
            ended_at_ms: None,
            content_type: content_type.to_owned(),
            recording_deadline_unix_ms: self.admitted.recording_deadline_unix_ms,
            size_bytes: None,
            sha256: None,
            media_file_name: format!("{object}.mp4"),
        };
        write_json_atomic_new(&pending_metadata_path, &metadata)?;
        Ok((
            index,
            object,
            pending_path,
            final_path,
            pending_metadata_path,
            final_metadata_path,
        ))
    }

    fn close_source(&mut self, source: &str) -> Result<(), String> {
        let Some(mut writer) = self.writers.remove(source) else {
            return Ok(());
        };
        let encoder = writer
            .encoder
            .take()
            .ok_or("Windows encoder was already finalized")?;
        encoder.finish().map_err(|error| {
            format!(
                "Media Foundation failed to finalize {}: {error}",
                writer.source_id
            )
        })?;
        let start = self.timeline_ms(writer.started_ns);
        let end = self
            .timeline_ms(writer.ended_ns)
            .max(start.saturating_add(1));
        let (size_bytes, sha256) = validate_and_hash_mp4(&writer.pending_path)?;
        let metadata = StagedSegmentMetadata {
            schema_version: 1,
            state: "finalized".into(),
            session_id: self.session_id,
            object_id: writer.object_id,
            source_id: writer.source_id.clone(),
            segment_index: writer.segment_index,
            started_at_ms: start,
            ended_at_ms: Some(end),
            content_type: writer.content_type.to_owned(),
            recording_deadline_unix_ms: self.admitted.recording_deadline_unix_ms,
            size_bytes: Some(size_bytes),
            sha256: Some(sha256),
            media_file_name: format!("{}.mp4", writer.object_id),
        };
        // The immutable final sidecar is durable before the atomic media
        // rename. Recovery can finish that rename after a process crash.
        write_json_atomic_new(&writer.final_metadata_path, &metadata)?;
        if writer.final_path.exists() {
            return Err("Windows finalized media path already exists; preserving all files".into());
        }
        fs::rename(&writer.pending_path, &writer.final_path)
            .map_err(|error| format!("could not atomically finalize Windows MP4: {error}"))?;
        sync_directory(&self.root)?;
        finalize_media_segment_with_object(
            &self.journal,
            self.admitted,
            writer.object_id,
            &writer.source_id,
            writer.segment_index,
            start,
            end,
            writer.content_type,
            &writer.final_path,
        )
        .map_err(|error| format!("could not import finalized Windows segment: {error}"))?;
        remove_file_if_exists(
            &writer.pending_metadata_path,
            "finalized Windows pending sidecar",
        )?;
        if let Ok(mut status) = self.status.lock() {
            status.finalized_segments = status.finalized_segments.saturating_add(1);
            status.coverage_records = status.coverage_records.saturating_add(1);
        }
        Ok(())
    }

    fn finish_all(&mut self) -> Result<(), String> {
        let sources = self.writers.keys().cloned().collect::<Vec<_>>();
        let mut first_error = None;
        for source in sources {
            if let Err(error) = self.close_source(&source) {
                first_error.get_or_insert(error);
            }
        }
        if let Some(error) = first_error {
            Err(error)
        } else {
            Ok(())
        }
    }

    fn finalized_count(&self) -> u64 {
        self.status
            .lock()
            .map(|status| status.finalized_segments)
            .unwrap_or(0)
    }

    fn elapsed_ns(&self) -> u64 {
        self.last_timestamps.values().copied().max().unwrap_or(0)
    }

    fn record_native_drops(
        &mut self,
        drops: proctoring_windows_capture::DropCounts,
        at_ns: u64,
    ) -> Result<(), String> {
        for (native_source, timestamp_ns, reason) in drops.source_failures {
            let source = self.canonical_source(&native_source);
            self.unavailable(&source, timestamp_ns, &reason)?;
        }
        let total = drops
            .camera_frames
            .saturating_add(
                drops
                    .display_sources
                    .iter()
                    .map(|(_, count)| *count)
                    .sum::<u64>(),
            )
            .saturating_add(drops.system_audio_chunks)
            .saturating_add(drops.microphone_chunks);
        if let Ok(mut status) = self.status.lock() {
            status.dropped_packets = status.dropped_packets.saturating_add(total);
        }
        for (source, count) in [
            ("camera:primary", drops.camera_frames),
            ("audio:system:default-render", drops.system_audio_chunks),
            ("audio:microphone:default", drops.microphone_chunks),
        ] {
            if count > 0 {
                self.note_drop(source, at_ns, count)?;
            }
        }
        for (native_source, count) in drops.display_sources {
            if count > 0 {
                let source = self.canonical_source(&native_source);
                self.note_drop(&source, at_ns, count)?;
            }
        }
        Ok(())
    }

    fn note_drop(&mut self, source: &str, at_ns: u64, count: u64) -> Result<(), String> {
        let prior = self
            .last_timestamps
            .get(source)
            .copied()
            .unwrap_or(at_ns.saturating_sub(1));
        self.close_source(source)?;
        self.gap(
            source,
            prior,
            at_ns.max(prior.saturating_add(1)),
            &format!("bounded native queue dropped {count} packet(s)"),
        )
    }

    fn gap(
        &mut self,
        source: &str,
        start_ns: u64,
        end_ns: u64,
        reason: &str,
    ) -> Result<(), String> {
        let start = self.timeline_ms(start_ns);
        let end = self.timeline_ms(end_ns).max(start.saturating_add(1));
        record_source_state(
            &self.journal,
            self.session_id,
            source,
            start,
            end,
            CoverageState::Gap,
            reason,
        )
        .map_err(|error| error.to_string())?;
        if let Ok(mut status) = self.status.lock() {
            status.coverage_records = status.coverage_records.saturating_add(1);
        }
        Ok(())
    }

    fn unavailable(&mut self, source: &str, at_ns: u64, reason: &str) -> Result<(), String> {
        self.close_source(source)?;
        let start = self.timeline_ms(at_ns);
        record_source_state(
            &self.journal,
            self.session_id,
            source,
            start,
            start.saturating_add(1),
            CoverageState::Unavailable,
            reason,
        )
        .map_err(|error| error.to_string())?;
        if let Ok(mut status) = self.status.lock() {
            status.coverage_records = status.coverage_records.saturating_add(1);
            status.last_error = Some(reason.to_owned());
        }
        Ok(())
    }

    fn timeline_ms(&self, timestamp_ns: u64) -> i64 {
        self.timeline_offset_ms
            .saturating_add(timestamp_ns.saturating_div(1_000_000).min(i64::MAX as u64) as i64)
            .saturating_add(1)
    }

    fn timeline_ns(&self, timestamp_ns: u64) -> u64 {
        (self.timeline_offset_ms.max(0).saturating_add(1) as u64)
            .saturating_mul(1_000_000)
            .saturating_add(timestamp_ns)
    }

    fn timeline_end(&self, timestamp_ns: u64, duration_ns: u64) -> u64 {
        let recording_window_ms = self
            .admitted
            .recording_deadline_unix_ms
            .saturating_sub(self.admitted.started_at_unix_ms)
            .max(0) as u64;
        let maximum_ns = recording_window_ms.saturating_mul(1_000_000);
        timestamp_ns
            .saturating_add(duration_ns)
            .min(maximum_ns.max(timestamp_ns))
    }
}

fn pack_bgra_bottom_up(
    width: u32,
    height: u32,
    row_pitch: u32,
    pixel_format: &str,
    pixels: &[u8],
    target: (u32, u32),
) -> Result<Vec<u8>, String> {
    let row_bytes = width as usize * 4;
    let stride = row_pitch as usize;
    if stride < row_bytes
        || stride
            .checked_mul(height as usize)
            .is_none_or(|size| size > MAX_FRAME_BYTES)
        || pixels.len() < stride.saturating_mul(height as usize)
    {
        return Err("Windows raw frame is outside supported bounds".into());
    }
    let mut output = vec![0_u8; target.0 as usize * target.1 as usize * 4];
    let rgba = pixel_format.to_ascii_uppercase().contains("RGBA");
    for y in 0..height as usize {
        let src = &pixels[y * stride..y * stride + row_bytes];
        let dst_y = target.1 as usize - 1 - y;
        let dst =
            &mut output[dst_y * target.0 as usize * 4..dst_y * target.0 as usize * 4 + row_bytes];
        if rgba {
            for (input, out) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
                out.copy_from_slice(&[input[2], input[1], input[0], input[3]]);
            }
        } else {
            dst.copy_from_slice(src);
        }
    }
    Ok(output)
}

fn to_pcm16_stereo(
    samples: &[u8],
    channels: u16,
    bits_per_sample: u16,
    sample_type: AudioSampleType,
    block_align: u32,
) -> Result<Vec<i16>, String> {
    if !(channels == 1 || channels == 2) {
        return Err("WASAPI channel layout is outside supported mono/stereo bounds".into());
    }
    let bytes_per_sample = match (sample_type, bits_per_sample) {
        (AudioSampleType::PcmInteger, 16) => 2,
        (AudioSampleType::IeeeFloat, 32) => 4,
        _ => return Err("WASAPI format must be signed 16-bit PCM or 32-bit float".into()),
    };
    if block_align as usize != bytes_per_sample * channels as usize
        || samples.len() % block_align as usize != 0
    {
        return Err("WASAPI packet alignment does not match the declared format".into());
    }
    let frames = samples.len() / block_align as usize;
    let mut output = Vec::with_capacity(frames.saturating_mul(2));
    for frame in samples.chunks_exact(block_align as usize) {
        let decode = |channel: usize| -> i16 {
            let offset = channel * bytes_per_sample;
            if sample_type == AudioSampleType::PcmInteger {
                i16::from_le_bytes([frame[offset], frame[offset + 1]])
            } else {
                let value = f32::from_le_bytes(
                    frame[offset..offset + 4]
                        .try_into()
                        .expect("float sample width"),
                );
                let value = if value.is_finite() {
                    value.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                (value * i16::MAX as f32).round() as i16
            }
        };
        let left = decode(0);
        let right = if channels == 1 { left } else { decode(1) };
        output.push(left);
        output.push(right);
    }
    Ok(output)
}
