//! Installed qualification only. Supplies deterministic media to the real
//! participant session, journal, upload worker, and submission flow.

use crate::participant_error::ParticipantError;
use crate::{capture::CaptureAvailability, live_policy::RecordingPolicy, DesktopState};
use proctoring_client_core::{FailureReason, Journal};
use proctoring_contracts::{CoverageRange, CoverageState};
use serde::Serialize;
use std::{
    fs::{self, File},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tauri::{AppHandle, Manager, State};
use tokio::{sync::oneshot, task::JoinHandle, time::Instant};
use uuid::Uuid;

const WINDOW_MS: i64 = 3_000;
const CAPTURE_EVENT: &[u8] = b"{\"input\":\"virtual\"}";
const SOURCES: [Source; 3] = [
    Source {
        id: "display:demo",
        label: "Demo display",
        kind: "display",
        file: "display.mp4",
    },
    Source {
        id: "camera:demo",
        label: "Demo camera",
        kind: "camera",
        file: "camera.mp4",
    },
    Source {
        id: "microphone:demo",
        label: "Demo microphone",
        kind: "microphone",
        file: "microphone.mp4",
    },
];

#[derive(Clone, Copy, Serialize)]
pub(crate) struct Source {
    id: &'static str,
    label: &'static str,
    kind: &'static str,
    #[serde(skip)]
    file: &'static str,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Status {
    state: &'static str,
    session_id: Option<Uuid>,
    recording_id: Option<Uuid>,
    source_ids: Vec<&'static str>,
    imported_segments: u64,
    coverage_records: u64,
    last_error: Option<String>,
    origin_nanoseconds: Option<u64>,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            state: "idle",
            session_id: None,
            recording_id: None,
            source_ids: Vec::new(),
            imported_segments: 0,
            coverage_records: 0,
            last_error: None,
            origin_nanoseconds: None,
        }
    }
}

struct Worker {
    stop: oneshot::Sender<()>,
    join: JoinHandle<()>,
}

#[derive(Default)]
struct Runtime {
    status: Status,
    worker: Option<Worker>,
}

#[derive(Default)]
pub(crate) struct Bench(Arc<Mutex<Runtime>>);

fn directory() -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os("PROCTORING_DEMO_STATE")?);
    path.is_absolute().then_some(path)
}

pub(crate) fn enabled() -> bool {
    directory().is_some()
}

pub(crate) fn availability() -> CaptureAvailability {
    CaptureAvailability {
        state: "available",
        platform: "virtual",
        required_sources: vec!["display", "camera", "microphone"],
        note: "Virtual-source qualification",
    }
}

pub(crate) fn database_path() -> Option<PathBuf> {
    directory().map(|dir| dir.join("proctoring.sqlite3"))
}

pub(crate) fn verify_stopped(app: &AppHandle, session: Uuid) -> Result<(), String> {
    let state = app.state::<DesktopState>();
    let journal = state.journal.lock().map_err(|error| error.to_string())?;
    let last_event = journal
        .latest_event_time_ms(session)
        .map_err(|error| error.to_string())?;
    let stopped = journal
        .event_exists_exact(session, "capture.stopped", last_event, CAPTURE_EVENT)
        .map_err(|error| error.to_string())?;
    if !stopped {
        return Err("The demo recording has no durable Stop event.".into());
    }
    Ok(())
}

pub(crate) fn browser_handoff(url: &url::Url) -> Result<bool, String> {
    let Some(dir) = directory() else {
        return Ok(false);
    };
    let temporary = dir.join("browser-url.tmp");
    fs::write(&temporary, url.as_str())
        .and_then(|_| fs::rename(temporary, dir.join("browser-url")))
        .map_err(|_| "Could not hand sign-in to the demo browser.".to_owned())?;
    Ok(true)
}

fn check_enabled() -> Result<PathBuf, String> {
    directory().ok_or_else(|| "Virtual-source demo is disabled.".into())
}

#[tauri::command]
pub(crate) fn demo_devices() -> Result<[Source; 3], String> {
    check_enabled()?;
    Ok(SOURCES)
}

#[tauri::command]
pub(crate) fn demo_recording_status(state: State<'_, Bench>) -> Result<Status, String> {
    check_enabled()?;
    state.status()
}

impl Bench {
    pub(crate) fn status(&self) -> Result<Status, String> {
        self.0
            .lock()
            .map(|runtime| runtime.status.clone())
            .map_err(|error| error.to_string())
    }

    pub(crate) fn active(&self) -> Result<bool, String> {
        Ok(crate::is_active_capture_state(self.status()?.state))
    }
}

#[tauri::command]
pub(crate) async fn demo_start_recording(
    app: AppHandle,
    state: State<'_, Bench>,
    session_id: Uuid,
    source_ids: Vec<String>,
    reviewer_live: bool,
    expected_policy: RecordingPolicy,
) -> Result<Status, ParticipantError> {
    let directory = check_enabled()?;
    let _transition = crate::recording_start_guard(&app, session_id)?;
    let live =
        crate::live_policy::check_start(session_id, true, reviewer_live, Some(&expected_policy))
            .await?;
    if live.enabled || live.policy.required {
        return Err("The demo tenant only qualifies local evidence recording.".into());
    }
    if source_ids.len() != SOURCES.len()
        || SOURCES.iter().any(|source| {
            !source_ids.iter().any(|id| id == source.id) || !directory.join(source.file).is_file()
        })
    {
        return Err("Refresh the demo recording sources before starting.".into());
    }

    let mut runtime = state.0.lock().map_err(|error| error.to_string())?;
    if crate::is_active_capture_state(runtime.status.state) {
        return Err("A demo recording is already running.".into());
    }
    let recording_id = Uuid::new_v4();
    let journal = app.state::<DesktopState>().journal.clone();
    let (origin, indices, deadline) = {
        let mut journal = journal.lock().map_err(|error| error.to_string())?;
        let session = journal
            .local_sessions()
            .map_err(|error| error.to_string())?
            .into_iter()
            .find(|row| row.id == session_id.to_string() && row.status == "admitted")
            .ok_or("The demo recording requires an admitted session.")?;
        if crate::unix_time()? + WINDOW_MS / 1_000 >= session.recording_deadline {
            return Err("The recording window is ending.".into());
        }
        let existing = journal
            .session_segments(session_id)
            .map_err(|error| error.to_string())?;
        let indices = SOURCES.map(|source| {
            existing
                .iter()
                .filter(|segment| segment.registration.source_id == source.id)
                .map(|segment| segment.registration.segment_index + 1)
                .max()
                .unwrap_or(0)
        });
        let origin = journal
            .latest_event_time_ms(session_id)
            .map_err(|error| error.to_string())?
            + 1_000;
        journal
            .append_event_next(session_id, "capture.started", origin, CAPTURE_EVENT)
            .map_err(|error| error.to_string())?;
        (origin, indices, session.recording_deadline)
    };
    runtime.status = Status {
        state: "recording",
        session_id: Some(session_id),
        recording_id: Some(recording_id),
        source_ids: SOURCES.iter().map(|source| source.id).collect(),
        ..Status::default()
    };
    let (stop, receiver) = oneshot::channel();
    let control = state.0.clone();
    let join = tokio::spawn(async move {
        let outcome = record(
            directory, journal, session_id, origin, indices, deadline, receiver, &control,
        )
        .await;
        if let Ok(mut runtime) = control.lock() {
            runtime.status.state = if outcome.is_ok() { "idle" } else { "failed" };
            runtime.status.last_error = outcome.err();
            runtime.status.recording_id = None;
        }
    });
    runtime.worker = Some(Worker { stop, join });
    Ok(runtime.status.clone())
}

#[tauri::command]
pub(crate) async fn demo_stop_recording(
    state: State<'_, Bench>,
    recording_id: Uuid,
) -> Result<Status, ParticipantError> {
    check_enabled()?;
    let worker = {
        let mut runtime = state.0.lock().map_err(|error| error.to_string())?;
        if runtime.status.recording_id != Some(recording_id) || runtime.status.state != "recording"
        {
            return Err(ParticipantError::new(
                FailureReason::RecordingChanged,
                "The demo recording changed before it could be stopped.",
            ));
        }
        runtime.status.state = "stopping";
        runtime
            .worker
            .take()
            .ok_or("The demo capture worker is unavailable.")?
    };
    let _ = worker.stop.send(());
    worker.join.await.map_err(|error| error.to_string())?;
    Ok(state.status()?)
}

async fn record(
    directory: PathBuf,
    journal: Arc<Mutex<Journal>>,
    session: Uuid,
    origin: i64,
    first_indices: [u64; 3],
    deadline: i64,
    mut stop: oneshot::Receiver<()>,
    state: &Arc<Mutex<Runtime>>,
) -> Result<(), String> {
    let clock = Instant::now();
    let mut window = 0;
    loop {
        if crate::unix_time()? + WINDOW_MS / 1_000 >= deadline {
            break;
        }
        let start = origin + WINDOW_MS * window;
        let end = start + WINDOW_MS;
        tokio::select! {
            _ = &mut stop => break,
            _ = tokio::time::sleep_until(clock + Duration::from_millis((end - origin) as u64)) => (),
        }
        let files = directory.clone();
        let output = journal.clone();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            let mut output = output.lock().map_err(|error| error.to_string())?;
            for (source, first_index) in SOURCES.iter().zip(first_indices) {
                let file =
                    File::open(files.join(source.file)).map_err(|error| error.to_string())?;
                let mime = if source.kind == "microphone" {
                    "audio/mp4"
                } else {
                    "video/mp4"
                };
                output
                    .finalize_segment(
                        session,
                        Uuid::new_v4(),
                        source.id,
                        first_index + window as u64,
                        start,
                        end,
                        mime,
                        file,
                    )
                    .map_err(|error| error.to_string())?;
                output
                    .record_coverage(
                        session,
                        &CoverageRange {
                            source_id: source.id.into(),
                            started_at_ms: start,
                            ended_at_ms: end,
                            state: CoverageState::Captured,
                        },
                    )
                    .map_err(|error| error.to_string())?;
            }
            Ok(())
        })
        .await
        .map_err(|error| error.to_string())??;
        {
            let mut runtime = state.lock().map_err(|error| error.to_string())?;
            runtime.status.imported_segments += SOURCES.len() as u64;
            runtime.status.coverage_records += SOURCES.len() as u64;
        }
        window += 1;
    }
    let mut journal = journal.lock().map_err(|error| error.to_string())?;
    journal
        .append_event_next(
            session,
            "capture.stopped",
            origin + WINDOW_MS * window + 1,
            CAPTURE_EVENT,
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}
