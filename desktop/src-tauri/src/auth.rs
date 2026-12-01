//! Rust-owned external-browser OIDC authorization and session admission.
//!
//! Access tokens and session credentials never cross the Tauri IPC boundary.
//! Session credentials and the resumable admission key are stored in the OS
//! credential store; authorization state and PKCE verifier are stored there
//! too so the callback survives an app restart.

use crate::DesktopState;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use keyring::Entry;
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
use proctoring_analysis_runtime::gaze::GazeCalibration;
use proctoring_client_core::{
    upload::{
        seal_received_session, sync_pending_events, upload_next_ready, upload_pending_batch,
        UploadConfig, UploadError,
    },
    Journal, LocalSession,
};
use proctoring_contracts::{AdmissionRequest, AdmissionResponse, SessionManifestReceipt};
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
use proctoring_contracts::{
    ProcessRiskPolicySpec, SessionCapabilities, MAX_PROCESS_RISK_POLICY_JSON_BYTES,
};
use rand::{rngs::OsRng, RngCore};
use reqwest::{redirect::Policy, Client};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tauri::{AppHandle, Manager, State};
use tauri_plugin_opener::OpenerExt;
use url::Url;
use uuid::Uuid;
use zeroize::{Zeroize, Zeroizing};

const KEYRING_SERVICE: &str = match option_env!("PROCTORING_KEYRING_SERVICE") {
    Some(service) => service,
    None => "by.beloai.proctoring",
};
const REDIRECT_URI: &str = "proctoring://oauth/callback";
const PENDING_FLOW_USER: &str = "pending-oauth-flow";
const AUTHORIZATION_TTL_SECS: i64 = 10 * 60;
const ACCESS_TOKEN_REUSE_SKEW_SECS: i64 = 30;
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
const MAX_GAZE_CALIBRATION_JSON_BYTES: usize = 2_048;

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PersistedGazeCalibration {
    session_id: Uuid,
    display_id: String,
    calibration: GazeCalibration,
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
pub(crate) fn store_gaze_calibration(
    session_id: Uuid,
    display_id: &str,
    calibration: &GazeCalibration,
) -> Result<(), String> {
    if display_id.is_empty() || display_id.len() > 128 || display_id.chars().any(char::is_control) {
        return Err("Selected display identifier is invalid.".into());
    }
    calibration
        .validate()
        .map_err(|_| "Fitted gaze calibration is invalid.".to_owned())?;
    let persisted = PersistedGazeCalibration {
        session_id,
        display_id: display_id.to_owned(),
        calibration: calibration.clone(),
    };
    let serialized = Zeroizing::new(
        serde_json::to_string(&persisted)
            .map_err(|_| "Could not serialize gaze calibration.".to_owned())?,
    );
    if serialized.len() > MAX_GAZE_CALIBRATION_JSON_BYTES {
        return Err("Gaze calibration exceeds the OS credential-store bound.".into());
    }
    write_keyring_entry(
        &format!("gaze-calibration:{session_id}"),
        serialized.as_str(),
    )
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
pub(crate) fn cached_gaze_calibration(
    session_id: Uuid,
    display_id: &str,
) -> Result<Option<GazeCalibration>, String> {
    let Some(serialized) = read_keyring_entry(&format!("gaze-calibration:{session_id}"))? else {
        return Ok(None);
    };
    if serialized.len() > MAX_GAZE_CALIBRATION_JSON_BYTES {
        return Err("Saved gaze calibration exceeds the supported size.".into());
    }
    let persisted: PersistedGazeCalibration = serde_json::from_str(&serialized)
        .map_err(|_| "Saved gaze calibration is invalid.".to_owned())?;
    if persisted.session_id != session_id || persisted.display_id != display_id {
        return Ok(None);
    }
    persisted
        .calibration
        .validate()
        .map_err(|_| "Saved gaze calibration is invalid.".to_owned())?;
    Ok(Some(persisted.calibration))
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthorizationStatus {
    pub state: String,
    pub message: String,
    pub session_id: Option<String>,
}

impl Default for AuthorizationStatus {
    fn default() -> Self {
        Self {
            state: "signed_out".into(),
            message: "No participant session has been admitted.".into(),
            session_id: None,
        }
    }
}

#[derive(Default)]
pub struct AuthorizationState(Mutex<AuthorizationStatus>);

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSyncReport {
    pub acknowledged_events: Option<i64>,
    pub confirmed_segments: usize,
    pub failed_segments: usize,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCompletionReport {
    pub manifest: SessionManifestReceipt,
    pub cleaned_segments: usize,
}

pub async fn complete_session_work(
    app: AppHandle,
    session_id: Uuid,
) -> Result<SessionCompletionReport, String> {
    let api_base = option_env!("PROCTORING_API_BASE")
        .ok_or_else(|| "This branded build has no proctoring API configured.".to_owned())?
        .to_owned();
    let state = app.state::<DesktopState>();
    let journal = state.journal.clone();
    let upload_permit = state
        .upload_gate
        .clone()
        .acquire_many_owned(2)
        .await
        .map_err(|_| "Transfer worker is unavailable.".to_owned())?;
    #[cfg(target_os = "windows")]
    let windows_evidence_root = app
        .path()
        .app_data_dir()
        .map_err(|error| error.to_string())?
        .join("evidence")
        .join("windows");
    let report = tauri::async_runtime::spawn_blocking(move || -> Result<SessionCompletionReport, String> {
        let _upload_permit = upload_permit;
        let local_status = journal
            .lock()
            .map_err(|_| "Local session journal is unavailable.".to_owned())?
            .local_sessions()
            .map_err(|_| "Could not read the admitted session.".to_owned())?
            .into_iter()
            .find(|session| session.id == session_id.to_string())
            .map(|session| session.status)
            .ok_or_else(|| "Session is not present in the local journal.".to_owned())?;
        if local_status == "completed" {
            let manifest = journal
                .lock()
                .map_err(|_| "Local session journal is unavailable.".to_owned())?
                .confirmed_manifest_receipt(session_id)
                .map_err(|_| "Confirmed local manifest is unavailable.".to_owned())?
                .ok_or_else(|| "Completed local session has no confirmed manifest.".to_owned())?;
            let cleaned_segments = journal
                .lock()
                .map_err(|_| "Local session journal is unavailable.".to_owned())?
                .cleanup_confirmed_segments(session_id)
                .map_err(|_| "Local cleanup could not be retried.".to_owned())?;
            cleanup_session_keyring(session_id);
            #[cfg(target_os = "windows")]
            crate::windows_capture::cleanup_confirmed_staging(
                session_id,
                &windows_evidence_root,
                &journal,
            )?;
            return Ok(SessionCompletionReport {
                manifest,
                cleaned_segments,
            });
        }
        ensure_upload_window(&journal, session_id)?;
        let credential = Zeroizing::new(
            read_keyring_entry(&format!("session:{session_id}"))?
                .ok_or_else(|| "No admitted credential exists for this session.".to_owned())?,
        );
        let config = interactive_upload_config(api_base);
        let manifest = seal_received_session(&journal, session_id, credential.as_str(), &config)
            .map_err(|error| match error {
                UploadError::PendingEvidence => "Evidence is still queued. Leave the app open and finalize after the pending count reaches zero.".to_owned(),
                _ => "Session completion failed; local evidence remains available.".to_owned(),
            })?;
        let cleaned_segments = journal
            .lock()
            .map_err(|_| "Local session journal is unavailable.".to_owned())?
            .cleanup_confirmed_segments(session_id)
            .map_err(|_| {
                "The server confirmed completion, but local cleanup must be retried.".to_owned()
            })?;
        cleanup_session_keyring(session_id);
        #[cfg(target_os = "windows")]
        crate::windows_capture::cleanup_confirmed_staging(
            session_id,
            &windows_evidence_root,
            &journal,
        )?;
        Ok(SessionCompletionReport {
            manifest,
            cleaned_segments,
        })
    })
    .await
    .map_err(|_| "Completion worker stopped; local evidence remains available.".to_owned())??;
    let completed_session_id = session_id.to_string();
    if let Ok(mut authorization) = app.state::<AuthorizationState>().0.lock() {
        if authorization.session_id.as_deref() == Some(completed_session_id.as_str()) {
            authorization.state = "completed".into();
            authorization.message =
                "Session finalized. Sign in again to admit another recording.".into();
            authorization.session_id = None;
        }
    }
    Ok(report)
}

/// Run two separate media workers. A slow PUT holds only its own slot;
/// the other worker can claim another object and commit its receipt promptly.
pub fn start_background_sync(app: AppHandle) {
    let Some(api_base) = option_env!("PROCTORING_API_BASE") else {
        return;
    };
    let admission_app = app.clone();
    tauri::async_runtime::spawn(async move {
        resume_pending_admission(&admission_app).await;
        restore_local_admission(
            &admission_app.state::<DesktopState>(),
            &admission_app.state::<AuthorizationState>(),
        );
    });
    let next_session = Arc::new(AtomicUsize::new(0));
    for _ in 0..2 {
        tauri::async_runtime::spawn(run_background_sync(
            app.clone(),
            api_base,
            next_session.clone(),
            false,
        ));
    }
    tauri::async_runtime::spawn(run_background_sync(
        app,
        api_base,
        Arc::new(AtomicUsize::new(0)),
        true,
    ));
}

async fn run_background_sync(
    app: AppHandle,
    api_base: &'static str,
    next_session: Arc<AtomicUsize>,
    events_only: bool,
) {
    let wakeup = app.state::<DesktopState>().upload_wakeup.clone();
    let gate = app.state::<DesktopState>().upload_gate.clone();
    let mut cadence = tokio::time::interval(Duration::from_secs(if events_only { 5 } else { 3 }));
    cadence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = cadence.tick() => {},
            _ = wakeup.notified(), if !events_only => {},
        }
        loop {
            let Ok(permit) = gate.clone().acquire_owned().await else {
                return;
            };
            let app = app.clone();
            let next_session = next_session.clone();
            let did_work = tauri::async_runtime::spawn_blocking(move || {
                let _permit = permit;
                let state = app.state::<DesktopState>();
                let now = unix_time().unwrap_or(i64::MAX);
                let mut candidates = state.journal.lock().ok()?.active_sync_sessions().ok()?;
                if candidates.is_empty() {
                    return None;
                }
                let start = next_session.fetch_add(1, Ordering::Relaxed) % candidates.len();
                candidates.rotate_left(start);
                let mut config = UploadConfig::new(api_base);
                config.operation_timeout = Duration::from_secs(if events_only { 5 } else { 45 });
                config.request_timeout = Duration::from_secs(if events_only { 5 } else { 15 });
                config.max_attempts = 1;
                for session in candidates {
                    let Ok(session_id) = Uuid::parse_str(&session.id) else {
                        continue;
                    };
                    if now >= session.upload_deadline {
                        if events_only {
                            let _ = delete_keyring_entry(&format!("session:{session_id}"));
                            let _ =
                                delete_keyring_entry(&format!("process-risk-policy:{session_id}"));
                            let _ = delete_keyring_entry(&format!("gaze-calibration:{session_id}"));
                        }
                        continue;
                    }
                    if !events_only && session.pending_segments <= session.waiting_retry_segments {
                        continue;
                    }
                    let Ok(Some(credential)) = read_keyring_entry(&format!("session:{session_id}"))
                    else {
                        continue;
                    };
                    let credential = Zeroizing::new(credential);
                    if events_only {
                        let has_events = !state
                            .journal
                            .lock()
                            .ok()?
                            .pending_session_events(session_id, 1)
                            .ok()?
                            .is_empty();
                        if has_events {
                            let _ = sync_pending_events(
                                &state.journal,
                                session_id,
                                credential.as_str(),
                                &config,
                            );
                            return Some(());
                        }
                    } else if matches!(
                        upload_next_ready(&state.journal, session_id, credential.as_str(), &config),
                        Ok(Some(_)),
                    ) {
                        return Some(());
                    }
                }
                None
            })
            .await;
            if events_only || !matches!(did_work, Ok(Some(()))) {
                break;
            }
        }
    }
}

async fn resume_pending_admission(app: &AppHandle) {
    let Ok(Some(pending)) = read_pending() else {
        return;
    };
    let now = unix_time().unwrap_or(i64::MAX);
    if let Some(access_token) = pending.access_token.as_ref() {
        if !access_token_is_current(access_token, now) {
            if claim_processing(app, "Checking saved participant sign-in.") {
                set_status(
                    app,
                    "error",
                    "The saved sign-in expired before admission completed. Start sign-in again; recovery state is preserved.",
                    None,
                );
            }
            return;
        }
        if !claim_processing(app, "Resuming participant session admission.") {
            return;
        }
        let access_token = Zeroizing::new(access_token.clone());
        match admit_with_token(app, pending, access_token.as_str()).await {
            Ok((session_id, cleanup_warning)) => set_status(
                app,
                "admitted",
                if cleanup_warning {
                    "Participant session admitted, but recovery or host policy data could not be stored or cleared in the OS credential store. Some analysis may report unavailable."
                } else {
                    "Participant session admitted. Session credential is protected by the OS credential store."
                },
                Some(session_id.to_string()),
            ),
            Err(_) => set_status(
                app,
                "error",
                "Could not resume participant session admission. Retry sign-in; local recovery data is preserved.",
                None,
            ),
        }
        return;
    }

    if let Some(code) = recovery_code(&pending, now) {
        if !claim_processing(app, "Resuming browser sign-in.") {
            return;
        }
        match finish_authorization_inner(app, pending, code.as_str()).await {
            Ok((session_id, cleanup_warning)) => set_status(
                app,
                "admitted",
                if cleanup_warning {
                    "Participant session admitted, but recovery or host policy data could not be stored or cleared in the OS credential store. Some analysis may report unavailable."
                } else {
                    "Participant session admitted. Session credential is protected by the OS credential store."
                },
                Some(session_id.to_string()),
            ),
            Err(_) => set_status(
                app,
                "error",
                "Could not resume sign-in from the saved browser code. The provider may already have consumed its one-use code; start sign-in again. Recovery data is preserved.",
                None,
            ),
        }
    } else if pending.code.is_some() && claim_processing(app, "Checking saved browser sign-in.") {
        set_status(
            app,
            "error",
            "The saved browser sign-in expired before it could be resumed. Start sign-in again; recovery data is preserved.",
            None,
        );
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingAuthorization {
    state: String,
    code_verifier: String,
    code: Option<String>,
    /// The short-lived token is written back to the OS keyring immediately
    /// after a successful one-time code exchange. This lets admission retry
    /// after a process restart without trying to consume the OAuth code again.
    #[serde(default)]
    access_token: Option<String>,
    issuer: String,
    client_id: String,
    api_base: String,
    #[serde(default)]
    tour_id: Option<String>,
    entitlement_id: String,
    idempotency_key: Uuid,
    created_at: i64,
}

impl Drop for PendingAuthorization {
    fn drop(&mut self) {
        self.state.zeroize();
        self.code_verifier.zeroize();
        if let Some(code) = &mut self.code {
            code.zeroize();
        }
        if let Some(access_token) = &mut self.access_token {
            access_token.zeroize();
        }
    }
}

#[derive(Deserialize)]
struct ProviderMetadata {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
}

#[derive(Deserialize)]
struct AccessTokenResponse {
    access_token: String,
    token_type: String,
}

impl Drop for AccessTokenResponse {
    fn drop(&mut self) {
        self.access_token.zeroize();
    }
}

pub fn status(state: &AuthorizationState) -> AuthorizationStatus {
    state
        .0
        .lock()
        .map(|value| value.clone())
        .unwrap_or_else(|_| AuthorizationStatus {
            state: "unavailable".into(),
            message: "Authorization state is unavailable.".into(),
            session_id: None,
        })
}

/// Restore the UI's admitted-session state from the immutable local admission
/// record and its OS-keyring credential. OIDC is only needed to obtain a new
/// admission; an already admitted session remains usable until its server-
/// issued recording deadline.
pub fn restore_local_admission(desktop: &crate::DesktopState, state: &AuthorizationState) {
    let completed_sessions = desktop
        .journal
        .lock()
        .ok()
        .and_then(|journal| journal.completed_session_ids().ok())
        .unwrap_or_default();
    for session_id in completed_sessions {
        if let Ok(session_id) = Uuid::parse_str(&session_id) {
            cleanup_session_keyring(session_id);
        }
    }
    if status(state).state != "signed_out" {
        return;
    }
    let now = unix_time().unwrap_or(i64::MAX);
    let sessions = desktop
        .journal
        .lock()
        .ok()
        .and_then(|journal| journal.local_sessions().ok())
        .unwrap_or_default();

    for session in sessions
        .iter()
        .filter(|session| restorable_admission(session, now))
    {
        let Ok(Some(credential)) = read_keyring_entry(&format!("session:{}", session.id)) else {
            continue;
        };
        let credential = Zeroizing::new(credential);
        if credential.is_empty() {
            continue;
        }
        drop(credential);
        if let Ok(mut current) = state.0.lock() {
            if current.state != "signed_out" {
                return;
            }
            *current = AuthorizationStatus {
                state: "admitted".into(),
                message:
                    "Admitted session restored from the local journal and OS credential store."
                        .into(),
                session_id: Some(session.id.clone()),
            };
        }
        return;
    }
}

fn restorable_admission(session: &LocalSession, now: i64) -> bool {
    session.status == "admitted"
        && session.recording_deadline > now
        && session.upload_deadline > now
}

fn set_status(app: &AppHandle, state: &str, message: &str, session_id: Option<String>) {
    if let Some(auth) = app.try_state::<AuthorizationState>() {
        if let Ok(mut current) = auth.0.lock() {
            *current = AuthorizationStatus {
                state: state.into(),
                message: message.into(),
                session_id,
            };
        }
    }
}

/// Claims the single in-process admission worker so a launch-time recovery
/// and a concurrently delivered OAuth callback cannot exchange the same code.
fn claim_processing(app: &AppHandle, message: &str) -> bool {
    let Some(auth) = app.try_state::<AuthorizationState>() else {
        return false;
    };
    let Ok(mut current) = auth.0.lock() else {
        return false;
    };
    if matches!(current.state.as_str(), "processing" | "admitted") {
        return false;
    }
    *current = AuthorizationStatus {
        state: "processing".into(),
        message: message.into(),
        session_id: None,
    };
    true
}

#[tauri::command]
pub fn authorization_status(state: State<'_, AuthorizationState>) -> AuthorizationStatus {
    status(&state)
}

#[tauri::command]
pub async fn sync_session(app: AppHandle, session_id: String) -> Result<SessionSyncReport, String> {
    let session_id =
        Uuid::parse_str(&session_id).map_err(|_| "Session identifier is invalid.".to_owned())?;
    let api_base = option_env!("PROCTORING_API_BASE")
        .ok_or_else(|| "This branded build has no proctoring API configured.".to_owned())?
        .to_owned();
    let state = app.state::<DesktopState>();
    let journal = state.journal.clone();
    let upload_permit = state
        .upload_gate
        .clone()
        .acquire_many_owned(2)
        .await
        .map_err(|_| "Transfer worker is unavailable.".to_owned())?;
    tauri::async_runtime::spawn_blocking(move || {
        let _upload_permit = upload_permit;
        ensure_upload_window(&journal, session_id)?;
        let credential = Zeroizing::new(
            read_keyring_entry(&format!("session:{session_id}"))?
                .ok_or_else(|| "No admitted credential exists for this session.".to_owned())?,
        );
        let config = interactive_upload_config(api_base);
        let report = upload_pending_batch(&journal, session_id, credential.as_str(), &config)
            .map_err(|_| "Transfer failed; local evidence remains available.".to_owned())?;
        Ok(SessionSyncReport {
            acknowledged_events: report.acknowledged_events,
            confirmed_segments: report.confirmed.len(),
            failed_segments: report.failed.len(),
        })
    })
    .await
    .map_err(|_| "Transfer worker stopped; local evidence remains available.".to_owned())?
}

fn interactive_upload_config(api_base: String) -> UploadConfig {
    let mut config = UploadConfig::new(api_base);
    config.operation_timeout = Duration::from_secs(45);
    config.request_timeout = Duration::from_secs(15);
    config.max_attempts = 1;
    config
}

/// Fetch capabilities with the admitted session credential. The access token
/// and capability body stay inside Rust and are never exposed over Tauri IPC.
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
pub async fn fetch_session_capabilities(session_id: Uuid) -> Result<SessionCapabilities, String> {
    let api_base = option_env!("PROCTORING_API_BASE")
        .ok_or_else(|| "This branded build has no proctoring API configured.".to_owned())?;
    let credential = Zeroizing::new(
        read_keyring_entry(&format!("session:{session_id}"))?
            .ok_or_else(|| "No admitted credential exists for this session.".to_owned())?,
    );
    let client = Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(4))
        .build()
        .map_err(|_| "Could not create the capability request.".to_owned())?;
    let response = client
        .get(format!(
            "{}/sessions/{session_id}/capabilities",
            api_base.trim_end_matches('/')
        ))
        .query(&[("media_profile", proctoring_contracts::fmp4::PROFILE)])
        .bearer_auth(credential.as_str())
        .send()
        .await
        .map_err(|_| "Could not reach the proctoring capability endpoint.".to_owned())?;
    if !response.status().is_success() {
        return Err("The admitted session capabilities were not available.".into());
    }
    response
        .json::<SessionCapabilities>()
        .await
        .map_err(|_| "The admitted session capabilities were invalid.".into())
}

fn ensure_upload_window(
    journal: &std::sync::Mutex<Journal>,
    session_id: Uuid,
) -> Result<(), String> {
    let sessions = journal
        .lock()
        .map_err(|_| "Local session journal is unavailable.".to_owned())?
        .local_sessions()
        .map_err(|_| "Could not read the admitted session.".to_owned())?;
    let session = sessions
        .into_iter()
        .find(|session| session.id == session_id.to_string())
        .ok_or_else(|| "Session is not present in the local journal.".to_owned())?;
    if session.status != "admitted" {
        return Err("Session is not open for evidence upload.".into());
    }
    if unix_time()? >= session.upload_deadline {
        return Err(
            "The admitted upload deadline has passed; evidence remains preserved locally.".into(),
        );
    }
    Ok(())
}

#[tauri::command]
pub async fn begin_authorization(
    app: AppHandle,
    auth_state: State<'_, AuthorizationState>,
    tour_id: Option<String>,
) -> Result<AuthorizationStatus, String> {
    if status(&auth_state).state == "authorizing" {
        return Err("An authorization request is already in progress.".into());
    }
    set_status(
        &app,
        "authorizing",
        "Preparing secure browser sign-in.",
        None,
    );
    let result = begin_authorization_inner(&app, tour_id).await;
    if let Err(message) = result {
        set_status(&app, "error", &message, None);
        return Err(message);
    }
    Ok(status(&auth_state))
}

async fn begin_authorization_inner(app: &AppHandle, tour_id: Option<String>) -> Result<(), String> {
    let issuer = option_env!("PROCTORING_OIDC_ISSUER")
        .ok_or_else(|| "This branded build has no OIDC issuer configured.".to_owned())?
        .to_owned();
    let client_id = option_env!("PROCTORING_OIDC_CLIENT_ID")
        .ok_or_else(|| "This branded build has no OIDC client ID configured.".to_owned())?
        .to_owned();
    let api_base = option_env!("PROCTORING_API_BASE")
        .ok_or_else(|| "This branded build has no proctoring API configured.".to_owned())?
        .to_owned();
    let tour_id = tour_id
        .map(|value| {
            Uuid::parse_str(value.trim())
                .map(|id| id.to_string())
                .map_err(|_| "The selected proctoring tour ID is invalid.".to_owned())
        })
        .transpose()?;
    let tour_id =
        tour_id.ok_or_else(|| "Open proctoring from an eligible BeloAI tour.".to_owned())?;
    let entitlement_id = format!("tour:{tour_id}");
    if client_id.trim().is_empty()
        || client_id.len() > 256
        || entitlement_id.trim().is_empty()
        || entitlement_id.len() > 128
    {
        return Err("Authorization configuration is invalid.".into());
    }
    let issuer_url = checked_https_url(&issuer, true)?;
    let api_url = checked_https_url(&api_base, true)?;
    if issuer_url.query().is_some()
        || api_url.query().is_some()
        || api_url.fragment().is_some()
        || api_url.username() != ""
        || api_url.password().is_some()
        || !api_url.path().trim_end_matches('/').ends_with("/v1")
    {
        return Err("The toolkit API URL must be a trusted HTTPS /v1 endpoint.".into());
    }
    let issuer = issuer_url.as_str().trim_end_matches('/').to_owned();
    let api_base = api_url.as_str().trim_end_matches('/').to_owned();
    let client = http_client()?;
    let discovery_url = format!("{issuer}/.well-known/openid-configuration");
    let response = client
        .get(discovery_url)
        .send()
        .await
        .map_err(|_| "Could not load OIDC provider metadata.".to_owned())?;
    if !response.status().is_success() {
        return Err("Could not load OIDC provider metadata.".into());
    }
    let metadata: ProviderMetadata = response
        .json()
        .await
        .map_err(|_| "OIDC provider metadata is invalid.".to_owned())?;
    let metadata_issuer = checked_https_url(&metadata.issuer, true)?;
    let authorization_endpoint = checked_https_url(&metadata.authorization_endpoint, true)?;
    let _token_endpoint = checked_https_url(&metadata.token_endpoint, true)?;
    if metadata_issuer.as_str().trim_end_matches('/') != issuer {
        return Err("OIDC provider issuer did not match configuration.".into());
    }

    let (code_verifier, code_challenge) = pkce_pair();
    let state = random_token();
    // Keep the idempotency key only with an unfinished admission. A later
    // intentional session for the same entitlement gets a fresh key, while a
    // retry after a lost response reuses the pending operation's key.
    let prior = read_pending()?;
    let idempotency_key = pending_operation_key(prior.as_ref(), &entitlement_id);
    let pending = PendingAuthorization {
        state: state.clone(),
        code_verifier,
        code: None,
        access_token: None,
        issuer,
        client_id: client_id.clone(),
        api_base,
        tour_id: Some(tour_id.clone()),
        entitlement_id,
        idempotency_key,
        created_at: unix_time()?,
    };
    write_pending(&pending)?;

    let mut authorization_url = authorization_endpoint;
    authorization_url
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &client_id)
        .append_pair("redirect_uri", REDIRECT_URI)
        .append_pair("scope", "openid")
        .append_pair("state", &state)
        .append_pair("code_challenge", &code_challenge)
        .append_pair("code_challenge_method", "S256");
    authorization_url
        .query_pairs_mut()
        .append_pair("proctoring_tour_id", &tour_id);
    app.opener()
        .open_url(authorization_url.as_str(), None::<&str>)
        .map_err(|_| "Could not open the system browser.".to_owned())?;
    set_status(
        app,
        "authorizing",
        "Complete sign-in in the system browser.",
        None,
    );
    Ok(())
}

pub fn handle_deep_link(app: AppHandle, link: String) {
    if let Some(tour_id) = launch_tour_id(&link) {
        tauri::async_runtime::spawn(async move {
            let Some(auth_state) = app.try_state::<AuthorizationState>() else {
                return;
            };
            if matches!(
                status(&auth_state).state.as_str(),
                "authorizing" | "processing"
            ) {
                return;
            }
            set_status(
                &app,
                "authorizing",
                "Preparing secure browser sign-in for the selected tour.",
                None,
            );
            if let Err(message) = begin_authorization_inner(&app, Some(tour_id)).await {
                set_status(&app, "error", &message, None);
            }
        });
        return;
    }
    tauri::async_runtime::spawn(async move {
        let link = Zeroizing::new(link);
        finish_authorization(app, link.as_str()).await;
    });
}

fn launch_tour_id(link: &str) -> Option<String> {
    let launch = Url::parse(link).ok()?;
    if launch.scheme() != "proctoring"
        || launch.host_str() != Some("launch")
        || !matches!(launch.path(), "" | "/")
        || launch.username() != ""
        || launch.password().is_some()
        || launch.fragment().is_some()
    {
        return None;
    }
    let mut tour_id = None;
    for (key, value) in launch.query_pairs() {
        match key.as_ref() {
            "tour_id" if tour_id.is_none() => tour_id = Some(value.into_owned()),
            "tour_id" => return None,
            _ => return None,
        }
    }
    let value = tour_id?;
    Uuid::parse_str(&value).ok().map(|id| id.to_string())
}

async fn finish_authorization(app: AppHandle, link: &str) {
    let callback = match validate_callback(&link) {
        Ok(callback) => callback,
        // Ignore unrelated and malformed deep links so an unrelated app
        // cannot overwrite the visible authorization state.
        Err(_) => return,
    };
    if !claim_processing(&app, "Completing browser sign-in.") {
        return;
    }
    let CallbackPayload {
        pending,
        code,
        provider_error,
    } = callback;
    let result = if provider_error {
        Err("Sign-in was cancelled or rejected by the identity provider.".into())
    } else {
        finish_authorization_inner(&app, pending, code.as_str()).await
    };
    match result {
        Ok((session_id, cleanup_warning)) => set_status(
            &app,
            "admitted",
            if cleanup_warning {
                "Participant session admitted, but recovery or host policy data could not be stored or cleared in the OS credential store. Some analysis may report unavailable."
            } else {
                "Participant session admitted. Session credential is protected by the OS credential store."
            },
            Some(session_id.to_string()),
        ),
        Err(message) => set_status(&app, "error", &message, None),
    }
}

struct CallbackPayload {
    pending: PendingAuthorization,
    code: Zeroizing<String>,
    provider_error: bool,
}

fn validate_callback(link: &str) -> Result<CallbackPayload, String> {
    let (returned_state, code, provider_error) = callback_parameters(link)?;
    let code = code.unwrap_or_else(|| Zeroizing::new(String::new()));
    let pending = read_pending()?
        .ok_or_else(|| "No sign-in request is waiting for a callback.".to_owned())?;
    if !constant_time_equal(returned_state.as_bytes(), pending.state.as_bytes()) {
        return Err("Authorization callback state did not match.".into());
    }
    Ok(CallbackPayload {
        pending,
        code,
        provider_error,
    })
}

fn callback_parameters(link: &str) -> Result<(String, Option<Zeroizing<String>>, bool), String> {
    let callback = Url::parse(link).map_err(|_| "Authorization callback is invalid.".to_owned())?;
    if callback.scheme() != "proctoring"
        || callback.host_str() != Some("oauth")
        || callback.path() != "/callback"
        || callback.username() != ""
        || callback.password().is_some()
        || callback.fragment().is_some()
    {
        return Err("Authorization callback is not for this application.".into());
    }
    let mut code = None;
    let mut returned_state = None;
    let mut has_error = false;
    for (key, value) in callback.query_pairs() {
        match key.as_ref() {
            "code" if code.is_none() => code = Some(Zeroizing::new(value.into_owned())),
            "state" if returned_state.is_none() => returned_state = Some(value.into_owned()),
            "error" => has_error = true,
            "code" | "state" => return Err("Authorization callback is invalid.".into()),
            _ => {}
        }
    }
    let returned_state =
        returned_state.ok_or_else(|| "Authorization callback did not include state.".to_owned())?;
    if has_error {
        return Ok((returned_state, None, true));
    }
    let code = code
        .filter(|value| !value.is_empty() && value.len() <= 4096)
        .ok_or_else(|| "Authorization callback did not include a code.".to_owned())?;
    Ok((returned_state, Some(code), false))
}

async fn finish_authorization_inner(
    app: &AppHandle,
    mut pending: PendingAuthorization,
    code: &str,
) -> Result<(Uuid, bool), String> {
    if let Some(existing_code) = &pending.code {
        if !constant_time_equal(existing_code.as_bytes(), code.as_bytes()) {
            return Err("A different authorization callback is already being completed.".into());
        }
    } else {
        pending.code = Some(code.to_owned());
        write_pending(&pending)?;
    }
    let token = if let Some(token) = &pending.access_token {
        if !access_token_is_current(token, unix_time()?) {
            return Err(
                "The saved sign-in expired before admission completed. Start sign-in again.".into(),
            );
        }
        Zeroizing::new(token.clone())
    } else {
        if unix_time()?.saturating_sub(pending.created_at) > AUTHORIZATION_TTL_SECS {
            return Err("Browser sign-in expired. Start a new authorization request.".into());
        }
        let token = exchange_code(&pending, code).await?;
        if !access_token_is_current(token.as_str(), unix_time()?) {
            return Err("Identity provider returned an expired access token.".into());
        }
        // The provider has consumed the one-time code. Persist its result
        // before attempting admission, which is idempotent under the durable
        // key already stored in this same keyring record.
        pending.access_token = Some(token.to_string());
        write_pending(&pending)?;
        token
    };
    admit_with_token(app, pending, token.as_str()).await
}

async fn admit_with_token(
    app: &AppHandle,
    pending: PendingAuthorization,
    access_token: &str,
) -> Result<(Uuid, bool), String> {
    let mut admission = request_admission(&pending, access_token).await?;
    let credential = Zeroizing::new(std::mem::take(&mut admission.credential));
    if credential.is_empty()
        || admission.recording_deadline <= 0
        || admission.upload_deadline < admission.recording_deadline
    {
        return Err("Admission response was incomplete.".into());
    }
    store_session_credential(admission.session_id, credential.as_str())?;
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    let policy_cache_warning = admission
        .process_risk_policy
        .as_ref()
        .is_some_and(|policy| {
            cache_session_process_risk_policy(admission.session_id, policy).is_err()
        });
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    let policy_cache_warning = false;
    let desktop = app.state::<DesktopState>();
    let mut journal = desktop
        .journal
        .lock()
        .map_err(|_| "Local session journal is unavailable.".to_owned())?;
    journal
        .admit(
            admission.session_id,
            admission.recording_deadline,
            admission.upload_deadline,
        )
        .map_err(|_| "Could not persist the admitted session locally.".to_owned())?;
    let cleanup_warning = policy_cache_warning || delete_keyring_entry(PENDING_FLOW_USER).is_err();
    Ok((admission.session_id, cleanup_warning))
}

fn unix_time() -> Result<i64, String> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .map_err(|_| "System clock is before Unix epoch.".into())
}

async fn exchange_code(
    pending: &PendingAuthorization,
    code: &str,
) -> Result<Zeroizing<String>, String> {
    let client = http_client()?;
    let discovery_url = format!("{}/.well-known/openid-configuration", pending.issuer);
    let response = client
        .get(discovery_url)
        .send()
        .await
        .map_err(|_| "Could not load OIDC provider metadata.".to_owned())?;
    if !response.status().is_success() {
        return Err("Could not load OIDC provider metadata.".into());
    }
    let metadata: ProviderMetadata = response
        .json()
        .await
        .map_err(|_| "OIDC provider metadata is invalid.".to_owned())?;
    let metadata_issuer = checked_https_url(&metadata.issuer, true)?;
    let token_endpoint = checked_https_url(&metadata.token_endpoint, true)?;
    if metadata_issuer.as_str().trim_end_matches('/') != pending.issuer {
        return Err("OIDC provider issuer did not match configuration.".into());
    }
    let response = client
        .post(token_endpoint)
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", pending.client_id.as_str()),
            ("code", code),
            ("redirect_uri", REDIRECT_URI),
            ("code_verifier", pending.code_verifier.as_str()),
        ])
        .send()
        .await
        .map_err(|_| "Could not exchange the authorization code.".to_owned())?;
    if !response.status().is_success() {
        return Err("Identity provider rejected the authorization code.".into());
    }
    let mut token: AccessTokenResponse = response
        .json()
        .await
        .map_err(|_| "Identity provider returned an invalid token response.".to_owned())?;
    if !token.token_type.eq_ignore_ascii_case("bearer") || token.access_token.is_empty() {
        return Err("Identity provider returned an unsupported token response.".into());
    }
    Ok(Zeroizing::new(std::mem::take(&mut token.access_token)))
}

async fn request_admission(
    pending: &PendingAuthorization,
    access_token: &str,
) -> Result<AdmissionResponse, String> {
    let client = http_client()?;
    // The tour ID is a request for a grant, never authority. Select the
    // matching signed-token claim and let the API validate issuer, audience,
    // signature, scopes, and immutable deadlines.
    let entitlement_id = match &pending.tour_id {
        Some(tour_id) => participant_entitlement_for_tour(access_token, tour_id, unix_time()?)?,
        None => return Err("The authorization request has no tour selector.".into()),
    };
    let request = AdmissionRequest {
        entitlement_id,
        idempotency_key: pending.idempotency_key,
    };
    let endpoint = format!("{}/sessions/admit", pending.api_base);
    let response = client
        .post(endpoint)
        .bearer_auth(access_token)
        .json(&request)
        .send()
        .await
        .map_err(|_| "Could not contact the proctoring service.".to_owned())?;
    if !response.status().is_success() {
        return Err("The proctoring service rejected session admission.".into());
    }
    response
        .json()
        .await
        .map_err(|_| "The proctoring service returned an invalid admission response.".to_owned())
}

fn participant_entitlement_for_tour(
    access_token: &str,
    tour_id: &str,
    now: i64,
) -> Result<String, String> {
    let payload = access_token
        .split('.')
        .nth(1)
        .ok_or_else(|| "Identity provider returned an invalid access token.".to_owned())?;
    let payload = Zeroizing::new(
        URL_SAFE_NO_PAD
            .decode(payload)
            .map_err(|_| "Identity provider returned an invalid access token.".to_owned())?,
    );
    let claims: serde_json::Value = serde_json::from_slice(payload.as_slice())
        .map_err(|_| "Identity provider returned an invalid access token.".to_owned())?;
    let expected_tour = Uuid::parse_str(tour_id)
        .map_err(|_| "The selected proctoring tour ID is invalid.".to_owned())?;
    let grants = claims
        .get("ext")
        .and_then(|value| value.get("proctoring"))
        .and_then(|value| value.get("entitlements"))
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "The host token has no proctoring entitlement for this tour.".to_owned())?;
    let matches = grants
        .iter()
        .filter_map(|grant| {
            let kind = grant.get("kind")?.as_str()?;
            let collection_id = Uuid::parse_str(grant.get("collection_id")?.as_str()?).ok()?;
            let scopes = grant.get("scopes")?.as_array()?;
            let may_create = scopes
                .iter()
                .any(|scope| scope.as_str() == Some("session:create"));
            let recording_deadline = grant.get("recording_deadline")?.as_i64()?;
            let upload_deadline = grant.get("upload_deadline")?.as_i64()?;
            let retention_deadline = grant.get("retention_deadline")?.as_i64()?;
            let id = grant.get("id")?.as_str()?;
            (kind == "participant"
                && collection_id == expected_tour
                && may_create
                && now < recording_deadline
                && upload_deadline >= recording_deadline
                && retention_deadline >= upload_deadline
                && !id.is_empty()
                && id.len() <= 128)
                .then(|| id.to_owned())
        })
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [id] => Ok(id.clone()),
        [] => Err("The host token does not authorize recording for this tour.".into()),
        _ => Err("The host token has ambiguous participant entitlements for this tour.".into()),
    }
}

fn recovery_code(pending: &PendingAuthorization, now: i64) -> Option<Zeroizing<String>> {
    if pending.access_token.is_some()
        || now.saturating_sub(pending.created_at) > AUTHORIZATION_TTL_SECS
    {
        return None;
    }
    pending
        .code
        .as_ref()
        .filter(|code| !code.is_empty() && code.len() <= 4096)
        .map(|code| Zeroizing::new(code.clone()))
}

/// Locally checks only whether the JWT is safe to retry with. Authorization
/// remains the server's responsibility; this check prevents replaying an
/// expired access token after a process restart.
fn access_token_is_current(access_token: &str, now: i64) -> bool {
    let Some(payload) = access_token.split('.').nth(1) else {
        return false;
    };
    let Ok(payload) = URL_SAFE_NO_PAD.decode(payload) else {
        return false;
    };
    let payload = Zeroizing::new(payload);
    let Ok(claims) = serde_json::from_slice::<serde_json::Value>(payload.as_slice()) else {
        return false;
    };
    claims
        .get("exp")
        .and_then(serde_json::Value::as_i64)
        .is_some_and(|expires_at| expires_at > now.saturating_add(ACCESS_TOKEN_REUSE_SKEW_SECS))
}

fn http_client() -> Result<Client, String> {
    Client::builder()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|_| "Could not initialize secure network client.".into())
}

fn checked_https_url(raw: &str, allow_loopback_http: bool) -> Result<Url, String> {
    let url = Url::parse(raw).map_err(|_| "A configured URL is invalid.".to_owned())?;
    let loopback = matches!(
        url.host_str(),
        Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
    );
    if (url.scheme() != "https" && !(allow_loopback_http && loopback && url.scheme() == "http"))
        || url.host_str().is_none()
        || url.username() != ""
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(
            "OIDC and toolkit endpoints must use HTTPS; only loopback development may use HTTP."
                .into(),
        );
    }
    Ok(url)
}

fn random_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn pkce_pair() -> (String, String) {
    let verifier = random_token();
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

fn constant_time_equal(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |difference, (a, b)| difference | (a ^ b))
        == 0
}

fn pending_operation_key(prior: Option<&PendingAuthorization>, entitlement_id: &str) -> Uuid {
    prior
        .filter(|pending| pending.entitlement_id == entitlement_id)
        .map(|pending| pending.idempotency_key)
        .unwrap_or_else(Uuid::new_v4)
}

fn write_pending(pending: &PendingAuthorization) -> Result<(), String> {
    let serialized = Zeroizing::new(
        serde_json::to_string(pending)
            .map_err(|_| "Could not serialize browser authorization state.".to_owned())?,
    );
    write_keyring_entry(PENDING_FLOW_USER, serialized.as_str())
}

fn read_pending() -> Result<Option<PendingAuthorization>, String> {
    read_keyring_entry(PENDING_FLOW_USER)?
        .map(|value| {
            let value = Zeroizing::new(value);
            serde_json::from_str(value.as_str())
                .map_err(|_| "Stored browser authorization state is invalid.".to_owned())
        })
        .transpose()
}

fn store_session_credential(session_id: Uuid, credential: &str) -> Result<(), String> {
    write_keyring_entry(&format!("session:{session_id}"), credential)
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
pub fn cached_session_process_risk_policy(
    session_id: Uuid,
) -> Result<Option<ProcessRiskPolicySpec>, String> {
    let Some(value) = read_keyring_entry(&format!("process-risk-policy:{session_id}"))? else {
        return Ok(None);
    };
    let value = Zeroizing::new(value);
    if value.len() > MAX_PROCESS_RISK_POLICY_JSON_BYTES {
        return Err(format!(
            "Stored host process-risk policy exceeds the {MAX_PROCESS_RISK_POLICY_JSON_BYTES}-byte OS credential-store bound."
        ));
    }
    serde_json::from_str(value.as_str())
        .map(Some)
        .map_err(|_| "Stored host process-risk policy is invalid.".to_owned())
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
fn cache_session_process_risk_policy(
    session_id: Uuid,
    policy: &ProcessRiskPolicySpec,
) -> Result<(), String> {
    let serialized_size = policy
        .serialized_size_bytes()
        .map_err(|_| "Could not serialize host process-risk policy.".to_owned())?;
    if serialized_size > MAX_PROCESS_RISK_POLICY_JSON_BYTES {
        return Err(format!(
            "Host process-risk policy exceeds the {MAX_PROCESS_RISK_POLICY_JSON_BYTES}-byte OS credential-store bound."
        ));
    }
    let serialized = Zeroizing::new(
        serde_json::to_string(policy)
            .map_err(|_| "Could not serialize host process-risk policy.".to_owned())?,
    );
    write_keyring_entry(
        &format!("process-risk-policy:{session_id}"),
        serialized.as_str(),
    )
}

fn read_keyring_entry(username: &str) -> Result<Option<String>, String> {
    let entry = Entry::new(KEYRING_SERVICE, username)
        .map_err(|_| "OS credential store is unavailable.".to_owned())?;
    match entry.get_password() {
        Ok(value) => Ok(Some(value)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(_) => Err("Could not read OS credential store.".into()),
    }
}

/// Read the admitted session credential for an in-process native subsystem.
/// The credential is never returned through Tauri IPC.
pub(crate) fn read_session_credential(session_id: Uuid) -> Result<Zeroizing<String>, String> {
    read_keyring_entry(&format!("session:{session_id}"))?
        .map(Zeroizing::new)
        .ok_or_else(|| "No admitted credential exists for this session.".to_owned())
}

fn write_keyring_entry(username: &str, value: &str) -> Result<(), String> {
    let entry = Entry::new(KEYRING_SERVICE, username)
        .map_err(|_| "OS credential store is unavailable.".to_owned())?;
    entry
        .set_password(value)
        .map_err(|_| "Could not write OS credential store.".into())
}

fn delete_keyring_entry(username: &str) -> Result<(), String> {
    let entry = Entry::new(KEYRING_SERVICE, username)
        .map_err(|_| "OS credential store is unavailable.".to_owned())?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(_) => Err("Could not clear OS credential store.".into()),
    }
}

fn cleanup_session_keyring(session_id: Uuid) {
    for entry in [
        format!("session:{session_id}"),
        format!("process-risk-policy:{session_id}"),
        format!("gaze-calibration:{session_id}"),
    ] {
        if let Err(error) = delete_keyring_entry(&entry) {
            tracing::warn!(%session_id, %error, "could not remove completed-session credential-store entry");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_admission_restore_requires_open_admitted_session() {
        let session = |status: &str, recording_deadline, upload_deadline| LocalSession {
            id: "session-1".into(),
            status: status.into(),
            created_at: 1,
            recording_deadline,
            upload_deadline,
            pending_segments: 0,
            confirmed_segments: 0,
            waiting_retry_segments: 0,
            interrupted_segments: 0,
            last_upload_error: None,
        };

        assert!(restorable_admission(&session("admitted", 101, 201), 100));
        assert!(!restorable_admission(&session("recording", 101, 201), 100));
        assert!(!restorable_admission(&session("completed", 101, 201), 100));
        assert!(!restorable_admission(&session("admitted", 100, 201), 100));
        assert!(!restorable_admission(&session("admitted", 101, 100), 100));
    }

    #[test]
    fn pkce_uses_s256_and_rfc_length_bounds() {
        let (verifier, challenge) = pkce_pair();
        assert!((43..=128).contains(&verifier.len()));
        assert_eq!(challenge.len(), 43);
        assert_eq!(
            challenge,
            URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
        );
        assert_ne!(verifier, challenge);
    }

    #[test]
    fn callback_state_comparison_and_url_validation_are_strict() {
        assert!(constant_time_equal(b"same-state", b"same-state"));
        assert!(!constant_time_equal(b"same-state", b"other-state"));
        assert!(checked_https_url("https://auth.example.test/issuer", true).is_ok());
        assert!(checked_https_url("http://127.0.0.1:4444/issuer", true).is_ok());
        assert!(checked_https_url("http://auth.example.test/issuer", true).is_err());
        assert!(checked_https_url("https://user:pass@auth.example.test", true).is_err());
    }

    #[test]
    fn callback_parser_requires_the_exact_protocol_shape_and_unique_parameters() {
        let (state, code, provider_error) =
            callback_parameters("proctoring://oauth/callback?code=abc&state=xyz").unwrap();
        assert_eq!(state, "xyz");
        assert_eq!(code.as_deref().map(String::as_str), Some("abc"));
        assert!(!provider_error);

        let (state, code, provider_error) =
            callback_parameters("proctoring://oauth/callback?error=access_denied&state=xyz")
                .unwrap();
        assert_eq!(state, "xyz");
        assert!(code.is_none());
        assert!(provider_error);
        assert!(callback_parameters("proctoring://oauth/callback?code=abc").is_err());
        assert!(callback_parameters("proctoring://oauth/callback?code=a&code=b&state=x").is_err());
        assert!(callback_parameters("https://oauth/callback?code=abc&state=x").is_err());
        assert!(callback_parameters("proctoring://oauth/other?code=abc&state=x").is_err());
    }

    #[test]
    fn host_launch_deep_link_accepts_only_one_uuid_tour_selector() {
        let tour_id = "94bf5865-a762-42e4-bebb-5a8adf48fc67";
        assert_eq!(
            launch_tour_id(&format!("proctoring://launch?tour_id={tour_id}")),
            Some(tour_id.to_owned())
        );
        assert!(launch_tour_id("proctoring://launch?tour_id=bad").is_none());
        assert!(launch_tour_id(&format!(
            "proctoring://launch?tour_id={tour_id}&tour_id={tour_id}"
        ))
        .is_none());
        assert!(
            launch_tour_id("https://launch?tour_id=94bf5865-a762-42e4-bebb-5a8adf48fc67").is_none()
        );
        assert!(launch_tour_id(
            "proctoring://oauth/callback?tour_id=94bf5865-a762-42e4-bebb-5a8adf48fc67"
        )
        .is_none());
    }

    fn fake_access_token(claims: serde_json::Value) -> String {
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap());
        format!("e30.{payload}.signature")
    }

    #[test]
    fn recovered_access_tokens_are_reused_only_before_expiry_with_safety_margin() {
        let token = fake_access_token(serde_json::json!({ "exp": 2_000 }));
        assert!(access_token_is_current(&token, 1_000));
        assert!(!access_token_is_current(&token, 1_970));
        assert!(!access_token_is_current(&token, 2_000));
        assert!(!access_token_is_current("not-a-jwt", 1_000));
    }

    #[test]
    fn admission_selector_requires_matching_live_participant_scope_and_deadlines() {
        let tour = "94bf5865-a762-42e4-bebb-5a8adf48fc67";
        let entitlement = serde_json::json!({
            "id": "participant-entitlement",
            "kind": "participant",
            "collection_id": tour,
            "scopes": ["session:create"],
            "recording_deadline": 200,
            "upload_deadline": 300,
            "retention_deadline": 400
        });
        let token = fake_access_token(serde_json::json!({
            "ext": { "proctoring": { "entitlements": [entitlement.clone()] } }
        }));
        assert_eq!(
            participant_entitlement_for_tour(&token, tour, 100).unwrap(),
            "participant-entitlement"
        );
        assert!(participant_entitlement_for_tour(&token, tour, 200).is_err());

        let mut no_scope = entitlement.clone();
        no_scope["scopes"] = serde_json::json!(["analysis:write"]);
        let token = fake_access_token(serde_json::json!({
            "ext": { "proctoring": { "entitlements": [no_scope] } }
        }));
        assert!(participant_entitlement_for_tour(&token, tour, 100).is_err());

        let mut short_retention = entitlement;
        short_retention["retention_deadline"] = serde_json::json!(299);
        let token = fake_access_token(serde_json::json!({
            "ext": { "proctoring": { "entitlements": [short_retention] } }
        }));
        assert!(participant_entitlement_for_tour(&token, tour, 100).is_err());
    }

    #[test]
    fn pending_flow_round_trips_consumed_code_and_short_lived_token_for_restart() {
        let pending = PendingAuthorization {
            state: "state".into(),
            code_verifier: "verifier".into(),
            code: Some("ephemeral-code".into()),
            access_token: Some("short-lived-access-token".into()),
            issuer: "https://auth.example.test".into(),
            client_id: "desktop-client".into(),
            api_base: "https://proctoring.example.test/v1".into(),
            tour_id: Some("94bf5865-a762-42e4-bebb-5a8adf48fc67".into()),
            entitlement_id: "entitlement".into(),
            idempotency_key: Uuid::new_v4(),
            created_at: 1,
        };
        let value = serde_json::to_string(&pending).unwrap();
        // Pending authorization is serialized only into the OS keyring. Keep
        // the exchange result there so a restart won't replay a consumed code.
        assert!(value.contains("short-lived-access-token"));
        let restored: PendingAuthorization = serde_json::from_str(&value).unwrap();
        assert_eq!(restored.state, pending.state);
        assert_eq!(restored.code_verifier, pending.code_verifier);
        assert_eq!(restored.code.as_deref(), Some("ephemeral-code"));
        assert_eq!(
            restored.access_token.as_deref(),
            Some("short-lived-access-token")
        );
        assert_eq!(restored.idempotency_key, pending.idempotency_key);
        assert_eq!(
            pending_operation_key(Some(&restored), "entitlement"),
            pending.idempotency_key,
            "lost admission responses must retry with the same idempotency key"
        );
    }

    #[test]
    fn recovery_retries_only_a_saved_code_within_the_authorization_window() {
        let mut pending = PendingAuthorization {
            state: "state".into(),
            code_verifier: "verifier".into(),
            code: Some("one-time-code".into()),
            access_token: None,
            issuer: "https://auth.example.test".into(),
            client_id: "desktop-client".into(),
            api_base: "https://proctoring.example.test/v1".into(),
            tour_id: Some("94bf5865-a762-42e4-bebb-5a8adf48fc67".into()),
            entitlement_id: "entitlement".into(),
            idempotency_key: Uuid::new_v4(),
            created_at: 1_000,
        };
        assert_eq!(
            recovery_code(&pending, 1_001)
                .as_deref()
                .map(String::as_str),
            Some("one-time-code")
        );
        assert!(recovery_code(&pending, 1_000 + AUTHORIZATION_TTL_SECS + 1).is_none());

        pending.access_token = Some("already-exchanged-token".into());
        assert!(recovery_code(&pending, 1_001).is_none());
    }

    #[test]
    fn admission_key_is_stable_for_an_unfinished_operation_but_fresh_for_a_new_one() {
        let prior = PendingAuthorization {
            state: "old-state".into(),
            code_verifier: "old-verifier".into(),
            code: None,
            access_token: None,
            issuer: "https://auth.example.test".into(),
            client_id: "desktop-client".into(),
            api_base: "https://proctoring.example.test/v1".into(),
            tour_id: None,
            entitlement_id: "entitlement-a".into(),
            idempotency_key: Uuid::new_v4(),
            created_at: 1,
        };
        let retry_key = pending_operation_key(Some(&prior), "entitlement-a");
        let new_key = pending_operation_key(None, "entitlement-a");
        let changed_entitlement_key = pending_operation_key(Some(&prior), "entitlement-b");
        assert_eq!(retry_key, prior.idempotency_key);
        assert_ne!(new_key, prior.idempotency_key);
        assert_ne!(changed_entitlement_key, prior.idempotency_key);
    }

    #[test]
    fn tour_selector_only_selects_a_matching_participant_claim() {
        let tour_id = "94bf5865-a762-42e4-bebb-5a8adf48fc67";
        let payload = serde_json::json!({
            "ext": { "proctoring": { "schema_version": 1, "entitlements": [
                { "id": "reviewer", "kind": "reviewer", "collection_id": tour_id, "scopes": ["session:create"], "recording_deadline": 2000, "upload_deadline": 3000, "retention_deadline": 4000 },
                { "id": "participant-grant", "kind": "participant", "collection_id": tour_id, "scopes": ["session:create", "evidence:write"], "recording_deadline": 2000, "upload_deadline": 3000, "retention_deadline": 4000 }
            ] } }
        });
        let token = format!(
            "header.{}.signature",
            URL_SAFE_NO_PAD.encode(payload.to_string())
        );
        assert_eq!(
            participant_entitlement_for_tour(&token, tour_id, 1000).unwrap(),
            "participant-grant"
        );
        assert!(participant_entitlement_for_tour(
            &token,
            "3b94c223-0c85-453a-9ec0-d54bd4f0a8cd",
            1000
        )
        .is_err());
        assert!(participant_entitlement_for_tour("not-a-token", tour_id, 1000).is_err());
    }
}
