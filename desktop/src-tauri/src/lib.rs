mod analysis_budget;
#[cfg(any(test, target_os = "windows", target_os = "linux"))]
mod audio_recovery;
mod auth;
mod capture;
#[cfg(feature = "ci-installed-qualification")]
mod demo_bench;
#[cfg(feature = "ci-installed-qualification")]
pub mod demo_recovery;
mod installation;
#[cfg(all(feature = "ci-virtual-capture", target_os = "linux"))]
mod linux_virtual_fmp4;
#[cfg(feature = "ci-virtual-capture")]
pub mod virtual_capture;
#[cfg(all(feature = "ci-virtual-capture", target_os = "windows"))]
mod windows_virtual_fmp4;
#[cfg(all(
    feature = "ci-virtual-capture",
    not(feature = "ci-installed-qualification"),
    not(debug_assertions),
    not(test)
))]
compile_error!("ci-virtual-capture is disabled in optimized app builds");
#[cfg(target_os = "linux")]
mod linux_capture;
#[cfg(target_os = "linux")]
mod linux_capture_runtime;
#[cfg(target_os = "linux")]
mod linux_fmp4;
#[cfg(target_os = "linux")]
mod linux_live_publisher;
#[cfg(target_os = "linux")]
mod linux_machine;
#[cfg(target_os = "linux")]
mod linux_ocr;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod live_policy;
mod live_publisher;
#[cfg(target_os = "macos")]
mod macos_capture;
#[cfg(target_os = "macos")]
mod macos_capture_runtime;
#[cfg(target_os = "macos")]
mod macos_live_publisher;
#[cfg(target_os = "macos")]
mod macos_process_risk;
mod participant_error;
mod portable;
mod recording_preview;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod reviewer_live;
#[cfg(target_os = "windows")]
mod windows_capture;
#[cfg(target_os = "windows")]
mod windows_live_publisher;
// The Windows OCR adapter is platform-independent Rust and its bounded queue
// and frame conversion tests can run on the desktop CI host even when that
// host cannot link the Windows capture backend.
#[cfg(all(test, not(target_os = "windows")))]
#[allow(dead_code)]
#[path = "windows_ocr.rs"]
mod windows_ocr_host_tests;

use participant_error::ParticipantError;
use proctoring_client_core::{FailureReason, Journal, LocalSession, QueuedEvent};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use tauri::{Emitter, Manager, State};
use tauri_plugin_deep_link::DeepLinkExt;
use uuid::Uuid;

#[cfg(feature = "ci-installed-qualification")]
#[tauri::command]
async fn ci_run_virtual_qualification(
    duration_seconds: u64,
    interval_seconds: u64,
    source_sha: String,
) -> Result<virtual_capture::CiReport, String> {
    tokio::task::spawn_blocking(move || {
        match (
            std::env::var("PROCTORING_VIRTUAL_SESSION_ID").ok(),
            std::env::var("PROCTORING_VIRTUAL_SESSION_CREDENTIAL").ok(),
        ) {
            (Some(session_id), Some(credential)) => {
                return virtual_capture::run_ci_against_server(
                    duration_seconds,
                    interval_seconds,
                    "virtualized-ci-only",
                    &source_sha,
                    session_id
                        .parse()
                        .map_err(|_| "invalid synthetic session ID")?,
                    credential,
                    "http://server:8080",
                );
            }
            (None, None) => {}
            _ => return Err("incomplete synthetic Compose admission".into()),
        }
        virtual_capture::run_ci(
            duration_seconds,
            interval_seconds,
            "virtualized-ci-only",
            &source_sha,
        )
    })
    .await
    .map_err(|error| format!("virtual qualification task failed: {error}"))?
}

pub(crate) struct DesktopState {
    pub(crate) journal: Arc<Mutex<Journal>>,
    pub(crate) upload_wakeup: Arc<tokio::sync::Notify>,
    pub(crate) upload_gate: Arc<tokio::sync::Semaphore>,
    pub(crate) upload_progress: proctoring_client_core::upload::UploadProgress,
    pub(crate) recording_transition: Arc<tokio::sync::Mutex<()>>,
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    pub(crate) preview: recording_preview::PreviewBuffer,
}
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct DesktopStatus {
    machine_mode: bool,
    version: &'static str,
    update_channel: &'static str,
    capture: capture::CaptureAvailability,
    integration: IntegrationAvailability,
    authorization: auth::AuthorizationStatus,
    queued_events: i64,
    pending_evidence_uploads: i64,
    confirmed_evidence_uploads: i64,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct IntegrationAvailability {
    state: &'static str,
    blockers: Vec<&'static str>,
}

impl IntegrationAvailability {
    fn current(authorization: &auth::AuthorizationStatus) -> Self {
        let configured = crate::installation::issuer().is_some()
            && crate::installation::client_id().is_some()
            && crate::installation::api_base().is_some();
        let admitted = authorization.state == "admitted";
        Self {
            state: if configured && admitted {
                "ready"
            } else if configured {
                "configured"
            } else {
                "not_configured"
            },
            blockers: if !configured {
                vec![
                    "Obtain the configured distribution from your organizer.",
                    "The host identity provider must register proctoring://oauth/callback.",
                ]
            } else if !admitted {
                vec!["Sign in and admit a recording window before starting capture."]
            } else {
                vec![]
            },
        }
    }
}

fn unix_time() -> Result<i64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .map_err(|e| format!("system clock is before Unix epoch: {e}"))
}

fn app_db_path(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    #[cfg(feature = "ci-installed-qualification")]
    if let Some(path) = demo_bench::database_path() {
        return Ok(path);
    }
    Ok(installation_root(app)?.join("proctoring.sqlite3"))
}

fn installation_root(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    let mut dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    if let Some(config) = installation::get() {
        dir.push(config.namespace());
    }
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

fn open_db(path: PathBuf) -> Result<Journal, String> {
    let media_root = path
        .parent()
        .ok_or_else(|| "app data directory has no parent".to_owned())?
        .join("evidence");
    Journal::open_with_media_root(path, media_root).map_err(|e| e.to_string())
}

#[tauri::command]
fn desktop_status(
    state: State<'_, DesktopState>,
    auth: State<'_, auth::AuthorizationState>,
) -> Result<DesktopStatus, String> {
    let authorization = auth::status(&auth);
    let journal = state
        .journal
        .lock()
        .map_err(|_| "local store lock unavailable")?;
    let queued_events = journal.queued_event_count().map_err(|e| e.to_string())?;
    let (pending_evidence_uploads, confirmed_evidence_uploads) =
        journal.upload_totals().map_err(|e| e.to_string())?;
    Ok(DesktopStatus {
        machine_mode: installation::machine_mode(),
        version: env!("CARGO_PKG_VERSION"),
        update_channel: if portable::enabled() {
            "portable"
        } else {
            option_env!("PROCTORING_UPDATE_CHANNEL").unwrap_or("unconfigured")
        },
        capture: {
            #[cfg(feature = "ci-installed-qualification")]
            if demo_bench::enabled() {
                demo_bench::availability()
            } else {
                capture::availability()
            }
            #[cfg(not(feature = "ci-installed-qualification"))]
            capture::availability()
        },
        integration: IntegrationAvailability::current(&authorization),
        authorization,
        queued_events,
        pending_evidence_uploads,
        confirmed_evidence_uploads,
    })
}

#[tauri::command]
fn local_sessions(state: State<'_, DesktopState>) -> Result<Vec<LocalSession>, String> {
    state
        .journal
        .lock()
        .map_err(|_| "local store lock unavailable")?
        .local_sessions()
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn create_local_session(state: State<'_, DesktopState>) -> Result<LocalSession, String> {
    let created_at = unix_time()?;
    state
        .journal
        .lock()
        .map_err(|_| "local store lock unavailable")?
        .create_draft(Uuid::new_v4(), created_at)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn pending_events(
    state: State<'_, DesktopState>,
    limit: Option<u32>,
) -> Result<Vec<QueuedEvent>, String> {
    state
        .journal
        .lock()
        .map_err(|_| "local store lock unavailable")?
        .pending_events(limit.unwrap_or(100))
        .map_err(|e| e.to_string())
}

fn is_active_capture_state(state: &str) -> bool {
    matches!(
        state,
        "starting" | "recording" | "stopping" | "recovering" | "raw_capture_only"
    )
}

fn recording_active(app: &tauri::AppHandle) -> Result<bool, String> {
    #[cfg(feature = "ci-installed-qualification")]
    if demo_bench::enabled() {
        return app.state::<demo_bench::Bench>().active();
    }
    #[cfg(target_os = "macos")]
    {
        let status = app
            .state::<macos_capture_runtime::MacCaptureState>()
            .status()?;
        Ok(is_active_capture_state(&status.state))
    }
    #[cfg(target_os = "windows")]
    {
        let status = windows_capture::windows_recording_status(app.state())?;
        Ok(is_active_capture_state(&status.state))
    }
    #[cfg(target_os = "linux")]
    {
        let capture = linux_capture::linux_capture_status(app.state())?;
        let recorder = linux_capture::linux_recording_status(app.state())?;
        Ok(is_active_capture_state(capture.state) || is_active_capture_state(&recorder.state))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = app;
        Ok(false)
    }
}

#[tauri::command]
fn close_participant_window(
    window: tauri::Window,
    app: tauri::AppHandle,
    allow_pending: bool,
) -> Result<(), String> {
    if recording_active(&app)? {
        return Err("Stop recording and wait for recovery before closing.".into());
    }
    if !allow_pending {
        let state = app.state::<DesktopState>();
        let journal = state
            .journal
            .lock()
            .map_err(|_| "Local evidence is unavailable.")?;
        let (pending, _) = journal.upload_totals().map_err(|error| error.to_string())?;
        if pending > 0
            || journal
                .has_queued_submissions()
                .map_err(|error| error.to_string())?
        {
            return Err("Evidence is waiting to upload or submit. Confirm before closing.".into());
        }
    }
    window.destroy().map_err(|error| error.to_string())
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn recording_start_guard(
    app: &tauri::AppHandle,
    session_id: Uuid,
) -> Result<tokio::sync::OwnedMutexGuard<()>, String> {
    let state = app.state::<DesktopState>();
    let guard = state
        .recording_transition
        .clone()
        .try_lock_owned()
        .map_err(|_| "A recording or submission is already starting. Try again in a moment.")?;
    let queue = state
        .journal
        .lock()
        .map_err(|_| "Local evidence is unavailable.")?
        .evidence_queue(session_id)
        .map_err(|_| "Could not read this session’s local evidence.")?;
    if queue.submission_requested || queue.submission_locked {
        return Err("This session is queued for submission. Check its upload status before recording again.".into());
    }
    Ok(guard)
}

#[tauri::command]
fn check_update_safety(app: tauri::AppHandle) -> Result<(), ParticipantError> {
    if portable::enabled() {
        return Err(ParticipantError::new(
            FailureReason::UpdateBlocked,
            "Use the organizer's portable package to update this copy.",
        ));
    }
    if recording_active(&app)? {
        return Err(ParticipantError::new(
            FailureReason::UpdateBlocked,
            "Stop recording and wait for local recovery before installing the update.",
        ));
    }
    Ok(())
}

#[tauri::command]
async fn finalize_session(
    app: tauri::AppHandle,
    session_id: String,
) -> Result<auth::SessionCompletionReport, ParticipantError> {
    let session_id =
        Uuid::parse_str(&session_id).map_err(|_| "Session identifier is invalid.".to_owned())?;
    let state = app.state::<DesktopState>();
    let _transition = state
        .recording_transition
        .clone()
        .try_lock_owned()
        .map_err(|_| "A recording or submission is already starting.")?;
    finalize_idle_session(app, session_id).await
}

async fn finalize_idle_session(
    app: tauri::AppHandle,
    session_id: Uuid,
) -> Result<auth::SessionCompletionReport, ParticipantError> {
    if recording_active(&app)? {
        return Err(ParticipantError::new(
            FailureReason::CaptureActive,
            "Stop native capture before finalizing this session.",
        ));
    }
    #[cfg(feature = "ci-installed-qualification")]
    if demo_bench::enabled() {
        // The fixture writes directly to the journal and has no native staging files.
        demo_bench::verify_stopped(&app, session_id)?;
        return auth::complete_session_work(app, session_id, false).await;
    }
    #[cfg(target_os = "macos")]
    app.state::<macos_capture_runtime::MacCaptureState>()
        .reconcile_before_manifest(session_id)
        .await?;
    #[cfg(target_os = "windows")]
    windows_live_publisher::stop_for_capture(&app.state()).await?;
    auth::complete_session_work(app, session_id, false).await
}

#[tauri::command]
async fn cleanup_session_files(
    app: tauri::AppHandle,
    session_id: String,
) -> Result<auth::SessionCompletionReport, ParticipantError> {
    let session_id =
        Uuid::parse_str(&session_id).map_err(|_| "Session identifier is invalid.".to_owned())?;
    if recording_active(&app)? {
        return Err(ParticipantError::new(
            FailureReason::CaptureActive,
            "Stop native capture before removing local files.",
        ));
    }
    auth::complete_session_work(app, session_id, true).await
}

fn process_deep_link(app: &tauri::AppHandle, value: &url::Url) {
    if !installation::machine_mode() && value.scheme() == "proctoring" {
        auth::handle_deep_link(app.clone(), value.as_str().to_owned());
    }
}

pub fn run() {
    installation::startup();
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|_app, _argv, _cwd| {}))
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .on_window_event(|window, event| {
            if window.label() == "main" {
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    api.prevent_close();
                    let _ = window.emit("participant:close-requested", ());
                }
            }
        });
    #[cfg(feature = "ci-installed-qualification")]
    let builder = builder
        .plugin(tauri_plugin_wdio::init())
        .plugin(tauri_plugin_wdio_webdriver::init());
    let builder = builder.setup(|app| {
        if let (Some(config), Some(window)) = (installation::get(), app.get_webview_window("main"))
        {
            window.set_title(&format!("{} — {}", config.display_name, config.issuer))?;
        }
        #[cfg(feature = "ci-installed-qualification")]
        app.manage(demo_bench::Bench::default());
        let mut db = open_db(app_db_path(app.handle()).map_err(std::io::Error::other)?)
            .map_err(std::io::Error::other)?;
        let upload_wakeup = Arc::new(tokio::sync::Notify::new());
        let notifier = Arc::clone(&upload_wakeup);
        db.set_segment_ready_callback(move || {
            notifier.notify_waiters();
            notifier.notify_one();
        });
        app.manage(DesktopState {
            journal: Arc::new(Mutex::new(db)),
            upload_wakeup,
            upload_gate: Arc::new(tokio::sync::Semaphore::new(2)),
            upload_progress: Default::default(),
            recording_transition: Arc::new(tokio::sync::Mutex::new(())),
            #[cfg(any(target_os = "linux", target_os = "windows"))]
            preview: recording_preview::PreviewBuffer::default(),
        });
        app.manage(auth::AuthorizationState::default());
        app.manage(live_publisher::LivePublisherState::default());
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        app.manage(reviewer_live::ReviewerLive::default());
        auth::start_background_sync(app.handle().clone());
        #[cfg(target_os = "macos")]
        {
            let evidence_root = installation_root(app.handle())
                .map_err(std::io::Error::other)?
                .join("evidence");
            let journal = Arc::clone(&app.state::<DesktopState>().journal);
            let capture = macos_capture_runtime::MacCaptureState::new(journal, evidence_root)
                .map_err(std::io::Error::other)?;
            app.manage(capture);
            app.manage(macos_live_publisher::MacLivePublisherState::default());
        }
        #[cfg(target_os = "windows")]
        app.manage(windows_capture::WindowsCaptureState::default());
        #[cfg(target_os = "windows")]
        app.manage(windows_live_publisher::WindowsLivePublisherState::default());
        #[cfg(target_os = "linux")]
        app.manage(linux_capture::LinuxCaptureState::default());
        #[cfg(target_os = "linux")]
        app.manage(linux_live_publisher::LinuxLivePublisherState::default());
        #[cfg(target_os = "linux")]
        if installation::machine_mode() {
            linux_machine::listen(app.handle().clone())?;
            return Ok(());
        }
        #[cfg(any(target_os = "linux", all(debug_assertions, target_os = "windows")))]
        if !portable::enabled() {
            app.deep_link().register_all()?;
        }
        if let Some(urls) = app.deep_link().get_current()? {
            for value in &urls {
                process_deep_link(app.handle(), value);
            }
        }
        let handle = app.handle().clone();
        app.deep_link().on_open_url(move |event| {
            for value in event.urls() {
                process_deep_link(&handle, &value);
            }
        });
        Ok(())
    });
    #[cfg(target_os = "windows")]
    let app = builder.invoke_handler(tauri::generate_handler![
        desktop_status,
        recording_preview::read_recording_preview,
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        live_policy::recording_policy,
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        reviewer_live::reviewer_live_status,
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        reviewer_live::set_reviewer_live,
        check_update_safety,
        close_participant_window,
        local_sessions,
        create_local_session,
        pending_events,
        auth::authorization_status,
        auth::begin_authorization,
        auth::reopen_authorization,
        auth::retry_admission,
        auth::restore_saved_authorization,
        auth::cancel_authorization,
        auth::sync_session,
        auth::upload_status,
        auth::retry_uploads,
        auth::set_submission_requested,
        finalize_session,
        cleanup_session_files,
        live_publisher::live_publisher_status,
        live_publisher::live_publisher_start,
        live_publisher::live_publisher_renew,
        live_publisher::live_publisher_stop,
        windows_capture::windows_capture_devices,
        windows_capture::windows_capture_probe_start,
        windows_capture::windows_capture_probe_stop,
        windows_capture::windows_capture_probe_status,
        windows_capture::windows_recording_start,
        windows_capture::windows_recording_status,
        windows_capture::windows_recording_stop,
        windows_capture::windows_gaze_calibration_status,
        windows_capture::windows_gaze_calibration_start,
        windows_capture::windows_gaze_calibration_cancel,
        windows_capture::windows_gaze_calibration_close,
        windows_live_publisher::windows_live_publisher_status,
        windows_live_publisher::windows_live_publisher_start,
        windows_live_publisher::windows_live_publisher_stop,
        #[cfg(feature = "ci-installed-qualification")]
        ci_run_virtual_qualification,
        #[cfg(feature = "ci-installed-qualification")]
        demo_bench::demo_devices,
        #[cfg(feature = "ci-installed-qualification")]
        demo_bench::demo_recording_status,
        #[cfg(feature = "ci-installed-qualification")]
        demo_bench::demo_start_recording,
        #[cfg(feature = "ci-installed-qualification")]
        demo_bench::demo_stop_recording
    ]);
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    let app = builder.invoke_handler(tauri::generate_handler![
        desktop_status,
        recording_preview::read_recording_preview,
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        live_policy::recording_policy,
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        reviewer_live::reviewer_live_status,
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        reviewer_live::set_reviewer_live,
        check_update_safety,
        close_participant_window,
        local_sessions,
        create_local_session,
        pending_events,
        auth::authorization_status,
        auth::begin_authorization,
        auth::reopen_authorization,
        auth::retry_admission,
        auth::restore_saved_authorization,
        auth::cancel_authorization,
        auth::sync_session,
        auth::upload_status,
        auth::retry_uploads,
        auth::set_submission_requested,
        finalize_session,
        cleanup_session_files,
        live_publisher::live_publisher_status,
        live_publisher::live_publisher_start,
        live_publisher::live_publisher_renew,
        live_publisher::live_publisher_stop
    ]);
    #[cfg(target_os = "linux")]
    let app = builder.invoke_handler(tauri::generate_handler![
        desktop_status,
        recording_preview::read_recording_preview,
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        live_policy::recording_policy,
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        reviewer_live::reviewer_live_status,
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        reviewer_live::set_reviewer_live,
        check_update_safety,
        close_participant_window,
        local_sessions,
        create_local_session,
        pending_events,
        auth::authorization_status,
        auth::begin_authorization,
        auth::reopen_authorization,
        auth::retry_admission,
        auth::restore_saved_authorization,
        auth::cancel_authorization,
        auth::sync_session,
        auth::upload_status,
        auth::retry_uploads,
        auth::set_submission_requested,
        finalize_session,
        cleanup_session_files,
        live_publisher::live_publisher_status,
        live_publisher::live_publisher_start,
        live_publisher::live_publisher_renew,
        live_publisher::live_publisher_stop,
        linux_capture::linux_list_x11_displays,
        linux_capture::linux_audio_devices,
        linux_capture::linux_camera_devices,
        linux_capture::linux_start_recording,
        linux_capture::linux_recording_status,
        linux_capture::linux_stop_recording,
        linux_capture::linux_gaze_calibration_status,
        linux_capture::linux_gaze_calibration_start,
        linux_capture::linux_gaze_calibration_cancel,
        linux_capture::linux_gaze_calibration_close,
        linux_capture::linux_begin_raw_capture,
        linux_capture::linux_start_audio_source,
        linux_capture::linux_capture_status,
        linux_capture::linux_end_raw_capture,
        linux_live_publisher::linux_live_publisher_status,
        linux_live_publisher::linux_live_publisher_start,
        linux_live_publisher::linux_live_publisher_stop,
        #[cfg(feature = "ci-installed-qualification")]
        ci_run_virtual_qualification,
        #[cfg(feature = "ci-installed-qualification")]
        demo_bench::demo_devices,
        #[cfg(feature = "ci-installed-qualification")]
        demo_bench::demo_recording_status,
        #[cfg(feature = "ci-installed-qualification")]
        demo_bench::demo_start_recording,
        #[cfg(feature = "ci-installed-qualification")]
        demo_bench::demo_stop_recording
    ]);
    #[cfg(target_os = "macos")]
    let app = builder.invoke_handler(tauri::generate_handler![
        desktop_status,
        recording_preview::read_recording_preview,
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        live_policy::recording_policy,
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        reviewer_live::reviewer_live_status,
        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        reviewer_live::set_reviewer_live,
        check_update_safety,
        close_participant_window,
        local_sessions,
        create_local_session,
        pending_events,
        auth::authorization_status,
        auth::begin_authorization,
        auth::reopen_authorization,
        auth::retry_admission,
        auth::restore_saved_authorization,
        auth::cancel_authorization,
        auth::sync_session,
        auth::upload_status,
        auth::retry_uploads,
        auth::set_submission_requested,
        finalize_session,
        cleanup_session_files,
        live_publisher::live_publisher_status,
        live_publisher::live_publisher_start,
        live_publisher::live_publisher_renew,
        live_publisher::live_publisher_stop,
        macos_capture_runtime::mac_capture_devices,
        macos_capture_runtime::mac_capture_status,
        macos_capture_runtime::mac_capture_start,
        macos_capture_runtime::mac_capture_stop,
        macos_capture_runtime::mac_gaze_calibration_status,
        macos_capture_runtime::mac_gaze_calibration_start,
        macos_capture_runtime::mac_gaze_calibration_cancel,
        macos_capture_runtime::mac_gaze_calibration_close,
        macos_live_publisher::mac_live_publisher_status,
        macos_live_publisher::mac_live_publisher_start,
        macos_live_publisher::mac_live_publisher_stop,
        #[cfg(feature = "ci-installed-qualification")]
        ci_run_virtual_qualification,
        #[cfg(feature = "ci-installed-qualification")]
        demo_bench::demo_devices,
        #[cfg(feature = "ci-installed-qualification")]
        demo_bench::demo_recording_status,
        #[cfg(feature = "ci-installed-qualification")]
        demo_bench::demo_start_recording,
        #[cfg(feature = "ci-installed-qualification")]
        demo_bench::demo_stop_recording
    ]);
    app.run(tauri::generate_context!())
        .expect("run proctoring desktop");
}
