mod auth;
mod capture;
#[cfg(target_os = "linux")]
mod linux_capture;
#[cfg(target_os = "linux")]
mod linux_capture_runtime;
#[cfg(target_os = "linux")]
mod linux_live_publisher;
#[cfg(target_os = "linux")]
mod linux_ocr;
mod live_publisher;
#[cfg(target_os = "macos")]
mod macos_capture;
#[cfg(target_os = "macos")]
mod macos_capture_runtime;
#[cfg(target_os = "macos")]
mod macos_live_publisher;
#[cfg(target_os = "macos")]
mod macos_process_risk;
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

use proctoring_client_core::{Journal, LocalSession, QueuedEvent};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use tauri::{Manager, State};
use tauri_plugin_deep_link::DeepLinkExt;
use uuid::Uuid;

pub(crate) struct DesktopState {
    pub(crate) journal: Arc<Mutex<Journal>>,
}
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct DesktopStatus {
    version: &'static str,
    update_channel: &'static str,
    capture: capture::CaptureAvailability,
    integration: IntegrationAvailability,
    authorization: auth::AuthorizationStatus,
    queued_events: i64,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct IntegrationAvailability {
    state: &'static str,
    blockers: Vec<&'static str>,
}

impl IntegrationAvailability {
    fn current() -> Self {
        let configured = option_env!("PROCTORING_OIDC_ISSUER").is_some()
            && option_env!("PROCTORING_OIDC_CLIENT_ID").is_some()
            && option_env!("PROCTORING_API_BASE").is_some();
        Self {
            state: if configured {
                "configured"
            } else {
                "not_configured"
            },
            blockers: if configured {
                vec!["The host identity provider must register proctoring://oauth/callback."]
            } else {
                vec![
                    "Set PROCTORING_OIDC_ISSUER, PROCTORING_OIDC_CLIENT_ID, and PROCTORING_API_BASE in the branded build.",
                    "The host identity provider must register proctoring://oauth/callback.",
                ]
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
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir.join("proctoring.sqlite3"))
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
    let queued_events = state
        .journal
        .lock()
        .map_err(|_| "local store lock unavailable")?
        .queued_event_count()
        .map_err(|e| e.to_string())?;
    Ok(DesktopStatus {
        version: env!("CARGO_PKG_VERSION"),
        update_channel: option_env!("PROCTORING_UPDATE_CHANNEL").unwrap_or("unconfigured"),
        capture: capture::availability(),
        integration: IntegrationAvailability::current(),
        authorization: auth::status(&auth),
        queued_events,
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

#[tauri::command]
async fn finalize_session(
    app: tauri::AppHandle,
    session_id: String,
) -> Result<auth::SessionCompletionReport, String> {
    let session_id =
        Uuid::parse_str(&session_id).map_err(|_| "Session identifier is invalid.".to_owned())?;
    #[cfg(target_os = "macos")]
    {
        let capture = app.state::<macos_capture_runtime::MacCaptureState>();
        let status = capture.status()?;
        if matches!(
            status.state.as_str(),
            "recovering" | "starting" | "recording" | "stopping"
        ) {
            return Err("Stop native capture before finalizing this session.".into());
        }
        capture.reconcile_before_manifest(session_id).await?;
    }
    #[cfg(target_os = "linux")]
    {
        let capture = app.state::<linux_capture::LinuxCaptureState>();
        let status = linux_capture::linux_recording_status(capture)?;
        if status.state == "recording" {
            return Err("Stop native capture before finalizing this session.".into());
        }
    }
    #[cfg(target_os = "windows")]
    {
        let capture = app.state::<windows_capture::WindowsCaptureState>();
        let status = windows_capture::windows_recording_status(capture)?;
        if matches!(status.state.as_str(), "starting" | "recording" | "stopping") {
            return Err("Stop Windows native capture before finalizing this session.".into());
        }
        let publisher = app.state::<windows_live_publisher::WindowsLivePublisherState>();
        windows_live_publisher::stop_for_capture(&publisher).await?;
    }
    auth::complete_session_work(app, session_id).await
}

fn process_deep_link(app: &tauri::AppHandle, value: &url::Url) {
    if value.scheme() == "proctoring" {
        auth::handle_deep_link(app.clone(), value.as_str().to_owned());
    }
}

pub fn run() {
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|_app, _argv, _cwd| {}))
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            let db = open_db(app_db_path(app.handle()).map_err(std::io::Error::other)?)
                .map_err(std::io::Error::other)?;
            app.manage(DesktopState {
                journal: Arc::new(Mutex::new(db)),
            });
            app.manage(auth::AuthorizationState::default());
            app.manage(live_publisher::LivePublisherState::default());
            auth::start_background_sync(app.handle().clone());
            #[cfg(target_os = "macos")]
            {
                let evidence_root = app
                    .path()
                    .app_data_dir()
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
            #[cfg(any(target_os = "linux", all(debug_assertions, target_os = "windows")))]
            app.deep_link().register_all()?;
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
        local_sessions,
        create_local_session,
        pending_events,
        auth::authorization_status,
        auth::begin_authorization,
        auth::sync_session,
        finalize_session,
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
        windows_live_publisher::windows_live_publisher_stop
    ]);
    #[cfg(not(target_os = "windows"))]
    let app = builder.invoke_handler(tauri::generate_handler![
        desktop_status,
        local_sessions,
        create_local_session,
        pending_events,
        auth::authorization_status,
        auth::begin_authorization,
        auth::sync_session,
        finalize_session,
        live_publisher::live_publisher_status,
        live_publisher::live_publisher_start,
        live_publisher::live_publisher_renew,
        live_publisher::live_publisher_stop
    ]);
    #[cfg(target_os = "linux")]
    let app = app.invoke_handler(tauri::generate_handler![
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
        linux_live_publisher::linux_live_publisher_stop
    ]);
    #[cfg(target_os = "macos")]
    let app = app.invoke_handler(tauri::generate_handler![
        desktop_status,
        local_sessions,
        create_local_session,
        pending_events,
        auth::authorization_status,
        auth::begin_authorization,
        auth::sync_session,
        finalize_session,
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
        macos_live_publisher::mac_live_publisher_stop
    ]);
    app.run(tauri::generate_context!())
        .expect("run proctoring desktop");
}
