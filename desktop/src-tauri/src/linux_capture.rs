//! Linux-only Tauri adapter for Wayland portal and X11 recording.
//!
//! Display and selected audio sources share a monotonic clock and feed bounded
//! native queues. A dedicated Rust worker encodes local MP4 segments through
//! FFmpeg and imports them into the durable client journal. Camera frames use
//! a separate portal-authorized PipeWire source; FFmpeg packaging and recovery
//! for ambiguous staged files remain unqualified.

use crate::participant_error::ParticipantError;
use crate::{
    linux_capture_runtime::{self, LinuxEvidenceRecorder, LinuxRecorderStatus},
    linux_live_publisher,
    linux_ocr::LinuxOcrSampler,
    DesktopState,
};
use proctoring_analysis_runtime::activity::{
    InputActivityAccumulator, InputActivityObservation, ProcessRiskEvaluator,
    ProcessRiskObservation, ProcessRiskPolicy, ProcessRiskState, ProcessRule,
};
use proctoring_analysis_runtime::gaze::{
    CalibrationTarget, GazeAnalyzer, GazeBackend, GazeBackendAvailability, GazeCalibration,
    GazeCalibrationCollector, GazeFeatures, GazeObservation, GazeProvenance, GazeState,
    MediaPipeGazeBackend,
};
use proctoring_analysis_runtime::{AudioLevelDetector, AudioLevelObservation};
use proctoring_client_core::{FailureReason, Journal};
use proctoring_contracts::ProcessRiskPolicySpec;
use proctoring_linux_capture::{
    enumerate_audio_devices, enumerate_displays as enumerate_x11_displays,
    snapshot_linux_processes, AudioCapture, AudioDevice, AudioMessage, AudioRole,
    PortalCameraSession, PortalDisplaySession, PortalStream, SessionClock, VideoCapture,
    VideoEvent, VideoFrame, X11Display, X11DisplaySession, X11InputSampler, X11VideoCapture,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tauri::{command, AppHandle, Manager, State, Window};
use uuid::Uuid;

const PORTAL_DEADLINE: Duration = Duration::from_secs(120);
const INPUT_ACTIVITY_WINDOW_NS: u64 = 5_000_000_000;
const INPUT_ACTIVITY_TICK: Duration = Duration::from_secs(1);
const GAZE_SAMPLE_INTERVAL_NS: u64 = 5_000_000_000;
const GAZE_CALIBRATION_SAMPLE_INTERVAL_NS: u64 = 1_000_000_000;
const GAZE_SAMPLE_WIDTH: u32 = 320;
const GAZE_SAMPLE_HEIGHT: u32 = 320;
const GAZE_SAMPLE_QUEUE_DEPTH: usize = 1;
const MAX_GAZE_SOURCE_DIMENSION: u32 = 8_192;
const MAX_GAZE_SOURCE_BYTES: usize = 64 * 1024 * 1024;

struct LinuxProcessRiskWorker {
    stop: Option<mpsc::SyncSender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl LinuxProcessRiskWorker {
    fn start(
        session_id: Uuid,
        journal: Arc<Mutex<Journal>>,
        timeline_offset_ms: i64,
        capture_origin_ns: u64,
        policy_spec: Option<ProcessRiskPolicySpec>,
        unavailable_reason: Option<String>,
    ) -> Self {
        let (stop, stopped) = mpsc::sync_channel(1);
        let fallback_journal = Arc::clone(&journal);
        let worker = thread::Builder::new()
            .name("proctoring-linux-process-risk".into())
            .spawn(move || {
                let mut evaluator = ProcessRiskEvaluator::default();
                let Some(spec) = policy_spec else {
                    let reason = unavailable_reason
                        .as_deref()
                        .unwrap_or("host process-risk policy is not authorized or configured");
                    append_process_risk_unavailable(
                        &journal,
                        &mut evaluator,
                        session_id,
                        timeline_offset_ms,
                        capture_origin_ns,
                        None,
                        reason,
                    );
                    return;
                };
                if !(30..=3600).contains(&spec.snapshot_interval_secs) {
                    append_process_risk_unavailable(
                        &journal,
                        &mut evaluator,
                        session_id,
                        timeline_offset_ms,
                        capture_origin_ns,
                        Some(&spec.version),
                        "host process-risk cadence is outside the supported bound",
                    );
                    return;
                }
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
                        append_process_risk_unavailable(
                            &journal,
                            &mut evaluator,
                            session_id,
                            timeline_offset_ms,
                            capture_origin_ns,
                            Some(&spec.version),
                            "host process-risk policy failed local validation",
                        );
                        return;
                    }
                };
                let cadence = Duration::from_secs(spec.snapshot_interval_secs as u64);
                let origin = Instant::now();
                loop {
                    if !crate::analysis_budget::lightweight() {
                        match stopped.recv_timeout(Duration::from_millis(500)) {
                            Err(mpsc::RecvTimeoutError::Timeout) => continue,
                            _ => break,
                        }
                    }
                    let timestamp_ns = capture_origin_ns.saturating_add(
                        origin.elapsed().as_nanos().min(u64::MAX as u128) as u64,
                    );
                    let observation = match snapshot_linux_processes() {
                        Ok(snapshot) => match evaluator.observe(
                            timestamp_ns.max(capture_origin_ns),
                            &snapshot.names,
                            &policy,
                        ) {
                            Ok(mut observation) => {
                                if snapshot.inaccessible_count > 0
                                    || snapshot.possibly_truncated_names
                                {
                                    observation.state = ProcessRiskState::Partial;
                                    observation.truncated_count = observation
                                        .truncated_count
                                        .saturating_add(snapshot.inaccessible_count)
                                        .saturating_add(u32::from(
                                            snapshot.possibly_truncated_names,
                                        ));
                                    observation.reason = Some(
                                        "Linux process snapshot was incomplete because of inaccessible entries, bounds, or 15-byte task-name truncation".into(),
                                    );
                                }
                                observation
                            }
                            Err(_) => match evaluator.unavailable(
                                timestamp_ns
                                    .max(capture_origin_ns)
                                    .saturating_add(1),
                                Some(&spec.version),
                                "Linux process snapshot could not be evaluated",
                            ) {
                                Ok(observation) => observation,
                                Err(_) => continue,
                            },
                        },
                        Err(error) => match evaluator.unavailable(
                            timestamp_ns.max(capture_origin_ns),
                            Some(&spec.version),
                            &error.to_string(),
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
                        tracing::warn!(%error, "could not persist Linux process-risk observation");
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
            append_process_risk_unavailable(
                &fallback_journal,
                &mut evaluator,
                session_id,
                timeline_offset_ms,
                capture_origin_ns,
                None,
                "Linux process-risk worker could not start",
            );
        }
        Self {
            stop: worker.as_ref().map(|_| stop),
            worker,
        }
    }
}

impl Drop for LinuxProcessRiskWorker {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct GazeSampleTask {
    timestamp_ns: u64,
    capture_offset_ms: i64,
    bgr: Vec<u8>,
}

struct LinuxGazeAnalysisWorker {
    sender: Option<mpsc::SyncSender<GazeSampleTask>>,
    worker: Option<JoinHandle<()>>,
}

impl LinuxGazeAnalysisWorker {
    fn start(
        source_id: String,
        session_id: Uuid,
        journal: Arc<Mutex<Journal>>,
        timeline_offset_ms: i64,
        capture_origin_ns: u64,
        calibration: Arc<Mutex<LinuxGazeCalibration>>,
    ) -> Self {
        let (sender, receiver) = mpsc::sync_channel::<GazeSampleTask>(GAZE_SAMPLE_QUEUE_DEPTH);
        let fallback_source = source_id.clone();
        let fallback_journal = Arc::clone(&journal);
        let fallback_calibration = Arc::clone(&calibration);
        let worker = thread::Builder::new()
            .name("proctoring-linux-gaze-analysis".into())
            .spawn(move || {
                let mut analyzer = GazeAnalyzer::new(source_id.as_str())
                    .expect("static camera source identifier is valid");
                let mut gaze = None;
                loop {
                    if !crate::analysis_budget::camera() {
                        gaze = None;
                    }
                    let sample = match receiver.recv_timeout(Duration::from_millis(150)) {
                        Ok(sample) => sample,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    if !crate::analysis_budget::camera() {
                        continue;
                    }
                    let backend = &*gaze
                        .get_or_insert_with(|| MediaPipeGazeBackend::discover_from_env().ok());
                    if !crate::analysis_budget::camera() {
                        continue;
                    }
                    let fitted = calibration
                        .lock()
                        .ok()
                        .and_then(|state| state.calibration.clone());
                    let analysis = match backend.as_ref() {
                        Some(backend) => analyzer.analyze_with_features(
                            sample.timestamp_ns,
                            &sample.bgr,
                            backend as &dyn GazeBackend,
                            fitted.as_ref(),
                        ),
                        None => analyzer
                            .mark_unavailable(
                                sample.timestamp_ns,
                                "approved gaze helper or model is not configured",
                            )
                            .map(
                                |observation| proctoring_analysis_runtime::gaze::GazeAnalysis {
                                    observation,
                                    features: None,
                                },
                            ),
                    };
                    let (observation, features) = match analysis {
                        Ok(analysis) => (analysis.observation, analysis.features),
                        Err(error) => (
                            unavailable_gaze_observation(
                                &source_id,
                                sample.timestamp_ns,
                                &format!("Linux gaze analysis input rejected: {error}"),
                            ),
                            None,
                        ),
                    };
                    update_gaze_calibration_from_result(
                        session_id,
                        &calibration,
                        &observation,
                        features,
                    );
                    if let Err(error) = append_gaze_event(
                        &journal,
                        session_id,
                        sample.capture_offset_ms,
                        &observation,
                    ) {
                        tracing::warn!(%error, "could not persist Linux gaze observation");
                    }
                }
            })
            .ok();
        if worker.is_none() {
            let observation = unavailable_gaze_observation(
                &fallback_source,
                capture_origin_ns.max(1),
                "Linux gaze analysis worker could not start",
            );
            if let Err(error) = append_gaze_event(
                &fallback_journal,
                session_id,
                timeline_offset_ms,
                &observation,
            ) {
                tracing::warn!(%error, "could not persist Linux gaze worker startup failure");
            }
            mark_gaze_calibration_unavailable(
                &fallback_calibration,
                "Gaze analysis worker could not start.",
                true,
            );
        }
        Self {
            sender: worker.as_ref().map(|_| sender),
            worker,
        }
    }

    fn submit(&self, sample: GazeSampleTask) -> Result<(), GazeSampleTask> {
        let Some(sender) = &self.sender else {
            return Err(sample);
        };
        match sender.try_send(sample) {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(sample) | mpsc::TrySendError::Disconnected(sample)) => {
                Err(sample)
            }
        }
    }

    fn finish(&mut self) {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for LinuxGazeAnalysisWorker {
    fn drop(&mut self) {
        self.finish();
    }
}

fn update_gaze_calibration_from_result(
    session_id: Uuid,
    calibration: &Arc<Mutex<LinuxGazeCalibration>>,
    observation: &GazeObservation,
    features: Option<GazeFeatures>,
) {
    let Ok(mut state) = calibration.lock() else {
        return;
    };
    if state.session_id != Some(session_id) || state.status != "calibrating" {
        return;
    }
    match observation.state {
        GazeState::Unavailable => {
            state.status = "unavailable".into();
            state.collector = None;
            state.message = observation.reason.clone();
        }
        GazeState::Failed => {
            state.status = "failed".into();
            state.collector = None;
            state.message = observation.reason.clone();
        }
        GazeState::LowConfidence => {
            state.message = Some(
                "Gaze confidence is low. Keep looking at the target; the sample was not counted."
                    .into(),
            );
        }
        _ => {
            if let Some(features) = features {
                record_linux_gaze_calibration_sample(session_id, &mut state, features);
            }
        }
    }
}

fn record_linux_gaze_calibration_sample(
    session_id: Uuid,
    state: &mut LinuxGazeCalibration,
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
            state.target_started = Some(std::time::Instant::now());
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
                        Ok(fitted) => {
                            let display_id = state.display_id.as_deref().unwrap_or_default();
                            match crate::auth::store_gaze_calibration(
                                session_id, display_id, &fitted,
                            ) {
                                Ok(()) => {
                                    state.calibration = Some(fitted);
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
                            state.calibration = None;
                            state.status = "failed".into();
                            state.message = Some(format!(
                                "Calibration fit failed; screen coordinates remain unavailable. {error}"
                            ));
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

fn mark_gaze_calibration_unavailable(
    calibration: &Arc<Mutex<LinuxGazeCalibration>>,
    message: &str,
    terminal: bool,
) {
    if let Ok(mut state) = calibration.lock() {
        state.message = Some(message.to_owned());
        if terminal && state.session_id.is_some() {
            state.status = "unavailable".into();
            state.collector = None;
        }
    }
}

fn unavailable_gaze_observation(
    source_id: &str,
    timestamp_ns: u64,
    reason: &str,
) -> GazeObservation {
    let mut analyzer =
        GazeAnalyzer::new(source_id).expect("static camera source identifier is valid");
    let reason = if reason.trim().is_empty() {
        "camera gaze sample is unavailable"
    } else {
        reason
    };
    analyzer
        .mark_unavailable(timestamp_ns.max(1), reason)
        .expect("positive gaze timestamp and nonempty reason are valid")
}

fn append_gaze_event(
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
        .map_err(|error| format!("could not persist Linux gaze observation: {error}"))?;
    Ok(())
}

fn downsample_camera_frame_bgr(frame: &VideoFrame) -> Result<Vec<u8>, String> {
    if frame.width == 0
        || frame.height == 0
        || frame.width > MAX_GAZE_SOURCE_DIMENSION
        || frame.height > MAX_GAZE_SOURCE_DIMENSION
        || frame.row_stride <= 0
    {
        return Err("camera dimensions or row stride are outside gaze bounds".into());
    }
    let (channels, rgb_order) = match frame.pixel_format.to_ascii_lowercase().as_str() {
        "bgrx" | "bgr_4" | "bgra" => (4usize, false),
        "rgbx" | "rgb_4" | "rgba" => (4usize, true),
        "bgr" | "bgr24" => (3usize, false),
        "rgb" | "rgb24" => (3usize, true),
        _ => return Err("camera pixel format is unsupported for gaze analysis".into()),
    };
    let row_stride = frame.row_stride as usize;
    let packed_row_bytes = (frame.width as usize)
        .checked_mul(channels)
        .ok_or_else(|| "camera row size overflowed gaze bounds".to_owned())?;
    let required = row_stride
        .checked_mul(frame.height as usize)
        .ok_or_else(|| "camera payload size overflowed gaze bounds".to_owned())?;
    if row_stride < packed_row_bytes
        || required > MAX_GAZE_SOURCE_BYTES
        || frame.pixels.len() < required
    {
        return Err("camera payload does not match bounded dimensions and stride".into());
    }
    let mut output = Vec::with_capacity((GAZE_SAMPLE_WIDTH * GAZE_SAMPLE_HEIGHT * 3) as usize);
    for output_y in 0..GAZE_SAMPLE_HEIGHT {
        let source_y = (u64::from(output_y) * u64::from(frame.height)
            / u64::from(GAZE_SAMPLE_HEIGHT)) as usize;
        let row = source_y * row_stride;
        for output_x in 0..GAZE_SAMPLE_WIDTH {
            let source_x = (u64::from(output_x) * u64::from(frame.width)
                / u64::from(GAZE_SAMPLE_WIDTH)) as usize;
            let source = row + source_x * channels;
            let (blue, green, red) = if rgb_order {
                (
                    frame.pixels[source + 2],
                    frame.pixels[source + 1],
                    frame.pixels[source],
                )
            } else {
                (
                    frame.pixels[source],
                    frame.pixels[source + 1],
                    frame.pixels[source + 2],
                )
            };
            output.extend_from_slice(&[blue, green, red]);
        }
    }
    Ok(output)
}

fn append_process_risk_unavailable(
    journal: &Arc<Mutex<Journal>>,
    evaluator: &mut ProcessRiskEvaluator,
    session_id: Uuid,
    timeline_offset_ms: i64,
    capture_origin_ns: u64,
    policy_version: Option<&str>,
    reason: &str,
) {
    if let Ok(observation) = evaluator.unavailable(capture_origin_ns.max(1), policy_version, reason)
    {
        if let Err(error) = append_process_risk_event(
            journal,
            session_id,
            timeline_offset_ms,
            capture_origin_ns,
            &observation,
        ) {
            tracing::warn!(%error, "could not persist Linux process-risk unavailable state");
        }
    }
}

fn append_process_risk_event(
    journal: &Arc<Mutex<Journal>>,
    session_id: Uuid,
    timeline_offset_ms: i64,
    capture_origin_ns: u64,
    observation: &ProcessRiskObservation,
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
        .map_err(|error| format!("could not persist Linux process-risk observation: {error}"))
}

struct LinuxInputActivity {
    sampler: Option<X11InputSampler>,
    unavailable: Option<InputActivityAccumulator>,
    unavailable_reason: Option<String>,
    unavailable_start_ns: u64,
    last_tick: Instant,
}

impl LinuxInputActivity {
    fn start(now_ns: u64) -> Self {
        match X11InputSampler::start(now_ns.max(1)) {
            Ok(sampler) => Self {
                sampler: Some(sampler),
                unavailable: None,
                unavailable_reason: None,
                unavailable_start_ns: now_ns.max(1),
                last_tick: Instant::now(),
            },
            Err(error) => Self::unavailable(now_ns, error.to_string()),
        }
    }

    fn unavailable(now_ns: u64, reason: String) -> Self {
        let start_ns = now_ns.max(1);
        Self {
            sampler: None,
            unavailable: InputActivityAccumulator::new(
                "input:linux",
                start_ns,
                INPUT_ACTIVITY_WINDOW_NS,
            )
            .ok(),
            unavailable_reason: Some(reason),
            unavailable_start_ns: start_ns,
            last_tick: Instant::now(),
        }
    }

    fn tick_if_due(
        &mut self,
        now_ns: u64,
        journal: &Arc<Mutex<Journal>>,
        session_id: Uuid,
    ) -> Result<(), String> {
        if !crate::analysis_budget::lightweight() || self.last_tick.elapsed() < INPUT_ACTIVITY_TICK
        {
            return Ok(());
        }
        self.last_tick = Instant::now();
        let sampler_result = self.sampler.as_mut().map(|sampler| sampler.poll(now_ns));
        if let Some(result) = sampler_result {
            match result {
                Ok(observations) => {
                    return append_input_activity_events(journal, session_id, &observations);
                }
                Err(error) => {
                    let reason = format!("Linux X11 input sampler stopped: {error}");
                    if let Some(sampler) = self.sampler.take() {
                        if let Ok(Some(observation)) = sampler.stop(now_ns, &reason) {
                            append_input_activity_event(journal, session_id, &observation)?;
                        }
                    }
                    self.unavailable = InputActivityAccumulator::new(
                        "input:linux",
                        now_ns.max(1),
                        INPUT_ACTIVITY_WINDOW_NS,
                    )
                    .ok();
                    self.unavailable_start_ns = now_ns.max(1);
                    self.unavailable_reason = Some(reason);
                }
            }
        }
        if now_ns > self.unavailable_start_ns {
            if let (Some(accumulator), Some(reason)) = (
                self.unavailable.as_mut(),
                self.unavailable_reason.as_deref(),
            ) {
                let observation = accumulator
                    .mark_unavailable(now_ns, reason)
                    .map_err(|error| error.to_string())?;
                append_input_activity_event(journal, session_id, &observation)?;
                self.unavailable_start_ns = now_ns;
            }
        }
        Ok(())
    }

    fn finish(
        mut self,
        now_ns: u64,
        journal: &Arc<Mutex<Journal>>,
        session_id: Uuid,
    ) -> Result<(), String> {
        if let Some(sampler) = self.sampler.take() {
            let mut sampler = sampler;
            if let Ok(observations) = sampler.poll(now_ns) {
                append_input_activity_events(journal, session_id, &observations)?;
            }
            let observation = sampler
                .stop(now_ns, "Linux input activity sampling stopped")
                .map_err(|error| error.to_string())?;
            if let Some(observation) = observation {
                append_input_activity_event(journal, session_id, &observation)?;
            }
        } else if now_ns > self.unavailable_start_ns {
            if let (Some(accumulator), Some(reason)) = (
                self.unavailable.as_mut(),
                self.unavailable_reason.as_deref(),
            ) {
                let observation = accumulator
                    .mark_unavailable(now_ns, reason)
                    .map_err(|error| error.to_string())?;
                append_input_activity_event(journal, session_id, &observation)?;
                self.unavailable_start_ns = now_ns;
            }
        }
        Ok(())
    }
}

fn append_input_activity_events(
    journal: &Arc<Mutex<Journal>>,
    session_id: Uuid,
    observations: &[InputActivityObservation],
) -> Result<(), String> {
    for observation in observations {
        append_input_activity_event(journal, session_id, observation)?;
    }
    Ok(())
}

fn append_input_activity_event(
    journal: &Arc<Mutex<Journal>>,
    session_id: Uuid,
    observation: &InputActivityObservation,
) -> Result<(), String> {
    let payload = serde_json::to_vec(observation).map_err(|error| error.to_string())?;
    let occurred_at_ms =
        ((observation.ended_at_ns / 1_000_000).min(i64::MAX as u64) as i64).saturating_add(1);
    journal
        .lock()
        .map_err(|_| "local journal lock unavailable")?
        .append_event_next(
            session_id,
            "analysis.input_activity",
            occurred_at_ms.max(1),
            &payload,
        )
        .map(|_| ())
        .map_err(|error| format!("could not persist Linux input activity event: {error}"))
}

/// Add this state with `app.manage(LinuxCaptureState::default())` in the
/// Linux-gated Tauri setup. A single session shares one monotonic clock across
/// monitor and audio sources.
#[derive(Default)]
pub struct LinuxCaptureState(
    Arc<Mutex<Lifecycle>>,
    Mutex<RecordingControl>,
    Arc<Mutex<Option<LiveFrameTap>>>,
    Arc<Mutex<LinuxGazeCalibration>>,
    Arc<Mutex<Option<LiveAudioTap>>>,
    Arc<Mutex<Option<LiveCameraTap>>>,
);

#[derive(Default)]
struct LinuxGazeCalibration {
    session_id: Option<Uuid>,
    display_id: Option<String>,
    display_streams: Vec<DisplayStreamStatus>,
    calibration: Option<GazeCalibration>,
    collector: Option<GazeCalibrationCollector>,
    status: String,
    target_started: Option<std::time::Instant>,
    message: Option<String>,
    original_window_geometry: Option<(tauri::PhysicalPosition<i32>, tauri::PhysicalSize<u32>)>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LinuxGazeCalibrationStatus {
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

impl LinuxGazeCalibration {
    fn status_snapshot(&self) -> LinuxGazeCalibrationStatus {
        let progress = self
            .collector
            .as_ref()
            .map(GazeCalibrationCollector::progress);
        LinuxGazeCalibrationStatus {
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

struct LiveFrameTap {
    session_id: Uuid,
    recording_id: String,
    displays: Vec<String>,
    subscribers: Vec<LiveFrameSubscriber>,
    active: Arc<AtomicBool>,
}

struct LiveFrameSubscriber {
    source_id: String,
    sender: mpsc::SyncSender<proctoring_linux_capture::VideoFrame>,
    dropped: u64,
    active: Arc<AtomicBool>,
}

const LIVE_AUDIO_QUEUE_CAPACITY: usize = 10;
const MAX_LIVE_AUDIO_CHUNK_BYTES: usize = 256 * 1024;

struct LiveAudioTap {
    session_id: Uuid,
    recording_id: String,
    subscribers: Vec<LiveAudioSubscriber>,
    active: Arc<AtomicBool>,
}

struct LiveAudioSubscriber {
    device_id: String,
    role: AudioRole,
    sender: mpsc::SyncSender<LiveAudioChunk>,
    dropped: Arc<std::sync::atomic::AtomicU64>,
    active: Arc<AtomicBool>,
}

#[derive(Clone, Debug)]
pub struct LiveAudioChunk {
    pub timestamp_ns: u64,
    pub sample_rate: u32,
    pub channels: u16,
    pub samples_f32: Vec<f32>,
}

pub struct LiveAudioReceiver {
    receiver: mpsc::Receiver<LiveAudioChunk>,
    active: Arc<AtomicBool>,
    subscribed: Arc<AtomicBool>,
    dropped: Arc<std::sync::atomic::AtomicU64>,
}

impl LiveAudioReceiver {
    pub fn try_recv(&self) -> Result<LiveAudioChunk, mpsc::TryRecvError> {
        self.receiver.try_recv()
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub fn take_dropped(&self) -> u64 {
        self.dropped.swap(0, Ordering::AcqRel)
    }
}

impl Drop for LiveAudioReceiver {
    fn drop(&mut self) {
        self.subscribed.store(false, Ordering::Release);
    }
}

pub struct LiveFrameReceiver {
    receiver: mpsc::Receiver<proctoring_linux_capture::VideoFrame>,
    active: Arc<AtomicBool>,
    subscribed: Arc<AtomicBool>,
}

impl LiveFrameReceiver {
    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<proctoring_linux_capture::VideoFrame, mpsc::RecvTimeoutError> {
        self.receiver.recv_timeout(timeout)
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
}

impl Drop for LiveFrameReceiver {
    fn drop(&mut self) {
        self.subscribed.store(false, Ordering::Release);
    }
}

const LIVE_CAMERA_QUEUE_CAPACITY: usize = 2;

struct LiveCameraTap {
    session_id: Uuid,
    recording_id: String,
    subscribers: Vec<LiveCameraSubscriber>,
    active: Arc<AtomicBool>,
}

struct LiveCameraSubscriber {
    sender: mpsc::SyncSender<proctoring_linux_capture::VideoFrame>,
    dropped: Arc<std::sync::atomic::AtomicU64>,
    active: Arc<AtomicBool>,
}

pub struct LiveCameraReceiver {
    receiver: mpsc::Receiver<proctoring_linux_capture::VideoFrame>,
    active: Arc<AtomicBool>,
    subscribed: Arc<AtomicBool>,
    dropped: Arc<std::sync::atomic::AtomicU64>,
}

impl LiveCameraReceiver {
    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<proctoring_linux_capture::VideoFrame, mpsc::RecvTimeoutError> {
        self.receiver.recv_timeout(timeout)
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub fn take_dropped(&self) -> u64 {
        self.dropped.swap(0, Ordering::AcqRel)
    }
}

impl Drop for LiveCameraReceiver {
    fn drop(&mut self) {
        self.subscribed.store(false, Ordering::Release);
    }
}

#[derive(Default)]
enum Lifecycle {
    #[default]
    Idle,
    Starting,
    Running(LinuxCaptureSession),
    Recording(RecordingCaptureSnapshot),
}

struct LinuxCaptureSession {
    clock: SessionClock,
    display: LinuxDisplaySession,
    video: LinuxVideoCapture,
    audio: HashMap<String, ActiveAudio>,
    camera_portal: Option<PortalCameraSession>,
    camera: Option<VideoCapture>,
    primary_camera: String,
    camera_sources: Vec<String>,
}

enum LinuxDisplaySession {
    Wayland(PortalDisplaySession),
    X11(X11DisplaySession),
}

impl LinuxDisplaySession {
    fn streams(&self) -> Vec<PortalStream> {
        match self {
            Self::Wayland(display) => display.streams().to_vec(),
            Self::X11(display) => display.streams(),
        }
    }

    fn portal_consent_status(&self) -> &'static str {
        match self {
            Self::Wayland(_) => "granted",
            Self::X11(_) => "not_applicable",
        }
    }
}

enum LinuxVideoCapture {
    Wayland(VideoCapture),
    X11(X11VideoCapture),
}

impl LinuxVideoCapture {
    fn recv_timeout(&self, timeout: Duration) -> Result<VideoEvent, ()> {
        match self {
            Self::Wayland(capture) => capture.recv_timeout(timeout).map_err(|_| ()),
            Self::X11(capture) => capture.recv_timeout(timeout).map_err(|_| ()),
        }
    }

    fn stop_and_drain<F>(self, consume: F)
    where
        F: FnMut(VideoEvent),
    {
        match self {
            Self::Wayland(capture) => capture.stop_and_drain(consume),
            Self::X11(capture) => capture.stop_and_drain(consume),
        }
    }
}

impl LinuxCaptureSession {
    /// Stop acquisition sources before draining their bounded queues. The
    /// recorder receives every remaining item only after its producer has
    /// stopped; this prevents queue teardown from silently losing media.
    fn stop_and_drain(
        self,
        recorder: &mut LinuxEvidenceRecorder,
        session_id: Uuid,
        journal: &Arc<Mutex<Journal>>,
        detectors: &mut HashMap<String, AudioLevelDetector>,
        ocr_sampler: &mut LinuxOcrSampler,
        live_frames: &Arc<Mutex<Option<LiveFrameTap>>>,
        mut after_deadline: bool,
        failures: &mut Vec<String>,
    ) {
        let LinuxCaptureSession {
            clock: _,
            display,
            video,
            audio,
            camera_portal,
            camera,
            primary_camera: _,
            camera_sources: _,
        } = self;
        for (device_id, active) in audio {
            let source_id = linux_capture_runtime::audio_source_id(&device_id, active.role);
            let recorder = &mut *recorder;
            let failures = &mut *failures;
            let after_deadline = &mut after_deadline;
            active.capture.stop_and_drain(|message| {
                if !*after_deadline {
                    *after_deadline = recorder.tick().unwrap_or(false);
                }
                let result = if *after_deadline {
                    let at = audio_timestamp(&message);
                    let unavailable = recorder.note_unavailable(
                        &source_id,
                        at,
                        "bounded audio queue still contained data after recording deadline",
                    );
                    let analysis = mark_audio_analysis_unavailable(
                        journal,
                        detectors,
                        session_id,
                        &source_id,
                        at,
                        at.saturating_add(1),
                        "bounded audio queue still contained data after recording deadline",
                    );
                    unavailable.and(analysis)
                } else {
                    push_audio_with_analysis(
                        recorder, journal, detectors, session_id, &device_id, message,
                    )
                };
                if let Err(error) = result {
                    failures.push(error);
                }
            });
        }
        let recorder = &mut *recorder;
        let failures = &mut *failures;
        video.stop_and_drain(|event| {
            if !after_deadline {
                after_deadline = recorder.tick().unwrap_or(false);
            }
            let result = if after_deadline {
                recorder.note_unavailable(
                    &video_source_id(&event),
                    video_timestamp(&event),
                    "bounded video queue still contained data after recording deadline",
                )
            } else {
                publish_live_frame(live_frames, &event);
                if let VideoEvent::Frame(frame) = &event {
                    ocr_sampler.submit(frame);
                }
                recorder.push_video(event)
            };
            if let Err(error) = result {
                failures.push(error);
            }
        });
        if let Some(camera) = camera {
            camera.stop_and_drain(|event| {
                if !after_deadline {
                    after_deadline = recorder.tick().unwrap_or(false);
                }
                let result = if after_deadline {
                    recorder.note_unavailable(
                        &video_source_id(&event),
                        video_timestamp(&event),
                        "bounded camera queue still contained data after recording deadline",
                    )
                } else {
                    recorder.push_video(event)
                };
                if let Err(error) = result {
                    failures.push(error);
                }
            });
        }
        drop(camera_portal);
        drop(display);
    }
}

fn audio_timestamp(message: &AudioMessage) -> u64 {
    match message {
        AudioMessage::Samples { timestamp_ns, .. }
        | AudioMessage::Discontinuity { timestamp_ns, .. } => *timestamp_ns,
    }
}

fn push_audio_with_analysis(
    recorder: &mut LinuxEvidenceRecorder,
    journal: &Arc<Mutex<Journal>>,
    detectors: &mut HashMap<String, AudioLevelDetector>,
    session_id: Uuid,
    device_id: &str,
    message: AudioMessage,
) -> Result<(), String> {
    if !crate::analysis_budget::lightweight() {
        detectors.clear();
        return recorder.push_audio(device_id, message);
    }
    let mut analyses = Vec::with_capacity(2);
    let mut sample_window = None;
    match &message {
        AudioMessage::Samples {
            role,
            timestamp_ns,
            sample_rate,
            channels,
            samples_f32,
        } => {
            let source_id = linux_capture_runtime::audio_source_id(device_id, *role);
            let frames = samples_f32.len() / usize::from((*channels).max(1));
            let duration_ns = (frames as u64)
                .saturating_mul(1_000_000_000)
                .checked_div(u64::from((*sample_rate).max(1)))
                .unwrap_or(1)
                .max(1);
            sample_window = Some((
                source_id.clone(),
                *timestamp_ns,
                timestamp_ns.saturating_add(duration_ns),
            ));
            let detector = detectors.entry(source_id.clone()).or_default();
            if let Some(previous_end) = detector.last_ended_at_ns() {
                if timestamp_ns.saturating_sub(previous_end) > 80_000_000 {
                    analyses.push(
                        detector
                            .mark_unavailable(
                                &source_id,
                                previous_end,
                                *timestamp_ns,
                                "audio sample timestamp discontinuity",
                            )
                            .map_err(|error| error.to_string())?,
                    );
                }
            }
            let result = match detector.observe(
                &source_id,
                *timestamp_ns,
                *sample_rate,
                *channels,
                samples_f32,
            ) {
                Ok(result) => result,
                Err(error) => Some(
                    detector
                        .mark_unavailable(
                            &source_id,
                            *timestamp_ns,
                            timestamp_ns.saturating_add(duration_ns),
                            &format!("native audio-level analysis failed: {error}"),
                        )
                        .map_err(|error| error.to_string())?,
                ),
            };
            if let Some(result) = result {
                analyses.push(result);
            }
        }
        AudioMessage::Discontinuity {
            role,
            timestamp_ns,
            reason,
        } => {
            let source_id = linux_capture_runtime::audio_source_id(device_id, *role);
            let observation = detectors
                .entry(source_id.clone())
                .or_default()
                .mark_unavailable(
                    &source_id,
                    *timestamp_ns,
                    timestamp_ns.saturating_add(1),
                    reason,
                )
                .map_err(|error| error.to_string())?;
            analyses.push(observation);
        }
    }
    if let Err(error) = recorder.push_audio(device_id, message) {
        if let Some((source_id, started_at_ns, ended_at_ns)) = sample_window {
            let unavailable = detectors
                .entry(source_id.clone())
                .or_default()
                .mark_unavailable(
                    &source_id,
                    started_at_ns,
                    ended_at_ns,
                    "audio segment persistence failed; analysis is unavailable for this window",
                )
                .map_err(|analysis_error| analysis_error.to_string())?;
            append_audio_analysis(journal, session_id, &unavailable)?;
        }
        return Err(error);
    }
    for observation in &analyses {
        append_audio_analysis(journal, session_id, &observation)?;
    }
    Ok(())
}

fn mark_audio_analysis_unavailable(
    journal: &Arc<Mutex<Journal>>,
    detectors: &mut HashMap<String, AudioLevelDetector>,
    session_id: Uuid,
    source_id: &str,
    started_at_ns: u64,
    ended_at_ns: u64,
    reason: &str,
) -> Result<(), String> {
    let observation = detectors
        .entry(source_id.to_owned())
        .or_default()
        .mark_unavailable(
            source_id,
            started_at_ns,
            ended_at_ns.max(started_at_ns.saturating_add(1)),
            reason,
        )
        .map_err(|error| error.to_string())?;
    append_audio_analysis(journal, session_id, &observation)
}

fn append_audio_analysis(
    journal: &Arc<Mutex<Journal>>,
    session_id: Uuid,
    observation: &AudioLevelObservation,
) -> Result<(), String> {
    let occurred_at_ms = (observation.ended_at_ns / 1_000_000).min(i64::MAX as u64) as i64 + 1;
    let payload = serde_json::to_vec(observation).map_err(|error| error.to_string())?;
    journal
        .lock()
        .map_err(|_| "local journal lock unavailable")?
        .append_event_next(session_id, "analysis.audio_level", occurred_at_ms, &payload)
        .map(|_| ())
        .map_err(|error| format!("could not append native audio-level event: {error}"))
}

fn video_timestamp(event: &VideoEvent) -> u64 {
    match event {
        VideoEvent::Frame(frame) => frame.timestamp_ns,
        VideoEvent::SourceStarted { timestamp_ns, .. }
        | VideoEvent::SourceInterrupted { timestamp_ns, .. }
        | VideoEvent::SourceRecovered { timestamp_ns, .. } => *timestamp_ns,
        VideoEvent::Topology { .. }
        | VideoEvent::SourceUnavailable { .. }
        | VideoEvent::WorkerStopped { .. } => 0,
    }
}

fn video_source_id(event: &VideoEvent) -> String {
    match event {
        VideoEvent::Frame(frame) => frame.source_id.clone(),
        VideoEvent::SourceStarted { source_id, .. }
        | VideoEvent::SourceInterrupted { source_id, .. }
        | VideoEvent::SourceRecovered { source_id, .. }
        | VideoEvent::SourceUnavailable { source_id, .. } => source_id.clone(),
        VideoEvent::Topology { streams } => streams.first().map_or_else(
            || "display:unknown".into(),
            |stream| {
                stream.pipewire_serial.map_or_else(
                    || format!("display-node:{}", stream.node_id),
                    |serial| format!("display:{serial}"),
                )
            },
        ),
        VideoEvent::WorkerStopped { .. } => "display:worker".into(),
    }
}

struct ActiveAudio {
    device: AudioDevice,
    role: AudioRole,
    capture: AudioCapture,
}

#[derive(Default)]
struct RecordingCaptureSnapshot {
    session_id: Option<Uuid>,
    camera_active: bool,
    camera_device_id: Option<String>,
    cameras: Vec<RecordedCameraStatus>,
    portal_consent: &'static str,
    display_streams: Vec<DisplayStreamStatus>,
    active_audio: Vec<ActiveAudioStatus>,
}

#[derive(Default)]
struct RecordingControl {
    task: Option<RecordingTask>,
    last_status: LinuxRecorderStatus,
}

struct RecordingTask {
    stop: mpsc::Sender<()>,
    status: Arc<Mutex<LinuxRecorderStatus>>,
    worker: Option<JoinHandle<()>>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AudioSelection {
    pub device_id: String,
    pub role: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LinuxCaptureStatus {
    pub state: &'static str,
    pub portal_consent: &'static str,
    pub display_streams: Vec<DisplayStreamStatus>,
    pub active_audio: Vec<ActiveAudioStatus>,
    pub camera_device_id: Option<String>,
    pub cameras: Vec<RecordedCameraStatus>,
    pub camera_capture: &'static str,
    pub evidence_pipeline: &'static str,
    pub recording_ready: bool,
    pub blockers: Vec<&'static str>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayStreamStatus {
    pub source_id: String,
    pub node_id: u32,
    pub position: Option<(i32, i32)>,
    pub size: Option<(i32, i32)>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct X11DisplayStatus {
    pub id: String,
    pub label: String,
    pub position: (i32, i32),
    pub size: (u32, u32),
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveAudioStatus {
    pub source_id: String,
    pub device_id: String,
    pub label: String,
    pub role: &'static str,
    pub dropped_callbacks: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDeviceStatus {
    pub id: String,
    pub label: String,
    pub role: Option<&'static str>,
    pub default_monitor: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CameraDeviceStatus {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedCameraStatus {
    pub id: String,
    pub source_id: String,
}

fn display_status(stream: &PortalStream) -> DisplayStreamStatus {
    DisplayStreamStatus {
        source_id: stream.pipewire_serial.map_or_else(
            || format!("display-node:{}", stream.node_id),
            |serial| format!("display:{serial}"),
        ),
        node_id: stream.node_id,
        position: stream.position,
        size: stream.size,
    }
}

fn role_name(role: AudioRole) -> &'static str {
    match role {
        AudioRole::Microphone => "microphone",
        AudioRole::SystemAudio => "systemAudio",
    }
}

fn role_from_name(role: &str) -> Result<AudioRole, String> {
    match role {
        "microphone" => Ok(AudioRole::Microphone),
        "systemAudio" => Ok(AudioRole::SystemAudio),
        _ => Err("Audio role must be microphone or systemAudio.".into()),
    }
}

fn status_from_lifecycle(lifecycle: &Lifecycle) -> LinuxCaptureStatus {
    let (state, portal_consent, display_streams, active_audio, evidence_pipeline, recording_ready) =
        match lifecycle {
            Lifecycle::Idle => (
                "idle",
                "not_requested",
                Vec::new(),
                Vec::new(),
                "not_connected",
                false,
            ),
            Lifecycle::Starting => (
                "starting",
                "pending",
                Vec::new(),
                Vec::new(),
                "not_connected",
                false,
            ),
            Lifecycle::Recording(snapshot) => (
                "recording",
                snapshot.portal_consent,
                snapshot.display_streams.clone(),
                snapshot.active_audio.clone(),
                "libavcodec-libavformat-fmp4-v1",
                true,
            ),
            Lifecycle::Running(session) => (
                "raw_capture_only",
                session.display.portal_consent_status(),
                session
                    .display
                    .streams()
                    .iter()
                    .map(display_status)
                    .collect(),
                session
                    .audio
                    .iter()
                    .map(|(device_id, active)| ActiveAudioStatus {
                        source_id: linux_capture_runtime::audio_source_id(device_id, active.role),
                        device_id: device_id.clone(),
                        label: active.device.label.clone(),
                        role: role_name(active.role),
                        dropped_callbacks: active.capture.dropped_callbacks(),
                    })
                    .collect(),
                "not_connected",
                false,
            ),
        };
    LinuxCaptureStatus {
        state,
        portal_consent,
        camera_device_id: match lifecycle {
            Lifecycle::Recording(snapshot) => snapshot.camera_device_id.clone(),
            _ => None,
        },
        cameras: match lifecycle {
            Lifecycle::Recording(snapshot) => snapshot.cameras.clone(),
            _ => Vec::new(),
        },
        display_streams,
        active_audio,
        camera_capture: if matches!(lifecycle, Lifecycle::Recording(_)) {
            "recording"
        } else {
            "not_connected"
        },
        evidence_pipeline,
        recording_ready,
        blockers: vec![
            "Linux evidence recording requires libavcodec to provide H.264 and AAC encoders.",
            "Camera portal selection and ingest require packaged Linux device qualification.",
        ],
    }
}

fn reset_linux_gaze_state(state: &LinuxCaptureState) {
    if let Ok(mut gaze) = state.3.lock() {
        gaze.session_id = None;
        gaze.display_id = None;
        gaze.display_streams.clear();
        gaze.calibration = None;
        gaze.collector = None;
        gaze.target_started = None;
        gaze.original_window_geometry = None;
        gaze.status = "uncalibrated".into();
        gaze.message = None;
    }
}

/// Enumerate native PipeWire input devices with roles derived from the
/// graph. PCM loopback monitors are listed separately from microphones.
#[command]
pub fn linux_audio_devices() -> Result<Vec<AudioDeviceStatus>, String> {
    enumerate_audio_devices()
        .map(|devices| {
            devices
                .into_iter()
                .map(|device| AudioDeviceStatus {
                    id: device.id,
                    label: device.label,
                    role: device.role.map(role_name),
                    default_monitor: device.default_monitor,
                })
                .collect()
        })
        .map_err(|error| error.to_string())
}

/// List cameras visible only after the XDG camera portal grants a PipeWire
/// remote. IDs are local node names used for a fresh lookup when recording.
#[command]
pub async fn linux_camera_devices() -> Result<Vec<CameraDeviceStatus>, String> {
    let mut portal =
        match tokio::time::timeout(PORTAL_DEADLINE, PortalCameraSession::request_access())
            .await
            .map_err(|_| "The desktop camera consent request timed out.".to_owned())?
        {
            Ok(portal) => portal,
            Err(proctoring_linux_capture::CaptureError::SourceUnavailable(_)) => return Ok(vec![]),
            Err(error) => return Err(error.to_string()),
        };
    let remote = portal
        .take_pipewire_remote()
        .map_err(|error| error.to_string())?;
    let devices = tauri::async_runtime::spawn_blocking(move || {
        VideoCapture::enumerate_camera_devices(remote)
    })
    .await
    .map_err(|error| format!("camera discovery worker failed: {error}"))?
    .map_err(|error| error.to_string())?;
    Ok(devices
        .into_iter()
        .map(|device| CameraDeviceStatus {
            id: device.id,
            label: device.label,
        })
        .collect())
}

/// List active X11 RandR monitors for optional participant selection. The
/// recording command currently selects all active monitors by default.
#[command]
pub fn linux_list_x11_displays() -> Result<Vec<X11DisplayStatus>, String> {
    enumerate_x11_displays()
        .map(|displays| displays.into_iter().map(x11_display_status).collect())
        .map_err(|error| error.to_string())
}

fn x11_display_status(display: X11Display) -> X11DisplayStatus {
    X11DisplayStatus {
        id: display.id,
        label: display.label,
        position: display.position,
        size: display.size,
    }
}

/// Start a durable Linux recording. Wayland display selection is delegated to
/// the XDG ScreenCast portal. X11 captures all active RandR monitors through
/// the authenticated desktop session. Audio device/role pairs are explicitly
/// selected by the UI and are never inferred from labels.
#[command]
pub async fn linux_start_recording(
    app: AppHandle,
    capture_state: State<'_, LinuxCaptureState>,
    desktop: State<'_, DesktopState>,
    session_id: String,
    audio_sources: Vec<AudioSelection>,
    camera_device_id: Option<String>,
    camera_device_ids: Option<Vec<String>>,
    reviewer_live: Option<bool>,
    expected_policy: Option<crate::live_policy::RecordingPolicy>,
) -> Result<LinuxCaptureStatus, ParticipantError> {
    if crate::installation::machine_mode() {
        return Err("Start managed recording through the local control service.".into());
    }
    start_durable(
        app,
        capture_state,
        desktop,
        session_id,
        audio_sources,
        camera_device_id,
        camera_device_ids,
        reviewer_live,
        expected_policy,
    )
    .await
}

pub(crate) async fn start_durable(
    app: AppHandle,
    capture_state: State<'_, LinuxCaptureState>,
    desktop: State<'_, DesktopState>,
    session_id: String,
    audio_sources: Vec<AudioSelection>,
    camera_device_id: Option<String>,
    camera_device_ids: Option<Vec<String>>,
    reviewer_live: Option<bool>,
    expected_policy: Option<crate::live_policy::RecordingPolicy>,
) -> Result<LinuxCaptureStatus, ParticipantError> {
    reap_finished_recording(&capture_state)?;
    let session_id =
        Uuid::parse_str(&session_id).map_err(|_| "Session identifier is invalid.".to_owned())?;
    let capture_all = camera_device_ids.is_some();
    let _transition = crate::recording_start_guard(&app, session_id)?;
    let live_settings = crate::live_policy::check_start(
        session_id,
        capture_all,
        reviewer_live == Some(true),
        expected_policy.as_ref(),
    )
    .await?;
    let mut camera_ids =
        camera_device_ids.unwrap_or_else(|| camera_device_id.into_iter().collect());
    let unique_cameras = camera_ids.iter().collect::<std::collections::HashSet<_>>();
    if camera_ids.len() > 16
        || unique_cameras.len() != camera_ids.len()
        || camera_ids
            .iter()
            .any(|id| id.trim().is_empty() || id.len() > 256)
    {
        return Err(ParticipantError::new(
            FailureReason::DevicesChanged,
            "Refresh the available cameras before starting recording.",
        ));
    }
    if audio_sources.len() > 32 {
        return Err("Recording supports up to 32 total sources.".into());
    }
    let mut selected = Vec::with_capacity(audio_sources.len());
    let mut devices = std::collections::HashSet::new();
    let mut roles = std::collections::HashSet::new();
    for selection in audio_sources {
        let role = role_from_name(&selection.role)?;
        if selection.device_id.trim().is_empty() || !devices.insert(selection.device_id.clone()) {
            return Err("Audio device selections must be nonempty and unique.".into());
        }
        if (!capture_all || role == AudioRole::SystemAudio) && !roles.insert(role_name(role)) {
            return Err("Select at most one device for each audio role.".into());
        }
        selected.push((selection.device_id, role));
    }
    let microphones = selected
        .iter()
        .filter(|(_, role)| *role == AudioRole::Microphone)
        .count();
    // Display selection happens in the portal below and is checked there.
    let rules = live_settings.policy.device_policy;
    if (rules.require_camera && camera_ids.is_empty())
        || (rules.require_microphone && microphones == 0)
    {
        return Err(
            "Refresh the required cameras and microphones before starting recording.".into(),
        );
    }
    let mut skipped = Vec::new();
    if capture_all {
        if !rules.strict || camera_ids.is_empty() {
            let inventory = linux_camera_devices().await?;
            let available = inventory
                .iter()
                .map(|d| d.id.as_str())
                .collect::<std::collections::HashSet<_>>();
            skipped.extend(crate::live_policy::reconcile_inputs(
                "camera",
                camera_ids.iter().map(String::as_str),
                available.iter().copied(),
                rules.require_camera,
                rules.strict,
            )?);
            camera_ids.retain(|id| available.contains(id.as_str()));
        }
        let discovered = enumerate_audio_devices().map_err(|error| error.to_string())?;
        let available = discovered
            .iter()
            .filter(|device| device.role == Some(AudioRole::Microphone))
            .map(|device| device.id.as_str())
            .collect::<std::collections::HashSet<_>>();
        skipped.extend(crate::live_policy::reconcile_inputs(
            "microphone",
            selected
                .iter()
                .filter(|(_, role)| *role == AudioRole::Microphone)
                .map(|(id, _)| id.as_str()),
            available.iter().copied(),
            rules.require_microphone,
            rules.strict,
        )?);
        selected
            .retain(|(id, role)| *role != AudioRole::Microphone || available.contains(id.as_str()));
    }

    let recording_deadline = {
        let journal = desktop
            .journal
            .lock()
            .map_err(|_| "local journal lock unavailable")?;
        let local = journal
            .local_sessions()
            .map_err(|error| error.to_string())?
            .into_iter()
            .find(|session| session.id == session_id.to_string())
            .ok_or_else(|| "Session is not present in the local journal.".to_owned())?;
        if local.status != "admitted" {
            return Err("Recording can start only for an admitted session.".into());
        }
        if local.recording_deadline <= unix_time()? {
            return Err(ParticipantError::new(
                FailureReason::RecordingWindowExpired,
                "The admitted session recording deadline has passed.",
            ));
        }
        local.recording_deadline
    };
    let (process_risk_policy, process_risk_unavailable_reason) =
        match crate::auth::cached_session_process_risk_policy(session_id) {
            Ok(Some(policy)) => (Some(policy), None),
            Ok(None) => match crate::auth::fetch_session_capabilities(session_id).await {
                Ok(capabilities) if capabilities.session_id == session_id => {
                    match capabilities.process_risk_policy {
                        Some(policy) => (Some(policy), None),
                        None => (
                            None,
                            Some("host process-risk policy is not authorized or configured".into()),
                        ),
                    }
                }
                Ok(_) => (
                    None,
                    Some("proctoring API returned capabilities for a different session".into()),
                ),
                Err(_) => (
                    None,
                    Some("session-bound host process-risk policy could not be fetched".into()),
                ),
            },
            Err(_) => (
                None,
                Some("cached host process-risk policy is invalid".into()),
            ),
        };
    {
        let mut lifecycle = capture_state
            .0
            .lock()
            .map_err(|_| "Linux capture state is unavailable.")?;
        match &*lifecycle {
            Lifecycle::Idle => *lifecycle = Lifecycle::Starting,
            Lifecycle::Starting => {
                return Err("A desktop capture permission request is already pending.".into());
            }
            Lifecycle::Running(_) => {
                return Err("Stop raw diagnostics before starting a recording.".into());
            }
            Lifecycle::Recording(_) => return Err("A recording is already active.".into()),
        }
    }

    let session_root = match crate::installation_root(&app) {
        Ok(path) => path.join("evidence"),
        Err(error) => {
            set_lifecycle_idle(&capture_state)?;
            return Err(error.to_string().into());
        }
    };
    let journal = Arc::clone(&desktop.journal);
    let recovery_journal = Arc::clone(&journal);
    let recovery_root = session_root.clone();
    let recovery_result = tauri::async_runtime::spawn_blocking(move || {
        LinuxEvidenceRecorder::reconcile_session_staging(
            session_id,
            recording_deadline,
            &recovery_root,
            &recovery_journal,
        )
    })
    .await;
    let timeline_offset_ns = match recovery_result {
        Ok(result) => result,
        Err(error) => {
            set_lifecycle_idle(&capture_state)?;
            return Err(format!("Linux evidence recovery worker failed: {error}").into());
        }
    };
    let timeline_offset_ns = match timeline_offset_ns {
        Ok(offset) => offset,
        Err(error) => {
            set_lifecycle_idle(&capture_state)?;
            return Err(error.into());
        }
    };

    let mut session = match start_display_capture(timeline_offset_ns).await {
        Ok(session) => session,
        Err(error) => {
            set_lifecycle_idle(&capture_state)?;
            return Err(error.into());
        }
    };
    if capture_all && matches!(&session.display, LinuxDisplaySession::Wayland(_)) {
        let granted = session.display.streams().len();
        let expected = app
            .available_monitors()
            .ok()
            .map(|monitors| monitors.len())
            .filter(|count| *count > 0);
        if expected != Some(granted) {
            drop(session);
            set_lifecycle_idle(&capture_state)?;
            return Err(ParticipantError::new(
                FailureReason::DevicesChanged,
                match expected {
                    Some(expected) => format!("The desktop granted {granted} of {expected} displays. Select every display in the system dialog."),
                    None => "Could not verify that the desktop granted all displays. Check system screen recording permissions and try again.".into(),
                },
            ));
        }
    }
    if crate::installation::machine_mode() {
        if let LinuxDisplaySession::Wayland(display) = &session.display {
            if let Some(token) = display.restore_token() {
                if crate::auth::write_keyring_entry("managed-screen-grant", token).is_err() {
                    tracing::warn!("Could not store renewed screen permission");
                }
            }
        }
    }
    let cameras = camera_ids
        .into_iter()
        .map(|id| RecordedCameraStatus {
            source_id: if capture_all {
                crate::capture::device_source_id("camera", &id)
            } else {
                "camera:primary".into()
            },
            id,
        })
        .collect::<Vec<_>>();
    if let Some(primary) = cameras.first() {
        let mut camera_portal = match tokio::time::timeout(
            PORTAL_DEADLINE,
            PortalCameraSession::request_access(),
        )
        .await
        {
            Ok(Ok(portal)) => portal,
            Ok(Err(error)) => {
                drop(session);
                set_lifecycle_idle(&capture_state)?;
                return Err(format!("Could not authorize camera capture: {error}").into());
            }
            Err(_) => {
                drop(session);
                set_lifecycle_idle(&capture_state)?;
                return Err("The desktop camera consent request timed out.".into());
            }
        };
        let camera_remote = match camera_portal.take_pipewire_remote() {
            Ok(remote) => remote,
            Err(error) => {
                drop(camera_portal);
                drop(session);
                set_lifecycle_idle(&capture_state)?;
                return Err(error.to_string().into());
            }
        };
        let camera_sources = cameras
            .iter()
            .map(|device| (device.id.clone(), device.source_id.clone()))
            .collect();
        let primary_camera = primary.id.clone();
        let camera_clock = session.clock.clone();
        let camera_attempt = tauri::async_runtime::spawn_blocking(move || {
            if capture_all {
                VideoCapture::start_all_cameras(camera_remote, camera_sources, camera_clock)
            } else {
                VideoCapture::start_camera(camera_remote, primary_camera, camera_clock)
            }
        })
        .await;
        let camera = match camera_attempt {
            Ok(Ok(camera)) => camera,
            Ok(Err(error)) => {
                drop(camera_portal);
                drop(session);
                set_lifecycle_idle(&capture_state)?;
                return Err(format!("Could not start camera capture: {error}").into());
            }
            Err(error) => {
                drop(camera_portal);
                drop(session);
                set_lifecycle_idle(&capture_state)?;
                return Err(format!("camera capture worker failed during startup: {error}").into());
            }
        };
        session.camera_portal = Some(camera_portal);
        session.camera = Some(camera);
        session.primary_camera = primary.source_id.clone();
        session.camera_sources = cameras
            .iter()
            .map(|camera| camera.source_id.clone())
            .collect();
    }
    for (device_id, role) in &selected {
        let id = device_id.clone();
        let role = *role;
        let clock = session.clock.clone();
        let started = tauri::async_runtime::spawn_blocking(move || {
            let device = enumerate_audio_devices()
                .map_err(|error| error.to_string())?
                .into_iter()
                .find(|device| device.id == id)
                .ok_or_else(|| "The selected audio device is no longer available.".to_owned())?;
            let capture =
                AudioCapture::start(&device.id, role, clock).map_err(|error| error.to_string())?;
            Ok::<_, String>((device, capture))
        })
        .await
        .map_err(|error| format!("audio capture worker failed during startup: {error}"));
        let started = match started {
            Ok(Ok(started)) => started,
            Ok(Err(error)) => {
                drop(session);
                set_lifecycle_idle(&capture_state)?;
                return Err(error.into());
            }
            Err(error) => {
                drop(session);
                set_lifecycle_idle(&capture_state)?;
                return Err(error.into());
            }
        };
        session.audio.insert(
            device_id.clone(),
            ActiveAudio {
                device: started.0,
                role,
                capture: started.1,
            },
        );
    }

    let display_source_ids = session
        .display
        .streams()
        .iter()
        .map(|stream| {
            stream.pipewire_serial.map_or_else(
                || format!("display-node:{}", stream.node_id),
                |serial| format!("display:{serial}"),
            )
        })
        .collect::<Vec<_>>();
    let mut display_source_ids = display_source_ids;
    if display_source_ids.is_empty() {
        drop(session);
        set_lifecycle_idle(&capture_state)?;
        return Err("The desktop capture backend did not select any display sources.".into());
    }
    display_source_ids.extend(cameras.iter().map(|camera| camera.source_id.clone()));
    if display_source_ids.len() + selected.len() > 32 {
        drop(session);
        set_lifecycle_idle(&capture_state)?;
        return Err("Recording supports up to 32 simultaneous sources.".into());
    }
    let audio_for_event = selected.clone();
    let started_at_ns = session.clock.now_ns();
    let recorder_result = tauri::async_runtime::spawn_blocking(move || {
        crate::live_policy::report_skipped(&journal, session_id, &skipped)?;
        let mut recorder = LinuxEvidenceRecorder::new(
            session_id,
            0, // Native monotonic timestamps already carry the session timeline offset.
            recording_deadline,
            session_root,
            journal,
        )?;
        recorder.mark_started(&audio_for_event, &display_source_ids, started_at_ns)?;
        Ok::<_, String>(recorder)
    })
    .await
    .map_err(|error| format!("Linux recorder initialization worker failed: {error}"));
    let mut recorder = match recorder_result {
        Ok(Ok(recorder)) => recorder,
        Ok(Err(error)) => {
            drop(session);
            set_lifecycle_idle(&capture_state)?;
            return Err(error.into());
        }
        Err(error) => {
            drop(session);
            set_lifecycle_idle(&capture_state)?;
            return Err(error.into());
        }
    };

    let capture_snapshot = RecordingCaptureSnapshot {
        session_id: Some(session_id),
        camera_active: !cameras.is_empty(),
        camera_device_id: cameras.first().map(|device| device.id.clone()),
        cameras,
        portal_consent: session.display.portal_consent_status(),
        display_streams: session
            .display
            .streams()
            .iter()
            .map(display_status)
            .collect(),
        active_audio: selected
            .iter()
            .filter_map(|(device_id, _)| {
                let active = session.audio.get(device_id)?;
                Some(ActiveAudioStatus {
                    source_id: linux_capture_runtime::audio_source_id(device_id, active.role),
                    device_id: device_id.clone(),
                    label: active.device.label.clone(),
                    role: role_name(active.role),
                    dropped_callbacks: active.capture.dropped_callbacks(),
                })
            })
            .collect(),
    };
    let initial_gaze_display = capture_snapshot
        .display_streams
        .first()
        .map(|display| display.source_id.clone());
    let initial_calibration = initial_gaze_display.as_deref().and_then(|display_id| {
        crate::auth::cached_gaze_calibration(session_id, display_id)
            .ok()
            .flatten()
    });
    if let Ok(mut gaze) = capture_state.3.lock() {
        gaze.session_id = Some(session_id);
        gaze.display_streams = capture_snapshot.display_streams.clone();
        gaze.display_id = initial_gaze_display;
        gaze.calibration = initial_calibration;
        gaze.collector = None;
        gaze.target_started = None;
        gaze.status = if gaze.calibration.is_some() {
            "calibrated".into()
        } else {
            "uncalibrated".into()
        };
        gaze.message = Some(if gaze.calibration.is_some() {
            "Restored this session's gaze calibration for the selected display.".into()
        } else {
            "Calibrate gaze during this recording to enable screen coordinates.".into()
        });
    }
    {
        let mut lifecycle = capture_state
            .0
            .lock()
            .map_err(|_| "Linux capture state is unavailable.")?;
        if !matches!(&*lifecycle, Lifecycle::Starting) {
            let _ = recorder.stop();
            drop(session);
            reset_linux_gaze_state(&capture_state);
            return Err(
                "Recording start was cancelled while capture permissions were opening.".into(),
            );
        }
        *lifecycle = Lifecycle::Recording(capture_snapshot);
    }

    let initial_status = recorder.status();
    let recording_id = initial_status
        .recording_id
        .clone()
        .ok_or("Recording identity is unavailable.")?;
    let status = Arc::new(Mutex::new(initial_status));
    let (stop_tx, stop_rx) = mpsc::channel();
    {
        let mut tap = capture_state
            .2
            .lock()
            .map_err(|_| "Linux live frame tap is unavailable.")?;
        *tap = Some(LiveFrameTap {
            session_id,
            recording_id: recording_id.clone(),
            displays: session
                .display
                .streams()
                .iter()
                .map(|stream| display_status(stream).source_id)
                .collect(),
            subscribers: Vec::new(),
            active: Arc::new(AtomicBool::new(true)),
        });
    }
    let lifecycle = Arc::clone(&capture_state.0);
    let status_for_worker = Arc::clone(&status);
    let live_frame_tap = Arc::clone(&capture_state.2);
    let live_audio_tap = Arc::clone(&capture_state.4);
    {
        let mut tap = live_audio_tap
            .lock()
            .map_err(|_| "Linux live audio tap is unavailable.")?;
        *tap = Some(LiveAudioTap {
            session_id,
            recording_id: recording_id.clone(),
            subscribers: Vec::new(),
            active: Arc::new(AtomicBool::new(true)),
        });
    }
    let live_camera_tap = Arc::clone(&capture_state.5);
    {
        let mut tap = live_camera_tap
            .lock()
            .map_err(|_| "Linux live camera tap is unavailable.")?;
        *tap = Some(LiveCameraTap {
            session_id,
            recording_id: recording_id.clone(),
            subscribers: Vec::new(),
            active: Arc::new(AtomicBool::new(true)),
        });
    }
    let reviewer = app
        .state::<crate::reviewer_live::ReviewerLive>()
        .inner()
        .clone();
    let reviewer_feed = reviewer.clone();
    let reviewer_id = recording_id.clone();
    let analysis_journal = Arc::clone(&desktop.journal);
    let preview = desktop.preview.clone();
    let process_risk_unavailable_reason = process_risk_unavailable_reason;
    let process_risk_policy = process_risk_policy;
    let gaze_calibration = Arc::clone(&capture_state.3);
    let audio_device_ids = selected
        .iter()
        .map(|(id, _)| id.clone())
        .collect::<Vec<_>>();
    let worker = match thread::Builder::new()
        .name("proctoring-linux-recorder".into())
        .spawn(move || {
            recording_worker(
                session,
                recorder,
                session_id,
                recording_id,
                preview,
                reviewer_feed,
                analysis_journal,
                audio_device_ids,
                live_frame_tap,
                live_audio_tap,
                live_camera_tap,
                stop_rx,
                lifecycle,
                status_for_worker,
                process_risk_policy,
                process_risk_unavailable_reason,
                gaze_calibration,
            );
        }) {
        Ok(worker) => worker,
        Err(error) => {
            if let Ok(mut tap) = capture_state.2.lock() {
                if tap.as_ref().is_some_and(|tap| tap.session_id == session_id) {
                    *tap = None;
                }
            }
            if let Ok(mut tap) = capture_state.4.lock() {
                if tap.as_ref().is_some_and(|tap| tap.session_id == session_id) {
                    *tap = None;
                }
            }
            if let Ok(mut tap) = capture_state.5.lock() {
                if tap.as_ref().is_some_and(|tap| tap.session_id == session_id) {
                    *tap = None;
                }
            }
            reset_linux_gaze_state(&capture_state);
            set_lifecycle_idle(&capture_state)?;
            return Err(format!("could not start Linux recording worker: {error}").into());
        }
    };
    {
        let mut control = capture_state
            .1
            .lock()
            .map_err(|_| "Linux recording state is unavailable.")?;
        control.task = Some(RecordingTask {
            stop: stop_tx,
            status: Arc::clone(&status),
            worker: Some(worker),
        });
    }
    let snapshot = {
        let lifecycle = capture_state
            .0
            .lock()
            .map_err(|_| "Linux capture state is unavailable.")?;
        status_from_lifecycle(&lifecycle)
    };
    if capture_all && snapshot.state == "recording" {
        use crate::reviewer_live::Source;
        use proctoring_contracts::LiveMediaSource as Kind;
        let sources = snapshot
            .display_streams
            .iter()
            .map(|device| Source {
                id: device.source_id.clone(),
                kind: Kind::ScreenShare,
            })
            .chain(snapshot.cameras.iter().map(|device| Source {
                id: device.source_id.clone(),
                kind: Kind::Camera,
            }))
            .chain(snapshot.active_audio.iter().map(|device| Source {
                id: device.source_id.clone(),
                kind: if device.role == "microphone" {
                    Kind::Microphone
                } else {
                    Kind::SystemAudio
                },
            }))
            .collect();
        reviewer.arm(app, session_id, reviewer_id, sources, live_settings);
    }
    Ok(snapshot)
}

/// Read the latest recorder status without exposing media payloads.
#[command]
pub fn linux_recording_status(
    state: State<'_, LinuxCaptureState>,
) -> Result<LinuxRecorderStatus, String> {
    let control = state
        .1
        .lock()
        .map_err(|_| "Linux recording state is unavailable.")?;
    if let Some(task) = &control.task {
        return task
            .status
            .lock()
            .map(|status| status.clone())
            .map_err(|_| "Linux recorder status is unavailable.".into());
    }
    Ok(control.last_status.clone())
}

#[command]
pub fn linux_gaze_calibration_status(
    state: State<'_, LinuxCaptureState>,
) -> Result<LinuxGazeCalibrationStatus, String> {
    state
        .3
        .lock()
        .map(|gaze| gaze.status_snapshot())
        .map_err(|_| "Linux gaze calibration state is unavailable.".into())
}

#[command]
pub fn linux_gaze_calibration_start(
    window: Window,
    state: State<'_, LinuxCaptureState>,
    session_id: String,
    display_id: String,
) -> Result<LinuxGazeCalibrationStatus, String> {
    MediaPipeGazeBackend::require_available()
        .map_err(|reason| format!("Gaze calibration is unavailable: {reason}"))?;
    let session_uuid =
        Uuid::parse_str(&session_id).map_err(|_| "Session identifier is invalid.".to_owned())?;
    let display = {
        let lifecycle = state
            .0
            .lock()
            .map_err(|_| "Linux capture state is unavailable.")?;
        let Lifecycle::Recording(snapshot) = &*lifecycle else {
            return Err("Gaze calibration requires an active Linux recording.".into());
        };
        if snapshot.session_id != Some(session_uuid) {
            return Err("Gaze calibration requires the matching active recording.".into());
        }
        snapshot
            .display_streams
            .iter()
            .find(|display| display.source_id == display_id)
            .cloned()
            .ok_or_else(|| "The selected gaze display is not part of this recording.".to_owned())?
    };
    let (x, y) = display.position.ok_or_else(|| {
        "The desktop portal did not provide a position for the selected gaze display.".to_owned()
    })?;
    let (width, height) = display.size.ok_or_else(|| {
        "The desktop portal did not provide a size for the selected gaze display.".to_owned()
    })?;
    if width <= 0 || height <= 0 {
        return Err("The selected gaze display has invalid dimensions.".into());
    }
    {
        let gaze = state
            .3
            .lock()
            .map_err(|_| "Linux gaze calibration state is unavailable.")?;
        if gaze.session_id != Some(session_uuid)
            || !gaze
                .display_streams
                .iter()
                .any(|stream| stream.source_id == display_id)
        {
            return Err("Gaze calibration is not bound to this session and display.".into());
        }
        if gaze.status == "calibrating" {
            return Err("Gaze calibration is already running.".into());
        }
    }
    let original_position = window
        .outer_position()
        .map_err(|_| "Could not read the current calibration window position.")?;
    let original_size = window
        .outer_size()
        .map_err(|_| "Could not read the current calibration window size.")?;
    if window
        .set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(
            x, y,
        )))
        .is_err()
    {
        let _ = restore_linux_calibration_window(&window, Some((original_position, original_size)));
        return Err("The desktop compositor could not position the gaze window.".into());
    }
    if window
        .set_size(tauri::Size::Physical(tauri::PhysicalSize::new(
            width as u32,
            height as u32,
        )))
        .is_err()
    {
        let _ = restore_linux_calibration_window(&window, Some((original_position, original_size)));
        return Err("Could not size the gaze window for the selected display.".into());
    }
    if window.set_fullscreen(true).is_err() {
        let _ = restore_linux_calibration_window(&window, Some((original_position, original_size)));
        return Err("Could not enter fullscreen gaze calibration.".into());
    }

    let mut gaze = match state.3.lock() {
        Ok(gaze) => gaze,
        Err(_) => {
            let _ =
                restore_linux_calibration_window(&window, Some((original_position, original_size)));
            return Err("Linux gaze calibration state is unavailable.".into());
        }
    };
    if gaze.session_id != Some(session_uuid)
        || !gaze
            .display_streams
            .iter()
            .any(|stream| stream.source_id == display_id)
    {
        drop(gaze);
        restore_linux_calibration_window(&window, Some((original_position, original_size)))?;
        return Err("The active recording changed while gaze calibration was starting.".into());
    }
    if gaze.status == "calibrating" {
        drop(gaze);
        restore_linux_calibration_window(&window, Some((original_position, original_size)))?;
        return Err("Gaze calibration is already running.".into());
    }
    gaze.display_id = Some(display_id.clone());
    gaze.calibration = crate::auth::cached_gaze_calibration(session_uuid, &display_id)
        .ok()
        .flatten();
    gaze.collector = Some(GazeCalibrationCollector::default());
    gaze.original_window_geometry = Some((original_position, original_size));
    gaze.status = "calibrating".into();
    gaze.target_started = Some(std::time::Instant::now());
    gaze.message = Some(
        "Look at each target as it appears. Three confident camera samples are required per target."
            .into(),
    );
    Ok(gaze.status_snapshot())
}

#[command]
pub fn linux_gaze_calibration_cancel(
    window: Window,
    state: State<'_, LinuxCaptureState>,
) -> Result<LinuxGazeCalibrationStatus, String> {
    let mut gaze = state
        .3
        .lock()
        .map_err(|_| "Linux gaze calibration state is unavailable.")?;
    if let (Some(session_id), Some(display_id)) = (gaze.session_id, gaze.display_id.as_deref()) {
        gaze.calibration = crate::auth::cached_gaze_calibration(session_id, display_id)
            .ok()
            .flatten();
    }
    gaze.collector = None;
    gaze.target_started = None;
    gaze.status = if gaze.calibration.is_some() {
        "calibrated".into()
    } else {
        "uncalibrated".into()
    };
    gaze.message = Some(
        "Calibration canceled. Only a previously saved calibration can provide screen coordinates."
            .into(),
    );
    let snapshot = gaze.status_snapshot();
    let original_geometry = gaze.original_window_geometry.take();
    drop(gaze);
    restore_linux_calibration_window(&window, original_geometry)?;
    Ok(snapshot)
}

#[command]
pub fn linux_gaze_calibration_close(
    window: Window,
    state: State<'_, LinuxCaptureState>,
) -> Result<LinuxGazeCalibrationStatus, String> {
    let original_geometry = state
        .3
        .lock()
        .map_err(|_| "Linux gaze calibration state is unavailable.")?
        .original_window_geometry
        .take();
    restore_linux_calibration_window(&window, original_geometry)?;
    linux_gaze_calibration_status(state)
}

fn restore_linux_calibration_window(
    window: &Window,
    original_geometry: Option<(tauri::PhysicalPosition<i32>, tauri::PhysicalSize<u32>)>,
) -> Result<(), String> {
    let Some((position, size)) = original_geometry else {
        return Ok(());
    };
    window
        .set_fullscreen(false)
        .map_err(|_| "Could not exit fullscreen gaze calibration.".to_owned())?;
    let size_result = window.set_size(tauri::Size::Physical(size));
    let position_result = window.set_position(tauri::Position::Physical(position));
    if size_result.is_err() || position_result.is_err() {
        return Err("Could not restore the window position and size after calibration.".into());
    }
    Ok(())
}

/// Stop native acquisition, drain the post-stop bounded queues into the local
/// recorder, finalize segments and return its durable status.
#[command]
pub async fn linux_stop_recording(
    window: Window,
    state: State<'_, LinuxCaptureState>,
    recording_id: String,
) -> Result<LinuxRecorderStatus, ParticipantError> {
    let mut task = {
        let mut control = state
            .1
            .lock()
            .map_err(|_| "Linux recording state is unavailable.")?;
        let status = control
            .task
            .as_ref()
            .ok_or("There is no active recording.")?
            .status
            .lock()
            .map_err(|_| "Linux recorder status is unavailable.")?;
        if status.recording_id.as_deref() != Some(recording_id.as_str()) {
            return Err(ParticipantError::new(
                FailureReason::RecordingChanged,
                "The recording changed before it could be stopped.",
            ));
        }
        drop(status);
        control.task.take()
    };
    let Some(mut task) = task.take() else {
        finish_linux_gaze_recording(&window, &state)?;
        return Ok(linux_recording_status(state)?);
    };
    window
        .state::<crate::reviewer_live::ReviewerLive>()
        .stop_capture(&recording_id);
    let _ = task.stop.send(());
    let worker = task.worker.take();
    let worker_panicked = tauri::async_runtime::spawn_blocking(move || {
        worker.is_some_and(|worker| worker.join().is_err())
    })
    .await
    .map_err(|error| format!("Linux stop wait failed: {error}"))?;
    finish_linux_gaze_recording(&window, &state)?;
    if worker_panicked {
        mark_recording_worker_failed(
            &state,
            &task.status,
            "Linux recording worker panicked; preserved evidence requires reconciliation.",
        );
        return Err(
            "Linux recording worker panicked; preserved evidence requires reconciliation.".into(),
        );
    }
    let status = task
        .status
        .lock()
        .map_err(|_| "Linux recorder status is unavailable.")?
        .clone();
    state
        .1
        .lock()
        .map_err(|_| "Linux recording state is unavailable.")?
        .last_status = status.clone();
    Ok(status)
}

fn finish_linux_gaze_recording(
    window: &Window,
    state: &State<'_, LinuxCaptureState>,
) -> Result<(), String> {
    let original_geometry = {
        let mut gaze = state
            .3
            .lock()
            .map_err(|_| "Linux gaze calibration state is unavailable.")?;
        gaze.session_id = None;
        gaze.display_id = None;
        gaze.display_streams.clear();
        gaze.calibration = None;
        gaze.collector = None;
        gaze.target_started = None;
        gaze.status = "uncalibrated".into();
        gaze.message = Some("The recording has stopped.".into());
        gaze.original_window_geometry.take()
    };
    restore_linux_calibration_window(window, original_geometry)
}

fn recording_worker(
    mut session: LinuxCaptureSession,
    mut recorder: LinuxEvidenceRecorder,
    session_id: Uuid,
    recording_id: String,
    preview: crate::recording_preview::PreviewBuffer,
    reviewer: crate::reviewer_live::ReviewerLive,
    analysis_journal: Arc<Mutex<Journal>>,
    audio_device_ids: Vec<String>,
    live_frames: Arc<Mutex<Option<LiveFrameTap>>>,
    live_audio: Arc<Mutex<Option<LiveAudioTap>>>,
    live_camera: Arc<Mutex<Option<LiveCameraTap>>>,
    stop: mpsc::Receiver<()>,
    lifecycle: Arc<Mutex<Lifecycle>>,
    status: Arc<Mutex<LinuxRecorderStatus>>,
    process_risk_policy: Option<ProcessRiskPolicySpec>,
    process_risk_unavailable_reason: Option<String>,
    gaze_calibration: Arc<Mutex<LinuxGazeCalibration>>,
) {
    let activity_clock = session.clock.clone();
    let capture_origin_ns = activity_clock.now_ns();
    let timeline_offset_ms = (capture_origin_ns / 1_000_000).min(i64::MAX as u64) as i64;
    let _monitor = crate::analysis_budget::Monitor::start(
        session_id,
        Arc::clone(&analysis_journal),
        timeline_offset_ms,
    );
    let mut input_activity = LinuxInputActivity::start(capture_origin_ns);
    let process_risk = LinuxProcessRiskWorker::start(
        session_id,
        Arc::clone(&analysis_journal),
        timeline_offset_ms,
        capture_origin_ns,
        process_risk_policy,
        process_risk_unavailable_reason,
    );
    let primary_camera = session.primary_camera.clone();
    let mut gaze_analysis = (!primary_camera.is_empty()).then(|| {
        LinuxGazeAnalysisWorker::start(
            primary_camera.clone(),
            session_id,
            Arc::clone(&analysis_journal),
            timeline_offset_ms,
            capture_origin_ns,
            Arc::clone(&gaze_calibration),
        )
    });
    let mut last_gaze_sample_ns = None;
    let mut audio_detectors = HashMap::<String, AudioLevelDetector>::new();
    let mut ocr_sampler = LinuxOcrSampler::start(session_id, Arc::clone(&analysis_journal));
    let mut dropped_audio = session
        .audio
        .iter()
        .map(|(id, active)| (id.clone(), active.capture.dropped_callbacks()))
        .collect::<HashMap<_, _>>();
    let mut stop_requested = false;
    let mut deadline_reached = false;
    let mut failures = Vec::new();
    loop {
        if stop.try_recv().is_ok() {
            stop_requested = true;
            break;
        }

        let mut had_event = false;
        if let Ok(event) = session.video.recv_timeout(Duration::ZERO) {
            had_event = true;
            if let VideoEvent::Topology { streams } = &event {
                let displays = streams.iter().map(display_status).collect::<Vec<_>>();
                reviewer.update_displays(
                    &recording_id,
                    &displays
                        .iter()
                        .map(|source| source.source_id.clone())
                        .collect::<Vec<_>>(),
                );
                if let Ok(mut lifecycle) = lifecycle.lock() {
                    if let Lifecycle::Recording(snapshot) = &mut *lifecycle {
                        snapshot.display_streams = displays.clone();
                    }
                }
                if let Ok(mut tap) = live_frames.lock() {
                    if let Some(tap) = tap.as_mut() {
                        tap.displays = displays
                            .iter()
                            .map(|source| source.source_id.clone())
                            .collect();
                    }
                }
                if let Ok(mut gaze) = gaze_calibration.lock() {
                    gaze.display_streams = displays;
                }
            }
            publish_live_frame(&live_frames, &event);
            if let VideoEvent::Frame(frame) = &event {
                submit_preview(&preview, &recording_id, &frame.source_id, frame);
                if let Some(view) = live_video_view(frame) {
                    reviewer.video(&recording_id, &frame.source_id, view);
                }
                ocr_sampler.submit(frame);
            }
            if let Err(error) = recorder.push_video(event) {
                failures.push(error);
            }
        }
        if let (Some(camera), Some(gaze_analysis)) = (&session.camera, gaze_analysis.as_mut()) {
            if let Ok(event) = camera.recv_timeout(Duration::ZERO) {
                had_event = true;
                let unavailable = match &event {
                    VideoEvent::SourceInterrupted {
                        source_id,
                        timestamp_ns,
                        reason,
                    } if source_id == &primary_camera => Some((*timestamp_ns, reason.as_str())),
                    VideoEvent::SourceUnavailable { source_id, reason }
                        if source_id == &primary_camera =>
                    {
                        Some((session.clock.now_ns(), reason.as_str()))
                    }
                    VideoEvent::WorkerStopped { reason } => {
                        Some((session.clock.now_ns(), reason.as_str()))
                    }
                    _ => None,
                };
                publish_live_camera_frame(&live_camera, &event, &primary_camera);
                if let Some((timestamp_ns, reason)) = unavailable {
                    let observation =
                        unavailable_gaze_observation(&primary_camera, timestamp_ns, reason);
                    if let Err(error) = append_gaze_event(
                        &analysis_journal,
                        session_id,
                        (timestamp_ns / 1_000_000).min(i64::MAX as u64) as i64,
                        &observation,
                    ) {
                        failures.push(error);
                    }
                    mark_gaze_calibration_unavailable(&gaze_calibration, reason, true);
                }
                if let VideoEvent::Frame(frame) = &event {
                    submit_preview(&preview, &recording_id, &frame.source_id, frame);
                    if let Some(view) = live_video_view(frame) {
                        reviewer.video(&recording_id, &frame.source_id, view);
                    }
                    if frame.source_id == primary_camera {
                        let interval_ns = gaze_calibration
                            .lock()
                            .map(|state| {
                                if state.status == "calibrating" {
                                    GAZE_CALIBRATION_SAMPLE_INTERVAL_NS
                                } else {
                                    GAZE_SAMPLE_INTERVAL_NS
                                }
                            })
                            .unwrap_or(GAZE_SAMPLE_INTERVAL_NS);
                        let should_sample = last_gaze_sample_ns.is_none_or(|previous| {
                            frame.timestamp_ns.saturating_sub(previous) >= interval_ns
                        });
                        if should_sample && crate::analysis_budget::camera() {
                            last_gaze_sample_ns = Some(frame.timestamp_ns);
                            match downsample_camera_frame_bgr(frame) {
                                Ok(bgr) => {
                                    if let Err(sample) = gaze_analysis.submit(GazeSampleTask {
                                        timestamp_ns: frame.timestamp_ns,
                                        capture_offset_ms: (frame.timestamp_ns / 1_000_000)
                                            .min(i64::MAX as u64)
                                            as i64,
                                        bgr,
                                    }) {
                                        let observation = unavailable_gaze_observation(
                                            &primary_camera,
                                            sample.timestamp_ns,
                                            "Linux gaze analysis queue is full; sample was dropped",
                                        );
                                        if let Err(error) = append_gaze_event(
                                            &analysis_journal,
                                            session_id,
                                            sample.capture_offset_ms,
                                            &observation,
                                        ) {
                                            failures.push(error);
                                        }
                                        mark_gaze_calibration_unavailable(
                                            &gaze_calibration,
                                            "Gaze analysis queue is full; the sample was not used for calibration.",
                                            false,
                                        );
                                    }
                                }
                                Err(reason) => {
                                    let timestamp_ns = frame.timestamp_ns.max(1);
                                    let observation = unavailable_gaze_observation(
                                        &primary_camera,
                                        timestamp_ns,
                                        &reason,
                                    );
                                    if let Err(error) = append_gaze_event(
                                        &analysis_journal,
                                        session_id,
                                        (timestamp_ns / 1_000_000).min(i64::MAX as u64) as i64,
                                        &observation,
                                    ) {
                                        failures.push(error);
                                    }
                                    mark_gaze_calibration_unavailable(
                                        &gaze_calibration,
                                        &reason,
                                        true,
                                    );
                                }
                            }
                        }
                    }
                }
                let result = match event {
                    VideoEvent::WorkerStopped { reason } => {
                        let at = session.clock.now_ns();
                        let mut result = Ok(());
                        for source in &session.camera_sources {
                            if let Err(error) = recorder.note_unavailable(source, at, &reason) {
                                result = Err(error);
                            }
                        }
                        result
                    }
                    event => recorder.push_video(event),
                };
                if let Err(error) = result {
                    failures.push(error);
                }
            }
        }
        for device_id in &audio_device_ids {
            if let Some(active) = session.audio.get(device_id) {
                let dropped = active.capture.dropped_callbacks();
                let prior = dropped_audio.entry(device_id.clone()).or_default();
                if dropped > *prior {
                    let source_id = linux_capture_runtime::audio_source_id(device_id, active.role);
                    let timestamp = session.clock.now_ns();
                    let reason = format!("audio callback dropped {} block(s)", dropped - *prior);
                    let capture_result = recorder.note_unavailable(&source_id, timestamp, &reason);
                    let analysis_result = mark_audio_analysis_unavailable(
                        &analysis_journal,
                        &mut audio_detectors,
                        session_id,
                        &source_id,
                        timestamp,
                        timestamp.saturating_add(1),
                        &reason,
                    );
                    if let Err(error) = capture_result.and(analysis_result) {
                        failures.push(error);
                    }
                    *prior = dropped;
                }
                if let Ok(message) = active.capture.recv_timeout(Duration::ZERO) {
                    had_event = true;
                    publish_live_audio(&live_audio, device_id, &message);
                    if let AudioMessage::Samples {
                        samples_f32,
                        timestamp_ns,
                        sample_rate,
                        channels,
                        ..
                    } = &message
                    {
                        let source = linux_capture_runtime::audio_source_id(device_id, active.role);
                        preview.submit_audio(&recording_id, &source, || {
                            samples_f32
                                .iter()
                                .filter(|sample| sample.is_finite())
                                .fold(0.0_f32, |peak, sample| peak.max(sample.abs()))
                        });
                        // CPAL produces packed f32 PCM on the supported little-endian targets.
                        let bytes = unsafe {
                            std::slice::from_raw_parts(
                                samples_f32.as_ptr().cast::<u8>(),
                                std::mem::size_of_val(samples_f32.as_slice()),
                            )
                        };
                        reviewer.audio(
                            &recording_id,
                            &source,
                            *timestamp_ns,
                            *sample_rate,
                            *channels,
                            32,
                            proctoring_client_core::live_audio::PcmSampleFormat::Float,
                            u32::from(*channels) * 4,
                            bytes,
                        );
                    }
                    if let Err(error) = push_audio_with_analysis(
                        &mut recorder,
                        &analysis_journal,
                        &mut audio_detectors,
                        session_id,
                        device_id,
                        message,
                    ) {
                        failures.push(error);
                    }
                }
            }
        }
        if let Err(error) =
            input_activity.tick_if_due(activity_clock.now_ns(), &analysis_journal, session_id)
        {
            failures.push(error);
        }
        match recorder.tick() {
            Ok(true) => {
                deadline_reached = true;
                break;
            }
            Ok(false) => {}
            Err(error) => {
                failures.push(error);
                if recorder.status().state == "deadline_reached" {
                    deadline_reached = true;
                    break;
                }
            }
        }
        if let Ok(mut shared) = status.lock() {
            *shared = recorder.status();
        }
        if !had_event {
            match stop.recv_timeout(Duration::from_millis(10)) {
                Ok(()) => {
                    stop_requested = true;
                    break;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    stop_requested = true;
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }

    // stop_and_drain first stops CPAL and joins PipeWire, then drains the
    // bounded receivers; display backend teardown follows the final video drain.
    reviewer.stop_capture(&recording_id);
    session.stop_and_drain(
        &mut recorder,
        session_id,
        &analysis_journal,
        &mut audio_detectors,
        &mut ocr_sampler,
        &live_frames,
        deadline_reached,
        &mut failures,
    );
    if let Err(error) =
        input_activity.finish(activity_clock.now_ns(), &analysis_journal, session_id)
    {
        failures.push(error);
    }
    drop(process_risk);
    if let Some(mut worker) = gaze_analysis {
        worker.finish();
    }
    let ocr_warnings = ocr_sampler.finish();
    if stop_requested || deadline_reached {
        if let Err(error) = recorder.stop() {
            failures.push(error);
        }
    }
    preview.clear(&recording_id);
    let mut final_status = recorder.status();
    if !ocr_warnings.is_empty() && final_status.last_error.is_none() {
        final_status.last_error = Some(format!(
            "OCR event persistence warning: {}",
            ocr_warnings.join("; ")
        ));
    }
    if let Some(error) = failures.into_iter().next() {
        if final_status.last_error.is_none() {
            final_status.last_error = Some(error);
        }
        if final_status.state != "deadline_reached" {
            final_status.state = "failed".into();
        }
    }
    if let Ok(mut shared) = status.lock() {
        *shared = final_status;
    }
    if let Ok(mut tap) = live_frames.lock() {
        if tap.as_ref().is_some_and(|tap| tap.session_id == session_id) {
            if let Some(tap) = tap.as_ref() {
                tap.active.store(false, Ordering::Release);
            }
            *tap = None;
        }
    }
    if let Ok(mut tap) = live_audio.lock() {
        if tap.as_ref().is_some_and(|tap| tap.session_id == session_id) {
            if let Some(tap) = tap.as_ref() {
                tap.active.store(false, Ordering::Release);
            }
            *tap = None;
        }
    }
    if let Ok(mut tap) = live_camera.lock() {
        if tap.as_ref().is_some_and(|tap| tap.session_id == session_id) {
            if let Some(tap) = tap.as_ref() {
                tap.active.store(false, Ordering::Release);
            }
            *tap = None;
        }
    }
    if let Ok(mut lifecycle) = lifecycle.lock() {
        if matches!(&*lifecycle, Lifecycle::Recording(_)) {
            *lifecycle = Lifecycle::Idle;
        }
    }
}

fn live_video_view(frame: &VideoFrame) -> Option<crate::recording_preview::VideoView<'_>> {
    Some(crate::recording_preview::VideoView {
        width: frame.width,
        height: frame.height,
        stride: usize::try_from(frame.row_stride).ok()?,
        format: &frame.pixel_format,
        pixels: &frame.pixels,
    })
}

fn submit_preview(
    preview: &crate::recording_preview::PreviewBuffer,
    recording_id: &str,
    source_id: &str,
    frame: &VideoFrame,
) {
    if let Some(view) = live_video_view(frame) {
        preview.submit(recording_id, source_id, view);
    }
}

fn publish_live_frame(tap: &Arc<Mutex<Option<LiveFrameTap>>>, event: &VideoEvent) {
    let VideoEvent::Frame(frame) = event else {
        return;
    };
    if !frame.source_id.starts_with("display") {
        return;
    }
    if let Ok(mut tap) = tap.lock() {
        let Some(tap) = tap.as_mut() else {
            return;
        };
        if tap.subscribers.is_empty() {
            return;
        }
        let mut subscribers = Vec::with_capacity(tap.subscribers.len());
        for mut subscriber in tap.subscribers.drain(..) {
            if !subscriber.active.load(Ordering::Acquire) {
                continue;
            }
            if subscriber.source_id != frame.source_id {
                subscribers.push(subscriber);
                continue;
            }
            let mut copy = frame.clone();
            copy.dropped_before = copy.dropped_before.saturating_add(subscriber.dropped);
            match subscriber.sender.try_send(copy) {
                Ok(()) => subscriber.dropped = 0,
                Err(mpsc::TrySendError::Full(_)) => {
                    subscriber.dropped = subscriber.dropped.saturating_add(1);
                }
                Err(mpsc::TrySendError::Disconnected(_)) => continue,
            }
            subscribers.push(subscriber);
        }
        tap.subscribers = subscribers;
    }
}

fn publish_live_camera_frame(
    tap: &Arc<Mutex<Option<LiveCameraTap>>>,
    event: &VideoEvent,
    source_id: &str,
) {
    let VideoEvent::Frame(frame) = event else {
        return;
    };
    if frame.source_id != source_id {
        return;
    }
    let Ok(mut tap) = tap.try_lock() else {
        return;
    };
    let Some(tap) = tap.as_mut() else {
        return;
    };
    let mut subscribers = Vec::with_capacity(tap.subscribers.len());
    for subscriber in tap.subscribers.drain(..) {
        if !subscriber.active.load(Ordering::Acquire) {
            continue;
        }
        let mut copy = frame.clone();
        copy.dropped_before = copy
            .dropped_before
            .saturating_add(subscriber.dropped.swap(0, Ordering::AcqRel));
        match subscriber.sender.try_send(copy) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(_)) => {
                subscriber.dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(mpsc::TrySendError::Disconnected(_)) => continue,
        }
        subscribers.push(subscriber);
    }
    tap.subscribers = subscribers;
}

fn set_lifecycle_idle(state: &LinuxCaptureState) -> Result<(), String> {
    *state
        .0
        .lock()
        .map_err(|_| "Linux capture state is unavailable.")? = Lifecycle::Idle;
    if let Ok(mut tap) = state.4.lock() {
        if let Some(tap) = tap.as_ref() {
            tap.active.store(false, Ordering::Release);
        }
        *tap = None;
    }
    if let Ok(mut tap) = state.5.lock() {
        if let Some(tap) = tap.as_ref() {
            tap.active.store(false, Ordering::Release);
        }
        *tap = None;
    }
    Ok(())
}

fn reap_finished_recording(state: &LinuxCaptureState) -> Result<(), String> {
    let finished = {
        let mut control = state
            .1
            .lock()
            .map_err(|_| "Linux recording state is unavailable.")?;
        if control
            .task
            .as_ref()
            .is_some_and(|task| task.worker.as_ref().is_some_and(JoinHandle::is_finished))
        {
            control.task.take()
        } else {
            None
        }
    };
    if let Some(mut task) = finished {
        let panicked = if let Some(worker) = task.worker.take() {
            worker.join().is_err()
        } else {
            false
        };
        if panicked {
            mark_recording_worker_failed(
                state,
                &task.status,
                "Linux recording worker panicked; preserved evidence requires reconciliation.",
            );
            return Err(
                "Linux recording worker panicked; preserved evidence requires reconciliation."
                    .into(),
            );
        }
        let final_status = task
            .status
            .lock()
            .map_err(|_| "Linux recorder status is unavailable.")?
            .clone();
        state
            .1
            .lock()
            .map_err(|_| "Linux recording state is unavailable.")?
            .last_status = final_status;
    }
    Ok(())
}

fn mark_recording_worker_failed(
    state: &LinuxCaptureState,
    status: &Arc<Mutex<LinuxRecorderStatus>>,
    message: &str,
) {
    if let Ok(mut tap) = state.2.lock() {
        if let Some(tap) = tap.as_ref() {
            tap.active.store(false, Ordering::Release);
        }
        *tap = None;
    }
    if let Ok(mut tap) = state.4.lock() {
        if let Some(tap) = tap.as_ref() {
            tap.active.store(false, Ordering::Release);
        }
        *tap = None;
    }
    if let Ok(mut tap) = state.5.lock() {
        if let Some(tap) = tap.as_ref() {
            tap.active.store(false, Ordering::Release);
        }
        *tap = None;
    }
    if let Ok(mut lifecycle) = state.0.lock() {
        if matches!(&*lifecycle, Lifecycle::Recording(_) | Lifecycle::Starting) {
            *lifecycle = Lifecycle::Idle;
        }
    }
    let failed_status = status.lock().ok().map(|mut status| {
        status.state = "failed".into();
        status.last_error = Some(message.to_owned());
        status.clone()
    });
    if let Some(failed_status) = failed_status {
        if let Ok(mut control) = state.1.lock() {
            control.last_status = failed_status;
        }
    }
}

/// Start display capture for the raw Rust engine. Wayland opens the desktop
/// consent/source-selection prompt; X11 uses the current X server credentials.
/// The response is explicitly not a recording or stored evidence.
#[command]
pub async fn linux_begin_raw_capture(
    state: State<'_, LinuxCaptureState>,
) -> Result<LinuxCaptureStatus, String> {
    if crate::installation::machine_mode() {
        return Err("Raw capture is disabled on managed workstations.".into());
    }
    {
        let mut lifecycle = state
            .0
            .lock()
            .map_err(|_| "Linux capture state is unavailable.".to_owned())?;
        match &*lifecycle {
            Lifecycle::Idle => *lifecycle = Lifecycle::Starting,
            Lifecycle::Starting => {
                return Err("A desktop capture permission request is already pending.".into());
            }
            Lifecycle::Running(_) => {
                return Err("Raw capture is already active.".into());
            }
            Lifecycle::Recording(_) => {
                return Err("A recording is already active.".into());
            }
        }
    }

    let result = start_display_capture(0).await;
    let mut lifecycle = state
        .0
        .lock()
        .map_err(|_| "Linux capture state is unavailable.".to_owned())?;
    match result {
        Ok(session) => {
            if matches!(&*lifecycle, Lifecycle::Starting) {
                *lifecycle = Lifecycle::Running(session);
                Ok(status_from_lifecycle(&lifecycle))
            } else {
                drop(session);
                Err("Raw capture start was cancelled while the display backend was opening.".into())
            }
        }
        Err(error) => {
            if matches!(*lifecycle, Lifecycle::Starting) {
                *lifecycle = Lifecycle::Idle;
            }
            Err(error)
        }
    }
}

async fn start_display_capture(timeline_offset_ns: u64) -> Result<LinuxCaptureSession, String> {
    let session_type = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();
    let is_x11 = session_type.eq_ignore_ascii_case("x11")
        || (session_type.is_empty()
            && std::env::var_os("WAYLAND_DISPLAY").is_none()
            && std::env::var_os("DISPLAY").is_some());
    if is_x11 {
        let clock = SessionClock::start_at(timeline_offset_ns);
        let worker_clock = clock.clone();
        let (display, video) = tauri::async_runtime::spawn_blocking(move || {
            // An empty list means follow all active monitors, including
            // topology additions during this recording.
            let display = X11DisplaySession::request_monitors(&[])
                .map_err(|error| format!("Could not select X11 displays: {error}"))?;
            let video = display
                .start_video_capture(worker_clock)
                .map_err(|error| format!("Could not start X11 display capture: {error}"))?;
            Ok::<_, String>((display, video))
        })
        .await
        .map_err(|error| format!("X11 display startup worker failed: {error}"))??;
        return Ok(LinuxCaptureSession {
            clock,
            display: LinuxDisplaySession::X11(display),
            video: LinuxVideoCapture::X11(video),
            audio: HashMap::new(),
            camera_portal: None,
            camera: None,
            primary_camera: String::new(),
            camera_sources: Vec::new(),
        });
    }

    let display = tokio::time::timeout(PORTAL_DEADLINE, async {
        if crate::installation::machine_mode() {
            let saved = crate::auth::read_keyring_entry("managed-screen-grant")
                .ok()
                .flatten();
            if saved.is_some() {
                let _ = crate::auth::delete_keyring_entry("managed-screen-grant");
            }
            PortalDisplaySession::managed_monitors(saved.as_deref()).await
        } else {
            PortalDisplaySession::request_monitors().await
        }
    })
    .await
    .map_err(|_| "The desktop ScreenCast consent request timed out.".to_owned())?
    .map_err(|error| match error {
        proctoring_linux_capture::CaptureError::PermissionDenied => {
            "The participant denied or cancelled desktop capture consent.".into()
        }
        error => error.to_string(),
    })?;
    let clock = SessionClock::start_at(timeline_offset_ns);
    let worker_clock = clock.clone();
    let (display, video) = tauri::async_runtime::spawn_blocking(move || {
        let mut display = display;
        let video = display
            .start_video_capture(worker_clock)
            .map_err(|error| error.to_string())?;
        Ok::<_, String>((display, video))
    })
    .await
    .map_err(|_| "The PipeWire video worker stopped during startup.".to_owned())??;

    Ok(LinuxCaptureSession {
        clock,
        display: LinuxDisplaySession::Wayland(display),
        video: LinuxVideoCapture::Wayland(video),
        audio: HashMap::new(),
        camera_portal: None,
        camera: None,
        primary_camera: String::new(),
        camera_sources: Vec::new(),
    })
}

/// Start one explicitly selected microphone or system-audio input. Both use
/// the clock created for the display session, so their timestamps share one
/// monotonic domain. The returned status reports raw queue pressure.
#[command]
pub async fn linux_start_audio_source(
    state: State<'_, LinuxCaptureState>,
    device_id: String,
    role: String,
) -> Result<LinuxCaptureStatus, String> {
    let role = role_from_name(&role)?;
    let clock = {
        let lifecycle = state
            .0
            .lock()
            .map_err(|_| "Linux capture state is unavailable.".to_owned())?;
        let Lifecycle::Running(session) = &*lifecycle else {
            return Err("Start display capture before starting audio.".into());
        };
        if session.audio.contains_key(&device_id) {
            return Err("That audio device is already active.".into());
        }
        session.clock.clone()
    };
    let selected_device = device_id.clone();
    let (device, capture) = tauri::async_runtime::spawn_blocking(move || {
        let device = enumerate_audio_devices()
            .map_err(|error| error.to_string())?
            .into_iter()
            .find(|device| device.id == selected_device)
            .ok_or_else(|| "The selected audio device is no longer available.".to_owned())?;
        let capture =
            AudioCapture::start(&device.id, role, clock).map_err(|error| error.to_string())?;
        Ok::<_, String>((device, capture))
    })
    .await
    .map_err(|_| "The PipeWire audio worker stopped during startup.".to_owned())??;
    let mut lifecycle = state
        .0
        .lock()
        .map_err(|_| "Linux capture state is unavailable.".to_owned())?;
    let Lifecycle::Running(session) = &mut *lifecycle else {
        return Err("Raw capture ended while the audio device was starting.".into());
    };
    if session.audio.contains_key(&device_id) {
        return Err("That audio device became active while it was starting.".into());
    }
    session.audio.insert(
        device_id,
        ActiveAudio {
            device,
            role,
            capture,
        },
    );
    Ok(status_from_lifecycle(&lifecycle))
}

#[command]
pub fn linux_capture_status(
    state: State<'_, LinuxCaptureState>,
) -> Result<LinuxCaptureStatus, String> {
    let lifecycle = state
        .0
        .lock()
        .map_err(|_| "Linux capture state is unavailable.".to_owned())?;
    Ok(status_from_lifecycle(&lifecycle))
}

/// Stop raw capture and synchronously release the PipeWire streams or X11
/// connection. It does not finalize or complete an evidence manifest.
#[command]
pub fn linux_end_raw_capture(
    state: State<'_, LinuxCaptureState>,
) -> Result<LinuxCaptureStatus, String> {
    let old = {
        let mut lifecycle = state
            .0
            .lock()
            .map_err(|_| "Linux capture state is unavailable.".to_owned())?;
        if matches!(&*lifecycle, Lifecycle::Starting) {
            return Err(
                "Wait for the display backend startup request to finish before stopping.".into(),
            );
        }
        if matches!(&*lifecycle, Lifecycle::Recording(_)) {
            return Err("Use linux_stop_recording to drain and stop an active recording.".into());
        }
        std::mem::replace(&mut *lifecycle, Lifecycle::Idle)
    };
    drop(old);
    Ok(LinuxCaptureStatus {
        state: "idle",
        portal_consent: "closed",
        camera_device_id: None,
        cameras: Vec::new(),
        display_streams: Vec::new(),
        active_audio: Vec::new(),
        camera_capture: "not_connected",
        evidence_pipeline: "not_connected",
        recording_ready: false,
        blockers: vec!["No evidence segment or manifest was produced by raw capture."],
    })
}

/// Drain one video event for the native encoder/coverage writer. Keep this
/// inside Rust; frame payloads are never sent through Tauri IPC to React.
pub fn try_recv_video_event(state: &LinuxCaptureState) -> Result<Option<VideoEvent>, String> {
    let lifecycle = state
        .0
        .lock()
        .map_err(|_| "Linux capture state is unavailable.".to_owned())?;
    let Lifecycle::Running(session) = &*lifecycle else {
        return Ok(None);
    };
    match session.video.recv_timeout(Duration::ZERO) {
        Ok(event) => Ok(Some(event)),
        Err(_) => Ok(None),
    }
}

/// Create a bounded display-frame subscription for an active recording. A new
/// subscription can be created for a later viewer lease in the same session.
pub fn take_live_frame_receiver(
    state: &LinuxCaptureState,
    session_id: Uuid,
    recording_id: &str,
    source_id: &str,
) -> Result<LiveFrameReceiver, String> {
    let lifecycle = state
        .0
        .lock()
        .map_err(|_| "Linux capture state is unavailable.")?;
    if !matches!(&*lifecycle, Lifecycle::Recording(_)) {
        return Err("Display capture is not recording.".into());
    }
    drop(lifecycle);
    let (sender, receiver) = mpsc::sync_channel(linux_live_publisher::LIVE_FRAME_QUEUE_CAPACITY);
    let mut tap = state
        .2
        .lock()
        .map_err(|_| "Linux live frame tap is unavailable.")?;
    let Some(tap) = tap.as_mut() else {
        return Err("Display capture has no live publishing feed.".into());
    };
    if tap.session_id != session_id || tap.recording_id != recording_id {
        return Err("The active display capture belongs to a different session.".into());
    }
    if !tap.displays.iter().any(|display| display == source_id) {
        return Err("Choose a display from the active recording.".into());
    }
    tap.subscribers
        .retain(|subscriber| subscriber.active.load(Ordering::Acquire));
    if !tap.subscribers.is_empty() {
        return Err("A live display publisher is already subscribed to this recording.".into());
    }
    let subscribed = Arc::new(AtomicBool::new(true));
    tap.subscribers.push(LiveFrameSubscriber {
        source_id: source_id.to_owned(),
        sender,
        dropped: 0,
        active: Arc::clone(&subscribed),
    });
    Ok(LiveFrameReceiver {
        receiver,
        active: Arc::clone(&tap.active),
        subscribed,
    })
}

/// Create a bounded tap for one explicitly selected audio role from an active recording.
pub fn take_live_audio_receiver(
    state: &LinuxCaptureState,
    session_id: Uuid,
    recording_id: &str,
    role: AudioRole,
) -> Result<LiveAudioReceiver, String> {
    let lifecycle = state
        .0
        .lock()
        .map_err(|_| "Linux capture state is unavailable.")?;
    let Lifecycle::Recording(snapshot) = &*lifecycle else {
        return Err("Linux audio capture is not recording.".into());
    };
    if snapshot.session_id != Some(session_id) {
        return Err("The active audio capture belongs to a different session.".into());
    }
    let device_id = snapshot
        .active_audio
        .iter()
        .find(|source| source.role == role_name(role))
        .map(|source| source.device_id.clone())
        .ok_or_else(|| {
            format!(
                "No {} source is selected for this recording.",
                role_name(role)
            )
        })?;
    drop(lifecycle);

    let (sender, receiver) = mpsc::sync_channel(LIVE_AUDIO_QUEUE_CAPACITY);
    let mut tap = state
        .4
        .lock()
        .map_err(|_| "Linux live audio tap is unavailable.")?;
    let Some(tap) = tap.as_mut() else {
        return Err("The active recording has no live audio tap.".into());
    };
    if tap.session_id != session_id || tap.recording_id != recording_id {
        return Err("The live audio tap belongs to a different session.".into());
    }
    tap.subscribers
        .retain(|subscriber| subscriber.active.load(Ordering::Acquire));
    if tap
        .subscribers
        .iter()
        .any(|subscriber| subscriber.role == role)
    {
        return Err(format!(
            "A live {} publisher is already subscribed to this recording.",
            role_name(role)
        ));
    }
    let subscribed = Arc::new(AtomicBool::new(true));
    let dropped = Arc::new(std::sync::atomic::AtomicU64::new(0));
    tap.subscribers.push(LiveAudioSubscriber {
        device_id,
        role,
        sender,
        dropped: Arc::clone(&dropped),
        active: Arc::clone(&subscribed),
    });
    Ok(LiveAudioReceiver {
        receiver,
        active: Arc::clone(&tap.active),
        subscribed,
        dropped,
    })
}

/// Create a bounded tap for the portal-authorized camera already selected for recording.
pub fn take_live_camera_receiver(
    state: &LinuxCaptureState,
    session_id: Uuid,
    recording_id: &str,
) -> Result<LiveCameraReceiver, String> {
    let lifecycle = state
        .0
        .lock()
        .map_err(|_| "Linux capture state is unavailable.")?;
    let Lifecycle::Recording(snapshot) = &*lifecycle else {
        return Err("Linux camera capture is not recording.".into());
    };
    if snapshot.session_id != Some(session_id) || !snapshot.camera_active {
        return Err(
            "The active camera capture belongs to a different session or is unavailable.".into(),
        );
    }
    drop(lifecycle);

    let (sender, receiver) = mpsc::sync_channel(LIVE_CAMERA_QUEUE_CAPACITY);
    let mut tap = state
        .5
        .lock()
        .map_err(|_| "Linux live camera tap is unavailable.")?;
    let Some(tap) = tap.as_mut() else {
        return Err("The active recording has no live camera tap.".into());
    };
    if tap.session_id != session_id || tap.recording_id != recording_id {
        return Err("The live camera tap belongs to a different session.".into());
    }
    tap.subscribers
        .retain(|subscriber| subscriber.active.load(Ordering::Acquire));
    if !tap.subscribers.is_empty() {
        return Err("A live camera publisher is already subscribed to this recording.".into());
    }
    let subscribed = Arc::new(AtomicBool::new(true));
    let dropped = Arc::new(std::sync::atomic::AtomicU64::new(0));
    tap.subscribers.push(LiveCameraSubscriber {
        sender,
        dropped: Arc::clone(&dropped),
        active: Arc::clone(&subscribed),
    });
    Ok(LiveCameraReceiver {
        receiver,
        active: Arc::clone(&tap.active),
        subscribed,
        dropped,
    })
}

fn publish_live_audio(
    tap: &Arc<Mutex<Option<LiveAudioTap>>>,
    device_id: &str,
    message: &AudioMessage,
) {
    let AudioMessage::Samples {
        role,
        timestamp_ns,
        sample_rate,
        channels,
        samples_f32,
    } = message
    else {
        return;
    };
    let sample_bytes = samples_f32.len().saturating_mul(std::mem::size_of::<f32>());
    let channels_usize = usize::from(*channels);
    let frames = samples_f32.len() / channels_usize.max(1);
    let duration_ns = (frames as u128 * 1_000_000_000_u128 / u128::from((*sample_rate).max(1)))
        .min(u64::MAX as u128) as u64;
    if sample_bytes > MAX_LIVE_AUDIO_CHUNK_BYTES
        || !(8_000..=192_000).contains(sample_rate)
        || channels_usize == 0
        || channels_usize > 8
        || samples_f32.len() % channels_usize != 0
        || duration_ns > 250_000_000
        || samples_f32.iter().any(|sample| !sample.is_finite())
    {
        if let Ok(tap) = tap.try_lock() {
            if let Some(subscriber) = tap.as_ref().and_then(|tap| {
                tap.subscribers.iter().find(|subscriber| {
                    subscriber.device_id == device_id && subscriber.role == *role
                })
            }) {
                subscriber.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
        return;
    }
    if let Ok(mut tap) = tap.try_lock() {
        let Some(tap) = tap.as_mut() else {
            return;
        };
        let mut subscribers = Vec::with_capacity(tap.subscribers.len());
        for subscriber in tap.subscribers.drain(..) {
            if !subscriber.active.load(Ordering::Acquire) {
                continue;
            }
            if subscriber.device_id == device_id && subscriber.role == *role {
                let chunk = LiveAudioChunk {
                    timestamp_ns: *timestamp_ns,
                    sample_rate: *sample_rate,
                    channels: *channels,
                    samples_f32: samples_f32.clone(),
                };
                match subscriber.sender.try_send(chunk) {
                    Ok(()) => {}
                    Err(mpsc::TrySendError::Full(_)) => {
                        subscriber.dropped.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(mpsc::TrySendError::Disconnected(_)) => continue,
                }
            }
            subscribers.push(subscriber);
        }
        tap.subscribers = subscribers;
    }
}

#[cfg(test)]
mod live_audio_tap_tests {
    use super::{
        publish_live_audio, publish_live_camera_frame, LiveAudioSubscriber, LiveAudioTap,
        LiveCameraSubscriber, LIVE_AUDIO_QUEUE_CAPACITY, LIVE_CAMERA_QUEUE_CAPACITY,
    };
    use proctoring_linux_capture::{AudioMessage, AudioRole, VideoEvent, VideoFrame};
    use std::sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    };
    use uuid::Uuid;

    #[test]
    fn tap_copies_only_selected_microphone_into_bounded_queue() {
        let active = Arc::new(AtomicBool::new(true));
        let dropped = Arc::new(AtomicU64::new(0));
        let (sender, receiver) = mpsc::sync_channel(LIVE_AUDIO_QUEUE_CAPACITY);
        let system_dropped = Arc::new(AtomicU64::new(0));
        let (system_sender, system_receiver) = mpsc::sync_channel(LIVE_AUDIO_QUEUE_CAPACITY);
        let tap = Arc::new(Mutex::new(Some(LiveAudioTap {
            session_id: Uuid::new_v4(),
            recording_id: "fixture-recording".into(),
            subscribers: vec![
                LiveAudioSubscriber {
                    device_id: "mic-1".into(),
                    role: AudioRole::Microphone,
                    sender,
                    dropped: Arc::clone(&dropped),
                    active: Arc::new(AtomicBool::new(true)),
                },
                LiveAudioSubscriber {
                    device_id: "monitor-1".into(),
                    role: AudioRole::SystemAudio,
                    sender: system_sender,
                    dropped: Arc::clone(&system_dropped),
                    active: Arc::new(AtomicBool::new(true)),
                },
            ],
            active,
        })));
        let microphone = AudioMessage::Samples {
            role: AudioRole::Microphone,
            timestamp_ns: 7,
            sample_rate: 48_000,
            channels: 1,
            samples_f32: vec![0.25, -0.5],
        };
        publish_live_audio(&tap, "mic-1", &microphone);
        let chunk = receiver.try_recv().expect("microphone chunk");
        assert_eq!(chunk.timestamp_ns, 7);
        assert_eq!(chunk.samples_f32, vec![0.25, -0.5]);

        let system = AudioMessage::Samples {
            role: AudioRole::SystemAudio,
            timestamp_ns: 8,
            sample_rate: 48_000,
            channels: 1,
            samples_f32: vec![0.75],
        };
        publish_live_audio(&tap, "monitor-1", &system);
        assert!(receiver.try_recv().is_err());
        let system_chunk = system_receiver.try_recv().expect("system-audio chunk");
        assert_eq!(system_chunk.samples_f32, vec![0.75]);
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
        assert_eq!(system_dropped.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn full_publisher_queue_drops_without_blocking_capture() {
        let active = Arc::new(AtomicBool::new(true));
        let dropped = Arc::new(AtomicU64::new(0));
        let (sender, _receiver) = mpsc::sync_channel(1);
        let tap = Arc::new(Mutex::new(Some(LiveAudioTap {
            session_id: Uuid::new_v4(),
            recording_id: "fixture-recording".into(),
            subscribers: vec![LiveAudioSubscriber {
                device_id: "mic-1".into(),
                role: AudioRole::Microphone,
                sender,
                dropped: Arc::clone(&dropped),
                active: Arc::new(AtomicBool::new(true)),
            }],
            active,
        })));
        let message = AudioMessage::Samples {
            role: AudioRole::Microphone,
            timestamp_ns: 0,
            sample_rate: 48_000,
            channels: 1,
            samples_f32: vec![0.0],
        };
        publish_live_audio(&tap, "mic-1", &message);
        publish_live_audio(&tap, "mic-1", &message);
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn live_display_tap_delivers_only_the_selected_display() {
        let active = Arc::new(AtomicBool::new(true));
        let (sender, receiver) = mpsc::sync_channel(1);
        let tap = Arc::new(Mutex::new(Some(super::LiveFrameTap {
            session_id: Uuid::new_v4(),
            recording_id: "fixture-recording".into(),
            displays: vec!["display:1".into(), "display:2".into()],
            subscribers: vec![super::LiveFrameSubscriber {
                source_id: "display:2".into(),
                sender,
                dropped: 0,
                active: active.clone(),
            }],
            active,
        })));
        let frame = |source: &str| {
            VideoEvent::Frame(VideoFrame {
                source_id: source.into(),
                timestamp_ns: 22,
                width: 2,
                height: 2,
                row_stride: 8,
                pixel_format: "Bgra".into(),
                pixels: vec![0; 16],
                dropped_before: 0,
            })
        };
        super::publish_live_frame(&tap, &frame("display:1"));
        assert!(receiver.try_recv().is_err());
        super::publish_live_frame(&tap, &frame("display:2"));
        assert_eq!(receiver.try_recv().unwrap().source_id, "display:2");
    }

    #[test]
    fn live_camera_tap_copies_only_the_selected_portal_camera() {
        let active = Arc::new(AtomicBool::new(true));
        let dropped = Arc::new(AtomicU64::new(0));
        let (sender, receiver) = mpsc::sync_channel(LIVE_CAMERA_QUEUE_CAPACITY);
        let tap = Arc::new(Mutex::new(Some(super::LiveCameraTap {
            session_id: Uuid::new_v4(),
            recording_id: "fixture-recording".into(),
            subscribers: vec![LiveCameraSubscriber {
                sender,
                dropped: Arc::clone(&dropped),
                active: Arc::new(AtomicBool::new(true)),
            }],
            active,
        })));
        let frame = |source_id: &str| {
            VideoEvent::Frame(VideoFrame {
                source_id: source_id.into(),
                timestamp_ns: 22,
                width: 2,
                height: 2,
                row_stride: 8,
                pixel_format: "Bgra".into(),
                pixels: vec![0; 16],
                dropped_before: 0,
            })
        };

        publish_live_camera_frame(&tap, &frame("display:1"), "camera:primary");
        assert!(receiver.try_recv().is_err());
        publish_live_camera_frame(&tap, &frame("camera:primary"), "camera:primary");
        let copied = receiver.try_recv().expect("portal camera frame");
        assert_eq!(copied.source_id, "camera:primary");
        assert_eq!(copied.timestamp_ns, 22);
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
    }
}

/// Drain one raw audio block for the native encoder/coverage writer. Frame and
/// audio bytes remain in Rust and must be finalized into atomic segments before
/// `Journal::finalize_segment` can treat them as evidence.
pub fn try_recv_audio_message(
    state: &LinuxCaptureState,
    device_id: &str,
) -> Result<Option<AudioMessage>, String> {
    let lifecycle = state
        .0
        .lock()
        .map_err(|_| "Linux capture state is unavailable.".to_owned())?;
    let Lifecycle::Running(session) = &*lifecycle else {
        return Ok(None);
    };
    let Some(audio) = session.audio.get(device_id) else {
        return Ok(None);
    };
    match audio.capture.recv_timeout(Duration::ZERO) {
        Ok(message) => Ok(Some(message)),
        Err(_) => Ok(None),
    }
}

fn unix_time() -> Result<i64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs().min(i64::MAX as u64) as i64)
        .map_err(|error| format!("system clock is before Unix epoch: {error}"))
}
