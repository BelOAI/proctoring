//! Bounded Windows acquisition and recording lifecycle for the Tauri shell.

use crate::participant_error::ParticipantError;
use crate::DesktopState;
use proctoring_analysis_runtime::gaze::{
    CalibrationTarget, GazeBackendAvailability, GazeCalibration, GazeCalibrationCollector,
    GazeCalibrationProgress, MediaPipeGazeBackend,
};
use proctoring_client_core::{FailureReason, Journal};
use proctoring_contracts::ProcessRiskPolicySpec;
use proctoring_windows_capture::{
    enumerate_cameras, enumerate_displays, enumerate_microphones, CapturePacket, CaptureRuntime,
    InputEndpoint, LiveAudioTap, LiveFrameTap,
};
use serde::Serialize;
use std::{
    collections::HashSet,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tauri::{AppHandle, Manager, State, Window};

#[path = "windows_segment_sink.rs"]
mod segment_sink;
pub(crate) use segment_sink::{
    finalize_media_segment, finalize_media_segment_with_object, finalize_mp4_segment,
    record_source_state, AdmittedRecordingWindow, SinkError, WindowsSegmentReceipt,
};
#[path = "windows_recording.rs"]
mod recording;
pub(crate) use recording::cleanup_confirmed_staging;

const MAX_PROBE_SECONDS: u8 = 60;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowsCaptureDevices {
    pub displays: Vec<DisplaySource>,
    pub cameras: Vec<CameraSource>,
    pub microphones: Vec<CameraSource>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplaySource {
    pub id: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CameraSource {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedInput {
    pub id: String,
    pub label: String,
    pub source_id: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowsCaptureProbeStatus {
    /// `idle`, `starting`, `running`, `stopping`, `complete`, or `failed`.
    pub mode: String,
    pub segment_sink_connected: bool,
    pub raw_media_discarded: bool,
    pub duration_limit_seconds: u8,
    pub elapsed_ms: u64,
    pub display_frames: u64,
    pub camera_frames: u64,
    pub audio_chunks: u64,
    pub source_started_events: u64,
    pub unavailable_sources: u64,
    pub permission_denials: u64,
    pub dropped_packets: u64,
    pub last_error: Option<String>,
}

impl Default for WindowsCaptureProbeStatus {
    fn default() -> Self {
        Self {
            mode: "idle".into(),
            segment_sink_connected: false,
            raw_media_discarded: false,
            duration_limit_seconds: 10,
            elapsed_ms: 0,
            display_frames: 0,
            camera_frames: 0,
            audio_chunks: 0,
            source_started_events: 0,
            unavailable_sources: 0,
            permission_denials: 0,
            dropped_packets: 0,
            last_error: None,
        }
    }
}

#[derive(Default)]
pub struct WindowsCaptureState {
    control: Mutex<ProbeControl>,
    recording: Mutex<RecordingControl>,
    live_tap: LiveFrameTap,
    live_camera_tap: LiveFrameTap,
    live_audio_tap: LiveAudioTap,
    gaze_calibration: Arc<Mutex<WindowsGazeCalibration>>,
}

#[derive(Default)]
pub(crate) struct WindowsGazeCalibration {
    pub session_id: Option<uuid::Uuid>,
    pub display_id: Option<String>,
    pub calibration: Option<GazeCalibration>,
    pub collector: Option<GazeCalibrationCollector>,
    pub status: String,
    pub target_started: Option<Instant>,
    pub message: Option<String>,
    pub original_window_geometry: Option<(tauri::PhysicalPosition<i32>, tauri::PhysicalSize<u32>)>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowsGazeCalibrationStatus {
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

impl WindowsGazeCalibration {
    fn status_snapshot(&self) -> WindowsGazeCalibrationStatus {
        let progress = self
            .collector
            .as_ref()
            .map(GazeCalibrationCollector::progress);
        WindowsGazeCalibrationStatus {
            state: self.status.clone(),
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

#[derive(Default)]
struct RecordingControl {
    status: Arc<Mutex<WindowsRecordingStatus>>,
    stop: Option<Arc<AtomicBool>>,
    worker: Option<JoinHandle<()>>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowsRecordingStatus {
    pub state: String,
    pub session_id: Option<String>,
    pub recording_id: Option<String>,
    pub display_ids: Vec<String>,
    pub camera_device_id: Option<String>,
    pub cameras: Vec<RecordedInput>,
    pub microphones: Vec<RecordedInput>,
    pub elapsed_ms: u64,
    pub finalized_segments: u64,
    pub display_frames: u64,
    pub camera_frames: u64,
    pub audio_chunks: u64,
    pub microphone_captured: bool,
    pub system_audio_captured: bool,
    pub coverage_records: u64,
    pub unavailable_sources: u64,
    pub dropped_packets: u64,
    pub last_error: Option<String>,
}

impl Default for WindowsRecordingStatus {
    fn default() -> Self {
        Self {
            state: "idle".into(),
            session_id: None,
            recording_id: None,
            display_ids: Vec::new(),
            camera_device_id: None,
            cameras: Vec::new(),
            microphones: Vec::new(),
            elapsed_ms: 0,
            finalized_segments: 0,
            display_frames: 0,
            camera_frames: 0,
            audio_chunks: 0,
            microphone_captured: false,
            system_audio_captured: false,
            coverage_records: 0,
            unavailable_sources: 0,
            dropped_packets: 0,
            last_error: None,
        }
    }
}

#[derive(Default)]
struct ProbeControl {
    snapshot: Arc<Mutex<WindowsCaptureProbeStatus>>,
    stop: Option<Arc<AtomicBool>>,
    worker: Option<JoinHandle<()>>,
}

#[tauri::command]
pub fn windows_capture_devices() -> Result<WindowsCaptureDevices, String> {
    let displays = enumerate_displays()
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|device| DisplaySource {
            id: device.id,
            width: device.width,
            height: device.height,
        })
        .collect();
    let cameras = enumerate_cameras()
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|device| CameraSource {
            id: device.id,
            label: device.label,
        })
        .collect();
    let microphones = enumerate_microphones()
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|device| CameraSource {
            id: device.id,
            label: device.label,
        })
        .collect();
    Ok(WindowsCaptureDevices {
        displays,
        cameras,
        microphones,
    })
}

#[tauri::command]
pub fn windows_recording_status(
    state: State<'_, WindowsCaptureState>,
) -> Result<WindowsRecordingStatus, String> {
    let status = state
        .recording
        .lock()
        .map_err(|_| "Windows recording control lock unavailable")?
        .status
        .clone();
    status
        .lock()
        .map(|value| value.clone())
        .map_err(|_| "Windows recording status lock unavailable".to_owned())
}

pub(crate) fn take_live_frame_receiver(
    state: &WindowsCaptureState,
    session_id: uuid::Uuid,
    recording_id: &str,
    source_id: &str,
) -> Result<proctoring_windows_capture::LiveFrameReceiver, String> {
    let recording = state
        .recording
        .lock()
        .map_err(|_| "Windows recording control lock unavailable")?;
    let status = recording
        .status
        .lock()
        .map_err(|_| "Windows recording status lock unavailable")?;
    let expected_session_id = session_id.to_string();
    if status.state != "recording"
        || status.session_id.as_deref() != Some(expected_session_id.as_str())
        || status.recording_id.as_deref() != Some(recording_id)
        || !status.display_ids.iter().any(|id| id == source_id)
    {
        return Err("Live display requires the matching active Windows recording.".into());
    }
    drop(status);
    state.live_tap.take_receiver()
}

pub(crate) fn take_live_audio_receiver(
    state: &WindowsCaptureState,
    session_id: uuid::Uuid,
    recording_id: &str,
    publish_microphone: bool,
    publish_system_audio: bool,
) -> Result<proctoring_windows_capture::LiveAudioReceiver, String> {
    let recording = state
        .recording
        .lock()
        .map_err(|_| "Windows recording control lock unavailable")?;
    let status = recording
        .status
        .lock()
        .map_err(|_| "Windows recording status lock unavailable")?;
    let expected_session_id = session_id.to_string();
    if status.state != "recording"
        || status.session_id.as_deref() != Some(expected_session_id.as_str())
        || status.recording_id.as_deref() != Some(recording_id)
    {
        return Err("Live audio requires the matching active Windows recording.".into());
    }
    if (publish_microphone && !status.microphone_captured)
        || (publish_system_audio && !status.system_audio_captured)
    {
        return Err("Live audio can only use sources selected for this recording.".into());
    }
    drop(status);
    let mut sources = Vec::with_capacity(2);
    if publish_microphone {
        sources.push(proctoring_windows_capture::LiveAudioSource::Microphone);
    }
    if publish_system_audio {
        sources.push(proctoring_windows_capture::LiveAudioSource::SystemAudio);
    }
    state.live_audio_tap.take_receiver(&sources)
}

pub(crate) fn take_live_camera_receiver(
    state: &WindowsCaptureState,
    session_id: uuid::Uuid,
    recording_id: &str,
) -> Result<proctoring_windows_capture::LiveFrameReceiver, String> {
    let recording = state
        .recording
        .lock()
        .map_err(|_| "Windows recording control lock unavailable")?;
    let status = recording
        .status
        .lock()
        .map_err(|_| "Windows recording status lock unavailable")?;
    let expected_session_id = session_id.to_string();
    if status.state != "recording"
        || status.session_id.as_deref() != Some(expected_session_id.as_str())
        || status.recording_id.as_deref() != Some(recording_id)
    {
        return Err("Live camera requires the matching active Windows recording.".into());
    }
    drop(status);
    state.live_camera_tap.take_receiver()
}

#[tauri::command]
pub async fn windows_recording_start(
    app: AppHandle,
    state: State<'_, WindowsCaptureState>,
    desktop: State<'_, DesktopState>,
    session_id: String,
    display_ids: Vec<String>,
    camera_device_id: String,
    system_audio: bool,
    microphone: bool,
    capture_all: Option<bool>,
    camera_device_ids: Option<Vec<String>>,
    microphone_device_ids: Option<Vec<String>>,
    reviewer_live: Option<bool>,
    expected_policy: Option<crate::live_policy::RecordingPolicy>,
) -> Result<WindowsRecordingStatus, ParticipantError> {
    let capture_all = capture_all.unwrap_or(false);
    let session_uuid = uuid::Uuid::parse_str(&session_id)
        .map_err(|_| "Session identifier is invalid.".to_owned())?;
    let _transition = crate::recording_start_guard(&app, session_uuid)?;
    let live_settings = crate::live_policy::check_start(
        session_uuid,
        capture_all,
        reviewer_live == Some(true),
        expected_policy.as_ref(),
    )
    .await?;
    validate_displays(&display_ids, if capture_all { 32 } else { 4 })?;
    if !capture_all && (camera_device_id.trim().is_empty() || !microphone) {
        return Err("A camera and microphone must be available to start recording.".into());
    }
    let rules = live_settings.policy.device_policy;
    let mut skipped = Vec::new();
    let (cameras, microphones) = if capture_all {
        let inventory = tauri::async_runtime::spawn_blocking(windows_capture_devices)
            .await
            .map_err(|error| format!("Windows device discovery stopped: {error}"))??;
        if inventory
            .displays
            .iter()
            .map(|display| display.id.as_str())
            .collect::<HashSet<_>>()
            != display_ids
                .iter()
                .map(String::as_str)
                .collect::<HashSet<_>>()
        {
            return Err(ParticipantError::new(
                FailureReason::DevicesChanged,
                "The available displays changed. Refresh devices and try again.",
            ));
        }
        for (kind, discovered, reviewed, required) in [
            (
                "camera",
                &inventory.cameras,
                camera_device_ids.as_deref(),
                rules.require_camera,
            ),
            (
                "microphone",
                &inventory.microphones,
                microphone_device_ids.as_deref(),
                rules.require_microphone,
            ),
        ] {
            let reviewed = reviewed.ok_or("Refresh the device list.")?;
            skipped.extend(crate::live_policy::reconcile_inputs(
                kind,
                reviewed.iter().map(String::as_str),
                discovered.iter().map(|device| device.id.as_str()),
                required,
                rules.strict,
            )?);
        }
        let to_recorded = |kind, device: CameraSource| RecordedInput {
            source_id: crate::capture::device_source_id(kind, &device.id),
            id: device.id,
            label: device.label,
        };
        let mut cameras = inventory
            .cameras
            .into_iter()
            .map(|device| to_recorded("camera", device))
            .collect::<Vec<_>>();
        let mut microphones = inventory
            .microphones
            .into_iter()
            .map(|device| to_recorded("audio:microphone", device))
            .collect::<Vec<_>>();
        cameras.sort_by(|a, b| a.id.cmp(&b.id));
        microphones.sort_by(|a, b| a.id.cmp(&b.id));
        live_settings.policy.device_policy.check(
            display_ids.len(),
            cameras.len(),
            microphones.len(),
            false,
        )?;
        if display_ids.len() + cameras.len() + microphones.len() + usize::from(system_audio) > 32 {
            return Err("Recording supports up to 32 simultaneous sources.".into());
        }
        (cameras, microphones)
    } else {
        (
            vec![RecordedInput {
                id: camera_device_id,
                source_id: "windows.camera.selected".into(),
                label: "Recording camera".into(),
            }],
            vec![RecordedInput {
                id: "default".into(),
                source_id: "windows.wasapi.microphone.default-capture".into(),
                label: "Default Windows microphone".into(),
            }],
        )
    };
    let local_session = desktop
        .journal
        .lock()
        .map_err(|_| "local journal lock unavailable")?
        .local_sessions()
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|session| session.id == session_id)
        .ok_or_else(|| "Session is not present in the local journal.".to_owned())?;
    if local_session.status != "admitted" {
        return Err("Recording can start only for an admitted session.".into());
    }
    let recording_deadline_unix_ms = local_session
        .recording_deadline
        .checked_mul(1_000)
        .ok_or_else(|| "Recording deadline is outside the supported range.".to_owned())?;
    let upload_deadline_unix_ms = local_session
        .upload_deadline
        .checked_mul(1_000)
        .ok_or_else(|| "Upload deadline is outside the supported range.".to_owned())?;
    let started_at_unix_ms = recording::unix_time_ms()?;
    if started_at_unix_ms >= recording_deadline_unix_ms
        || upload_deadline_unix_ms < recording_deadline_unix_ms
    {
        return Err(ParticipantError::new(
            FailureReason::RecordingWindowExpired,
            "The admitted recording window has expired or is invalid.",
        ));
    }
    let process_risk_policy = match crate::auth::cached_session_process_risk_policy(session_uuid) {
        Ok(Some(policy)) => Some(policy),
        Ok(None) => match crate::auth::fetch_session_capabilities(session_uuid).await {
            Ok(capabilities) if capabilities.session_id == session_uuid => {
                capabilities.process_risk_policy
            }
            Ok(_) => {
                tracing::warn!(%session_uuid, "server returned capabilities for a different session");
                None
            }
            Err(error) => {
                tracing::warn!(%error, %session_uuid, "host process-risk policy is unavailable");
                None
            }
        },
        Err(error) => {
            tracing::warn!(%error, %session_uuid, "cached host process-risk policy is invalid");
            None
        }
    };
    let calibration_display = display_ids.first().cloned().ok_or_else(|| {
        "Select at least one display before starting Windows recording.".to_owned()
    })?;
    let restored_calibration =
        match crate::auth::cached_gaze_calibration(session_uuid, &calibration_display) {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(%error, %session_uuid, "saved gaze calibration cannot be restored");
                None
            }
        };
    let probe = state
        .control
        .lock()
        .map_err(|_| "Windows capture probe lock unavailable")?;
    if probe
        .worker
        .as_ref()
        .is_some_and(|worker| !worker.is_finished())
    {
        return Err("Stop the Windows diagnostic probe before starting a recording.".into());
    }
    let probe_mode = probe
        .snapshot
        .lock()
        .map_err(|_| "Windows capture status lock unavailable")?
        .mode
        .clone();
    if matches!(probe_mode.as_str(), "starting" | "running" | "stopping") {
        return Err("Wait for the Windows diagnostic probe to stop before recording.".into());
    }
    let evidence_root = app
        .path()
        .app_data_dir()
        .map_err(|error| error.to_string())?
        .join("evidence")
        .join("windows");
    let journal = Arc::clone(&desktop.journal);
    crate::live_policy::report_skipped(&journal, session_uuid, &skipped)?;
    let live_tap = state.live_tap.clone();
    let live_camera_tap = state.live_camera_tap.clone();
    let live_audio_tap = state.live_audio_tap.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let recording_id = uuid::Uuid::new_v4().to_string();
    let preview = desktop.preview.clone();
    let endpoints = |devices: &[RecordedInput]| {
        devices
            .iter()
            .map(|device| InputEndpoint {
                device_id: device.id.clone(),
                label: device.label.clone(),
                source_id: device.source_id.clone(),
            })
            .collect::<Vec<_>>()
    };
    let worker_cameras = endpoints(&cameras);
    let worker_microphones = if capture_all {
        endpoints(&microphones)
    } else {
        Vec::new()
    };
    let status = Arc::new(Mutex::new(WindowsRecordingStatus {
        state: "starting".into(),
        session_id: Some(session_id),
        recording_id: Some(recording_id.clone()),
        display_ids: display_ids.clone(),
        camera_device_id: cameras.first().map(|device| device.id.clone()),
        cameras,
        microphone_captured: !microphones.is_empty(),
        microphones,
        system_audio_captured: system_audio,
        ..WindowsRecordingStatus::default()
    }));
    let worker_status = Arc::clone(&status);
    let worker_stop = Arc::clone(&stop);
    let worker_displays = display_ids.clone();
    let gaze_calibration = Arc::clone(&state.gaze_calibration);
    {
        let mut gaze = gaze_calibration
            .lock()
            .map_err(|_| "Windows gaze calibration state is unavailable")?;
        gaze.session_id = Some(session_uuid);
        gaze.display_id = Some(calibration_display);
        gaze.calibration = restored_calibration;
        gaze.collector = None;
        gaze.status = if gaze.calibration.is_some() {
            "calibrated".into()
        } else {
            "uncalibrated".into()
        };
        gaze.target_started = None;
        gaze.message = Some(if gaze.calibration.is_some() {
            "Restored this session’s calibration for the selected display.".into()
        } else {
            "Complete gaze calibration to enable screen coordinates.".into()
        });
    }
    let mut recording = state
        .recording
        .lock()
        .map_err(|_| "Windows recording control lock unavailable")?;
    let current_state = recording
        .status
        .lock()
        .map_err(|_| "Windows recording status lock unavailable")?
        .state
        .clone();
    if matches!(
        current_state.as_str(),
        "starting" | "recording" | "stopping"
    ) {
        return Err("A Windows recording is already active or stopping.".into());
    }
    if recording
        .worker
        .as_ref()
        .is_some_and(|existing| !existing.is_finished())
    {
        return Err("A Windows recording is already active.".into());
    }
    if let Some(existing) = recording.worker.take() {
        let _ = existing.join();
    }
    let reviewer = app
        .state::<crate::reviewer_live::ReviewerLive>()
        .inner()
        .clone();
    let reviewer_feed = reviewer.clone();
    let reviewer_id = recording_id.clone();
    let worker = thread::Builder::new()
        .name("proctoring-windows-recorder".into())
        .spawn(move || {
            recording::run_recording(
                session_uuid,
                recording_id,
                preview,
                reviewer_feed,
                worker_displays,
                worker_cameras,
                worker_microphones,
                system_audio,
                !capture_all,
                AdmittedRecordingWindow {
                    session_id: session_uuid,
                    started_at_unix_ms,
                    recording_deadline_unix_ms,
                    upload_deadline_unix_ms,
                },
                journal,
                evidence_root,
                live_tap,
                live_camera_tap,
                live_audio_tap,
                process_risk_policy,
                gaze_calibration,
                worker_status,
                worker_stop,
            );
        })
        .map_err(|error| format!("could not start Windows recording worker: {error}"))?;
    recording.stop = Some(stop);
    recording.worker = Some(worker);
    recording.status = Arc::clone(&status);
    drop(recording);
    drop(probe);
    let snapshot = status
        .lock()
        .map_err(|_| "Windows recording status lock unavailable")?
        .clone();
    if capture_all {
        use crate::reviewer_live::Source;
        use proctoring_contracts::LiveMediaSource as Kind;
        let mut sources = snapshot
            .display_ids
            .iter()
            .map(|id| Source {
                id: id.clone(),
                kind: Kind::ScreenShare,
            })
            .chain(snapshot.cameras.iter().map(|device| Source {
                id: device.source_id.clone(),
                kind: Kind::Camera,
            }))
            .chain(snapshot.microphones.iter().map(|device| Source {
                id: device.source_id.clone(),
                kind: Kind::Microphone,
            }))
            .collect::<Vec<_>>();
        if system_audio {
            sources.push(Source {
                id: "windows.wasapi.system-loopback.default-render".into(),
                kind: Kind::SystemAudio,
            });
        }
        reviewer.arm(app, session_uuid, reviewer_id, sources, live_settings);
    }
    Ok(snapshot)
}

#[tauri::command]
pub fn windows_gaze_calibration_status(
    state: State<'_, WindowsCaptureState>,
) -> Result<WindowsGazeCalibrationStatus, String> {
    state
        .gaze_calibration
        .lock()
        .map(|value| value.status_snapshot())
        .map_err(|_| "Windows gaze calibration state is unavailable.".into())
}

#[tauri::command]
pub fn windows_gaze_calibration_start(
    window: Window,
    state: State<'_, WindowsCaptureState>,
    session_id: String,
    display_id: String,
) -> Result<WindowsGazeCalibrationStatus, String> {
    MediaPipeGazeBackend::require_available()
        .map_err(|reason| format!("Gaze calibration is unavailable: {reason}"))?;
    let session_uuid = uuid::Uuid::parse_str(&session_id)
        .map_err(|_| "Session identifier is invalid.".to_owned())?;
    let recording = state
        .recording
        .lock()
        .map_err(|_| "Windows recording control lock unavailable")?;
    let active = recording
        .status
        .lock()
        .map_err(|_| "Windows recording status lock unavailable")?;
    if active.state != "recording" || active.session_id.as_deref() != Some(session_id.as_str()) {
        return Err("Gaze calibration requires the matching active recording.".into());
    }
    drop(active);
    drop(recording);
    {
        let gaze = state
            .gaze_calibration
            .lock()
            .map_err(|_| "Windows gaze calibration state is unavailable")?;
        if gaze.session_id != Some(session_uuid) || gaze.display_id.as_deref() != Some(&display_id)
        {
            return Err("The active recording is bound to a different session or display.".into());
        }
        if gaze.status == "calibrating" {
            return Err("Gaze calibration is already running.".into());
        }
    }
    let monitor = window
        .available_monitors()
        .map_err(|_| "Could not inspect connected displays for calibration.".to_owned())?
        .into_iter()
        .find(|monitor| {
            monitor
                .name()
                .is_some_and(|name| name.as_str() == display_id.as_str())
        })
        .ok_or_else(|| {
            "The selected capture display is not available as a desktop monitor.".to_owned()
        })?;
    let original_position = window
        .outer_position()
        .map_err(|_| "Could not read the current calibration window position.")?;
    let original_size = window
        .outer_size()
        .map_err(|_| "Could not read the current calibration window size.")?;
    window
        .set_position(tauri::Position::Physical(monitor.position().clone()))
        .map_err(|_| {
            "Could not position the calibration window on the selected display.".to_owned()
        })?;
    window
        .set_size(tauri::Size::Physical(monitor.size().clone()))
        .map_err(|_| {
            "Could not size the calibration window for the selected display.".to_owned()
        })?;
    window
        .set_fullscreen(true)
        .map_err(|_| "Could not enter fullscreen gaze calibration.".to_owned())?;
    let mut gaze = state
        .gaze_calibration
        .lock()
        .map_err(|_| "Windows gaze calibration state is unavailable")?;
    gaze.calibration = None;
    gaze.collector = Some(GazeCalibrationCollector::default());
    gaze.original_window_geometry = Some((original_position, original_size));
    gaze.status = "calibrating".into();
    gaze.target_started = Some(Instant::now());
    gaze.message = Some(
        "Look at each target as it appears. Three confident camera samples are required per target."
            .into(),
    );
    Ok(gaze.status_snapshot())
}

#[tauri::command]
pub fn windows_gaze_calibration_cancel(
    window: Window,
    state: State<'_, WindowsCaptureState>,
) -> Result<WindowsGazeCalibrationStatus, String> {
    let mut gaze = state
        .gaze_calibration
        .lock()
        .map_err(|_| "Windows gaze calibration state is unavailable")?;
    if let (Some(session_id), Some(display_id)) = (gaze.session_id, gaze.display_id.as_deref()) {
        gaze.calibration = crate::auth::cached_gaze_calibration(session_id, display_id)
            .ok()
            .flatten();
    }
    gaze.collector = None;
    gaze.target_started = None;
    gaze.status = if gaze.calibration.is_some() {
        "calibrated"
    } else {
        "uncalibrated"
    }
    .into();
    gaze.message = Some(
        "Calibration canceled. Only a previously saved calibration can provide screen coordinates."
            .into(),
    );
    let snapshot = gaze.status_snapshot();
    let original_geometry = gaze.original_window_geometry.take();
    drop(gaze);
    restore_calibration_window(&window, original_geometry)?;
    Ok(snapshot)
}

#[tauri::command]
pub fn windows_gaze_calibration_close(
    window: Window,
    state: State<'_, WindowsCaptureState>,
) -> Result<WindowsGazeCalibrationStatus, String> {
    let original_geometry = state
        .gaze_calibration
        .lock()
        .map_err(|_| "Windows gaze calibration state is unavailable")?
        .original_window_geometry
        .take();
    restore_calibration_window(&window, original_geometry)?;
    windows_gaze_calibration_status(state)
}

fn restore_calibration_window(
    window: &Window,
    original_geometry: Option<(tauri::PhysicalPosition<i32>, tauri::PhysicalSize<u32>)>,
) -> Result<(), String> {
    let Some((position, size)) = original_geometry else {
        return Ok(());
    };
    window
        .set_fullscreen(false)
        .map_err(|_| "Could not exit fullscreen calibration.".to_owned())?;
    let size_result = window.set_size(tauri::Size::Physical(size));
    let position_result = window.set_position(tauri::Position::Physical(position));
    if size_result.is_err() || position_result.is_err() {
        return Err("Could not restore the window position and size after calibration.".into());
    }
    Ok(())
}

#[tauri::command]
pub async fn windows_recording_stop(
    window: Window,
    state: State<'_, WindowsCaptureState>,
    live_publisher: State<'_, crate::windows_live_publisher::WindowsLivePublisherState>,
    recording_id: String,
) -> Result<WindowsRecordingStatus, ParticipantError> {
    let (stop, worker, status) = {
        let mut recording = state
            .recording
            .lock()
            .map_err(|_| "Windows recording control lock unavailable")?;
        {
            let mut status = recording
                .status
                .lock()
                .map_err(|_| "Windows recording status unavailable.")?;
            if status.recording_id.as_deref() != Some(recording_id.as_str())
                || status.state != "recording"
            {
                return Err(ParticipantError::new(
                    FailureReason::RecordingChanged,
                    "The recording changed before it could be stopped.",
                ));
            }
            status.state = "stopping".into();
        }
        (
            recording.stop.take(),
            recording.worker.take(),
            Arc::clone(&recording.status),
        )
    };
    window
        .state::<crate::reviewer_live::ReviewerLive>()
        .stop_capture(&recording_id);
    if let Some(stop) = stop {
        stop.store(true, Ordering::Relaxed);
    }
    let publisher_result = crate::windows_live_publisher::stop_for_capture(&live_publisher).await;
    let mut worker_result = Ok(());
    if let Some(worker) = worker {
        worker_result = tauri::async_runtime::spawn_blocking(move || {
            worker
                .join()
                .map_err(|_| "Windows recording worker panicked".to_owned())
        })
        .await
        .map_err(|error| format!("Windows recording stop wait failed: {error}"))?;
    }
    if let Err(error) = publisher_result {
        if let Ok(mut current) = status.lock() {
            let message = format!("Live publisher cleanup was not confirmed: {error}");
            current.last_error = Some(match current.last_error.take() {
                Some(previous) => format!("{previous}; {message}"),
                None => message,
            });
        }
    }
    let original_geometry = if let Ok(mut gaze) = state.gaze_calibration.lock() {
        gaze.collector = None;
        gaze.target_started = None;
        gaze.status = if gaze.calibration.is_some() {
            "calibrated".into()
        } else {
            "uncalibrated".into()
        };
        gaze.original_window_geometry.take()
    } else {
        None
    };
    if let Err(error) = restore_calibration_window(&window, original_geometry) {
        if let Ok(mut current) = status.lock() {
            current.last_error = Some(match current.last_error.take() {
                Some(previous) => format!("{previous}; {error}"),
                None => error,
            });
        }
    }
    worker_result?;
    let snapshot = status
        .lock()
        .map_err(|_| "Windows recording status lock unavailable")?
        .clone();
    Ok(snapshot)
}

#[tauri::command]
pub fn windows_capture_probe_status(
    state: State<'_, WindowsCaptureState>,
) -> Result<WindowsCaptureProbeStatus, String> {
    let snapshot = state
        .control
        .lock()
        .map_err(|_| "Windows capture probe lock unavailable")?
        .snapshot
        .clone();
    let status = snapshot
        .lock()
        .map_err(|_| "Windows capture status lock unavailable".to_owned())?
        .clone();
    Ok(status)
}

#[tauri::command]
pub fn windows_capture_probe_start(
    state: State<'_, WindowsCaptureState>,
    display_ids: Vec<String>,
    camera_device_id: Option<String>,
    system_audio: bool,
    microphone: bool,
    duration_seconds: Option<u8>,
) -> Result<WindowsCaptureProbeStatus, String> {
    validate_displays(&display_ids, 4)?;
    let duration_seconds = duration_seconds.unwrap_or(10).clamp(1, MAX_PROBE_SECONDS);
    let mut control = state
        .control
        .lock()
        .map_err(|_| "Windows capture probe lock unavailable")?;
    if control
        .worker
        .as_ref()
        .is_some_and(|worker| !worker.is_finished())
    {
        return Err("a Windows capture diagnostic probe is already running".into());
    }
    let probe_mode = control
        .snapshot
        .lock()
        .map_err(|_| "Windows capture status lock unavailable")?
        .mode
        .clone();
    if matches!(probe_mode.as_str(), "starting" | "running" | "stopping") {
        return Err("Wait for the previous Windows capture probe to stop.".into());
    }
    let recording = state
        .recording
        .lock()
        .map_err(|_| "Windows recording control lock unavailable")?;
    let recording_state = recording
        .status
        .lock()
        .map_err(|_| "Windows recording status lock unavailable")?
        .state
        .clone();
    if matches!(
        recording_state.as_str(),
        "starting" | "recording" | "stopping"
    ) || recording
        .worker
        .as_ref()
        .is_some_and(|worker| !worker.is_finished())
    {
        return Err("Stop the Windows recording before starting a diagnostic probe.".into());
    }
    drop(recording);
    if let Some(worker) = control.worker.take() {
        let _ = worker.join();
    }

    let snapshot = Arc::new(Mutex::new(WindowsCaptureProbeStatus {
        mode: "starting".into(),
        raw_media_discarded: true,
        duration_limit_seconds: duration_seconds,
        ..WindowsCaptureProbeStatus::default()
    }));
    let stop = Arc::new(AtomicBool::new(false));
    let worker_snapshot = snapshot.clone();
    let worker_stop = stop.clone();
    let worker = thread::Builder::new()
        .name("proctoring-windows-capture-probe".into())
        .spawn(move || {
            run_probe(
                display_ids,
                camera_device_id,
                system_audio,
                microphone,
                duration_seconds,
                worker_snapshot,
                worker_stop,
            );
        })
        .map_err(|error| format!("could not start Windows capture probe: {error}"))?;
    control.snapshot = snapshot.clone();
    control.stop = Some(stop);
    control.worker = Some(worker);
    drop(control);

    let status = snapshot
        .lock()
        .map_err(|_| "Windows capture status lock unavailable".to_owned())?
        .clone();
    Ok(status)
}

#[tauri::command]
pub fn windows_capture_probe_stop(
    state: State<'_, WindowsCaptureState>,
) -> Result<WindowsCaptureProbeStatus, String> {
    let (stop, worker, snapshot) = {
        let mut control = state
            .control
            .lock()
            .map_err(|_| "Windows capture probe lock unavailable")?;
        if let Some(stop) = &control.stop {
            stop.store(true, Ordering::Relaxed);
        }
        if let Ok(mut status) = control.snapshot.lock() {
            if status.mode == "running" || status.mode == "starting" {
                status.mode = "stopping".into();
            }
        }
        (
            control.stop.take(),
            control.worker.take(),
            control.snapshot.clone(),
        )
    };
    if let Some(stop) = stop {
        stop.store(true, Ordering::Relaxed);
    }
    if let Some(worker) = worker {
        worker
            .join()
            .map_err(|_| "Windows capture probe worker panicked".to_owned())?;
    }
    let status = snapshot
        .lock()
        .map_err(|_| "Windows capture status lock unavailable".to_owned())?
        .clone();
    Ok(status)
}

fn validate_displays(display_ids: &[String], limit: usize) -> Result<(), String> {
    if display_ids.is_empty() || display_ids.len() > limit {
        return Err(format!("Capture requires between 1 and {limit} displays."));
    }
    let unique: HashSet<&str> = display_ids.iter().map(String::as_str).collect();
    if unique.len() != display_ids.len() || display_ids.iter().any(|id| id.trim().is_empty()) {
        return Err("display IDs must be nonempty and unique".into());
    }
    Ok(())
}

fn run_probe(
    display_ids: Vec<String>,
    camera_device_id: Option<String>,
    system_audio: bool,
    microphone: bool,
    duration_seconds: u8,
    snapshot: Arc<Mutex<WindowsCaptureProbeStatus>>,
    stop: Arc<AtomicBool>,
) {
    let started = Instant::now();
    let runtime = CaptureRuntime::start_with_camera(
        &display_ids,
        camera_device_id.as_deref(),
        system_audio,
        microphone,
    );
    let mut runtime = match runtime {
        Ok(runtime) => runtime,
        Err(error) => {
            if let Ok(mut status) = snapshot.lock() {
                status.mode = "failed".into();
                status.last_error = Some(error.to_string());
            }
            return;
        }
    };
    if let Ok(mut status) = snapshot.lock() {
        status.mode = "running".into();
    }

    let limit = Duration::from_secs(duration_seconds as u64);
    while !stop.load(Ordering::Relaxed) && started.elapsed() < limit {
        match runtime.recv_timeout(Duration::from_millis(100)) {
            Ok(packet) => record_packet(&snapshot, packet),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
        let drops = runtime.take_drop_counts();
        if let Ok(mut status) = snapshot.lock() {
            status.dropped_packets = status
                .dropped_packets
                .saturating_add(drops.camera_frames)
                .saturating_add(drops.display_frames)
                .saturating_add(drops.system_audio_chunks)
                .saturating_add(drops.microphone_chunks);
            status.elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        }
    }
    let stop_result = runtime.stop();
    if let Ok(mut status) = snapshot.lock() {
        status.mode = if stop_result.is_ok() {
            "complete"
        } else {
            "failed"
        }
        .into();
        if let Err(error) = stop_result {
            status.last_error = Some(error.to_string());
        }
        status.elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
    }
}

fn record_packet(snapshot: &Arc<Mutex<WindowsCaptureProbeStatus>>, packet: CapturePacket) {
    if let Ok(mut status) = snapshot.lock() {
        match packet {
            CapturePacket::SourceStarted { .. } => {
                status.source_started_events = status.source_started_events.saturating_add(1);
            }
            CapturePacket::CameraFrame { dropped_before, .. } => {
                status.camera_frames = status.camera_frames.saturating_add(1);
                status.dropped_packets = status.dropped_packets.saturating_add(dropped_before);
            }
            CapturePacket::DisplayFrame { dropped_before, .. } => {
                status.display_frames = status.display_frames.saturating_add(1);
                status.dropped_packets = status.dropped_packets.saturating_add(dropped_before);
            }
            CapturePacket::AudioChunk { dropped_before, .. } => {
                status.audio_chunks = status.audio_chunks.saturating_add(1);
                status.dropped_packets = status.dropped_packets.saturating_add(dropped_before);
            }
            CapturePacket::PermissionDenied { reason, .. } => {
                status.permission_denials = status.permission_denials.saturating_add(1);
                status.last_error = Some(reason);
            }
            CapturePacket::SourceUnavailable { reason, .. } => {
                status.unavailable_sources = status.unavailable_sources.saturating_add(1);
                status.last_error = Some(reason);
            }
        }
    }
}
