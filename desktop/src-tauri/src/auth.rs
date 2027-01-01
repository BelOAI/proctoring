//! Rust-owned external-browser OIDC authorization and session admission.
//!
//! Access tokens and session credentials never cross the Tauri IPC boundary.
//! Session credentials and the resumable admission key are stored in the OS
//! credential store; authorization state and PKCE verifier are stored there
//! too so the callback survives an app restart.

use crate::{participant_error::ParticipantError, DesktopState};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use keyring::Entry;
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
use keyring_core as keyring;
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
use proctoring_analysis_runtime::gaze::GazeCalibration;
use proctoring_client_core::{
    upload::{
        seal_received_session, sync_pending_events, upload_next_ready, upload_pending_batch,
        UploadConfig,
    },
    FailureReason, Journal, LocalSession,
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
    env,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tauri::{AppHandle, Manager, State};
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<FailureReason>,
    pub session_id: Option<String>,
    pub expires_at: Option<i64>,
    pub browser_ready: bool,
    pub retry_admission: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_session_id: Option<String>,
}

impl Default for AuthorizationStatus {
    fn default() -> Self {
        Self {
            state: "signed_out".into(),
            message: "No participant session has been admitted.".into(),
            reason: None,
            session_id: None,
            expires_at: None,
            browser_ready: false,
            retry_admission: false,
            saved_session_id: None,
        }
    }
}

#[derive(Default)]
pub struct AuthorizationState(Mutex<AuthorizationFlow>);

#[derive(Default)]
struct AuthorizationFlow {
    status: AuthorizationStatus,
    attempt: Option<Uuid>,
    browser_url: Option<Url>,
    browser_sign_in_requested: bool,
}

impl AuthorizationFlow {
    fn can_restore_on_startup(&self) -> bool {
        self.status.state == "signed_out" && !self.browser_sign_in_requested
    }

    fn begin(&mut self) -> Result<Uuid, String> {
        self.expire(unix_time()?);
        if matches!(self.status.state.as_str(), "authorizing" | "processing") {
            return Err("An authorization request is already in progress.".into());
        }
        let attempt = Uuid::new_v4();
        self.browser_sign_in_requested = true;
        self.attempt = Some(attempt);
        self.browser_url = None;
        self.status = AuthorizationStatus {
            state: "authorizing".into(),
            message: "Opening sign-in in your browser.".into(),
            ..AuthorizationStatus::default()
        };
        Ok(attempt)
    }

    fn expire(&mut self, now: i64) {
        if self.status.state == "authorizing"
            && self.status.expires_at.is_some_and(|end| now >= end)
        {
            self.attempt = None;
            self.browser_url = None;
            self.status.browser_ready = false;
            self.status.state = "error".into();
            self.status.message = "Browser sign-in expired. Start sign-in again.".into();
            self.status.reason = Some(FailureReason::AuthorizationExpired);
            self.status.expires_at = None;
        }
    }

    fn cancel(&mut self) -> Result<(), String> {
        if self.status.state != "authorizing" {
            return Err("There is no browser sign-in to cancel.".into());
        }
        self.browser_sign_in_requested = true;
        self.attempt = None;
        self.browser_url = None;
        self.status.browser_ready = false;
        self.status.state = "signed_out".into();
        self.status.message = "Sign-in canceled. You can try again.".into();
        self.status.reason = Some(FailureReason::AuthorizationCanceled);
        self.status.expires_at = None;
        Ok(())
    }
}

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
    cleanup: bool,
) -> Result<SessionCompletionReport, ParticipantError> {
    let state = app.state::<DesktopState>();
    let journal = state.journal.clone();
    #[cfg(target_os = "windows")]
    let windows_evidence_root = crate::installation_root(&app)?
        .join("evidence")
        .join("windows");
    let report = tauri::async_runtime::spawn_blocking(
        move || -> Result<SessionCompletionReport, ParticipantError> {
            let local_status = journal
                .lock()
                .map_err(|_| "Local session journal is unavailable.".to_owned())?
                .session_sync_state(session_id)
                .map_err(|_| "Could not read the admitted session.".to_owned())?
                .map(|(status, _)| status)
                .ok_or_else(|| "Session is not present in the local journal.".to_owned())?;
            if local_status == "completed" {
                let manifest = journal
                    .lock()
                    .map_err(|_| "Local session journal is unavailable.".to_owned())?
                    .confirmed_manifest_receipt(session_id)
                    .map_err(|_| "Confirmed local manifest is unavailable.".to_owned())?
                    .ok_or_else(|| {
                        "Completed local session has no confirmed manifest.".to_owned()
                    })?;
                let cleaned_segments = if cleanup {
                    let removed = journal
                        .lock()
                        .map_err(|_| "Local session journal is unavailable.".to_owned())?
                        .cleanup_confirmed_segments(session_id)
                        .map_err(|_| "Could not remove confirmed local evidence.".to_owned())?;
                    #[cfg(target_os = "windows")]
                    crate::windows_capture::cleanup_confirmed_staging(
                        session_id,
                        &windows_evidence_root,
                        &journal,
                    )?;
                    removed
                } else {
                    0
                };
                cleanup_session_keyring(session_id);
                return Ok(SessionCompletionReport {
                    manifest,
                    cleaned_segments,
                });
            }
            if cleanup {
                return Err(ParticipantError::new(
                    FailureReason::ReceiptRequired,
                    "A completed session receipt is required before removing local files.",
                ));
            }
            let api_base = crate::installation::api_base()
                .ok_or_else(|| "No proctoring API is configured.".to_owned())?
                .to_owned();
            ensure_upload_window(&journal, session_id)?;
            let credential = Zeroizing::new(
                read_keyring_entry(&format!("session:{session_id}"))?.ok_or_else(|| {
                    ParticipantError::new(
                        FailureReason::SavedCredentialMissing,
                        "No admitted credential exists for this session.",
                    )
                })?,
            );
            let config = interactive_upload_config(api_base);
            let manifest =
                seal_received_session(&journal, session_id, credential.as_str(), &config).map_err(
                    |error| {
                        ParticipantError::new(
                            error.reason(FailureReason::SubmissionFailed),
                            error.diagnostic(),
                        )
                    },
                )?;
            cleanup_session_keyring(session_id);
            Ok(SessionCompletionReport {
                manifest,
                cleaned_segments: 0,
            })
        },
    )
    .await
    .map_err(|_| "Completion worker stopped; local evidence remains available.".to_owned())??;
    let completed_session_id = session_id.to_string();
    if let Ok(mut authorization) = app.state::<AuthorizationState>().0.lock() {
        if authorization.status.session_id.as_deref() == Some(completed_session_id.as_str()) {
            authorization.status.state = "completed".into();
            authorization.status.message =
                "Session finalized. Sign in again to admit another recording.".into();
            authorization.status.session_id = None;
        }
    }
    Ok(report)
}

/// Run two separate media workers. A slow PUT holds only its own slot;
/// the other worker can claim another object and commit its receipt promptly.
pub fn start_background_sync(app: AppHandle) {
    let Some(api_base) = crate::installation::api_base() else {
        return;
    };
    let admission_app = app.clone();
    tauri::async_runtime::spawn(async move {
        if !crate::installation::machine_mode() {
            resume_pending_admission(&admission_app).await;
        }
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
        app.clone(),
        api_base,
        Arc::new(AtomicUsize::new(0)),
        true,
    ));
    tauri::async_runtime::spawn(run_background_submission(app));
}

async fn run_background_submission(app: AppHandle) {
    let state = app.state::<DesktopState>();
    let next = || {
        state
            .journal
            .lock()
            .ok()?
            .next_ready_submission()
            .ok()
            .flatten()
    };
    let mut cadence = tokio::time::interval(Duration::from_secs(2));
    cadence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        cadence.tick().await;
        let Some(session_id) = next() else {
            continue;
        };
        let Ok(_transition) = state.recording_transition.try_lock() else {
            continue;
        };
        if crate::recording_active(&app) != Ok(false) || next() != Some(session_id) {
            continue;
        }
        if let Err(error) = crate::finalize_idle_session(app.clone(), session_id).await {
            if let Ok(journal) = state.journal.lock() {
                let _ =
                    journal.defer_submission_with_reason(session_id, &error.detail, error.reason);
            }
        }
    }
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
                let mut config = interactive_upload_config(api_base.to_owned());
                config.operation_timeout =
                    Duration::from_secs(if events_only { 5 } else { 12 * 60 });
                config.request_timeout = Duration::from_secs(if events_only { 5 } else { 120 });
                config.max_attempts = 1;
                config.progress = Some(state.upload_progress.clone());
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
                            let _ = delete_keyring_entry(&format!("live-policy:{session_id}"));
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
                    Some(FailureReason::AuthorizationExpired),
                );
            }
            return;
        }
        if !claim_processing(app, "Resuming participant session admission.") {
            return;
        }
        let access_token = Zeroizing::new(access_token.clone());
        publish_authorization_result(
            app,
            admit_with_token(app, pending, access_token.as_str()).await,
        );
        return;
    }

    if let Some(code) = recovery_code(&pending, now) {
        if !claim_processing(app, "Resuming browser sign-in.") {
            return;
        }
        publish_authorization_result(
            app,
            finish_authorization_inner(app, pending, code.as_str()).await,
        );
        return;
    } else if pending.code.is_some() && claim_processing(app, "Checking saved browser sign-in.") {
        set_status(
            app,
            "error",
            "The saved browser sign-in expired before it could be resumed. Start sign-in again; recovery data is preserved.",
            None,
            Some(FailureReason::AuthorizationExpired),
        );
    }
    if pending.code.is_none() && pending.access_token.is_none() {
        if let Some(auth) = app.try_state::<AuthorizationState>() {
            if let Ok(mut flow) = auth.0.lock() {
                if flow.status.state == "signed_out"
                    && flow.attempt.is_none()
                    && read_pending()
                        .ok()
                        .flatten()
                        .is_some_and(|saved| saved.state == pending.state)
                {
                    flow.status.state = "authorizing".into();
                    flow.status.message =
                        "Complete sign-in in the system browser or cancel to try again.".into();
                    flow.status.expires_at = Some(pending.created_at + AUTHORIZATION_TTL_SECS);
                    flow.expire(now);
                }
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingAuthorization {
    #[serde(default)]
    exchange_started: bool,
    #[serde(default)]
    loopback_port: Option<u16>,
    #[serde(default)]
    require_issuer: bool,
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
    requested_entitlement: Option<String>,
    // Compatibility for authorizations already persisted by an older desktop.
    #[serde(default, rename = "tourId", skip_serializing_if = "Option::is_none")]
    previous_collection: Option<Uuid>,
    #[serde(default)]
    entitlement_id: Option<String>,
    idempotency_key: Uuid,
    created_at: i64,
}

impl PendingAuthorization {
    fn redirect_uri(&self) -> String {
        self.loopback_port.map_or_else(
            || REDIRECT_URI.to_owned(),
            |port| format!("http://127.0.0.1:{port}/oauth/callback"),
        )
    }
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
    #[serde(default)]
    authorization_response_iss_parameter_supported: bool,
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
        .map(|mut flow| {
            if let Ok(now) = unix_time() {
                flow.expire(now);
            }
            flow.status.clone()
        })
        .unwrap_or_else(|_| AuthorizationStatus {
            state: "unavailable".into(),
            message: "Authorization state is unavailable.".into(),
            ..AuthorizationStatus::default()
        })
}

/// Restore an existing admission for recording or evidence recovery.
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
    if !state
        .0
        .lock()
        .is_ok_and(|flow| flow.can_restore_on_startup())
    {
        return;
    }
    let now = unix_time().unwrap_or(i64::MAX);
    let sessions = desktop
        .journal
        .lock()
        .ok()
        .and_then(|journal| journal.local_sessions().ok())
        .unwrap_or_default();

    let Some(restored) = saved_admission_status(&sessions, now, check_saved_credential) else {
        return;
    };
    if let Ok(mut current) = state.0.lock() {
        if current.can_restore_on_startup() {
            current.status = restored;
        }
    }
}

fn restorable_admission(session: &LocalSession, now: i64) -> bool {
    session.status == "admitted"
        && session.upload_deadline > now
        && (session.recording_deadline > now
            || session.pending_segments > 0
            || session.confirmed_segments > 0
            || session.interrupted_segments > 0
            || session.submission_requested)
}

fn saved_admission_status(
    sessions: &[LocalSession],
    now: i64,
    check_credential: impl Fn(Uuid) -> Result<(), ParticipantError>,
) -> Option<AuthorizationStatus> {
    let mut unavailable = None;
    for session in sessions
        .iter()
        .filter(|session| restorable_admission(session, now))
    {
        let Ok(id) = Uuid::parse_str(&session.id) else {
            continue;
        };
        match check_credential(id) {
            Ok(()) => return Some(restored_admission(id)),
            Err(error) => {
                unavailable.get_or_insert_with(|| AuthorizationStatus {
                    state: "error".into(),
                    reason: Some(error.reason),
                    message: error.detail,
                    saved_session_id: Some(session.id.clone()),
                    ..AuthorizationStatus::default()
                });
            }
        }
    }
    unavailable
}

fn restored_admission(session_id: Uuid) -> AuthorizationStatus {
    AuthorizationStatus {
        state: "admitted".into(),
        session_id: Some(session_id.to_string()),
        message: "Saved session restored.".into(),
        ..AuthorizationStatus::default()
    }
}

fn check_saved_credential(session_id: Uuid) -> Result<(), ParticipantError> {
    let credential = read_keyring_entry(&format!("session:{session_id}")).map_err(|_| {
        ParticipantError::new(FailureReason::SavedCredentialLocked,
            "Could not read this session’s saved sign-in. Unlock the system credential store and try again.")
    })?;
    if credential
        .map(Zeroizing::new)
        .is_some_and(|credential| !credential.is_empty())
    {
        Ok(())
    } else {
        Err(ParticipantError::new(
            FailureReason::SavedCredentialMissing,
            "This session’s saved sign-in is missing. Its evidence is still on this device.",
        ))
    }
}

fn set_status(
    app: &AppHandle,
    state: &str,
    message: &str,
    session_id: Option<String>,
    reason: Option<FailureReason>,
) {
    if let Some(auth) = app.try_state::<AuthorizationState>() {
        if let Ok(mut flow) = auth.0.lock() {
            flow.attempt = None;
            flow.browser_url = None;
            flow.status = AuthorizationStatus {
                state: state.into(),
                message: message.into(),
                session_id,
                reason,
                ..AuthorizationStatus::default()
            };
        }
    }
}

fn claim_processing(app: &AppHandle, message: &str) -> bool {
    let Some(auth) = app.try_state::<AuthorizationState>() else {
        return false;
    };
    let Ok(mut flow) = auth.0.lock() else {
        return false;
    };
    if !matches!(flow.status.state.as_str(), "signed_out" | "error") || flow.attempt.is_some() {
        return false;
    }
    flow.status.state = "processing".into();
    flow.status.retry_admission = false;
    flow.status.message = message.into();
    flow.status.reason = None;
    true
}

fn claim_callback(auth: &AuthorizationState, link: &str) -> Result<CallbackPayload, String> {
    let mut flow = auth
        .0
        .lock()
        .map_err(|_| "Authorization state is unavailable.")?;
    if matches!(flow.status.state.as_str(), "processing" | "admitted")
        || (flow.attempt.is_some() && flow.status.expires_at.is_none())
    {
        return Err("Authorization is already being prepared or completed.".into());
    }
    let callback = validate_callback(link)?;
    if unix_time()?.saturating_sub(callback.pending.created_at) >= AUTHORIZATION_TTL_SECS {
        flow.expire(unix_time()?);
        return Err("Browser sign-in expired.".into());
    }
    flow.attempt = None;
    flow.browser_url = None;
    flow.status.browser_ready = false;
    flow.status.state = "processing".into();
    flow.status.message = "Completing browser sign-in.".into();
    flow.status.reason = None;
    flow.status.expires_at = None;
    Ok(callback)
}

#[tauri::command]
pub fn authorization_status(state: State<'_, AuthorizationState>) -> AuthorizationStatus {
    status(&state)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UploadStatus {
    session_id: Uuid,
    #[serde(flatten)]
    queue: proctoring_client_core::EvidenceQueue,
    #[serde(flatten)]
    transfer: proctoring_client_core::upload::TransferSnapshot,
}

#[tauri::command]
pub(crate) fn upload_status(
    state: State<'_, DesktopState>,
    session_id: Uuid,
) -> Result<UploadStatus, ParticipantError> {
    let queue = state
        .journal
        .lock()
        .map_err(|_| "Local evidence is unavailable.")?
        .evidence_queue(session_id)
        .map_err(|_| "Could not read the upload queue.")?;
    Ok(UploadStatus {
        session_id,
        queue,
        transfer: state.upload_progress.snapshot(session_id),
    })
}

#[tauri::command]
pub(crate) fn retry_uploads(
    state: State<'_, DesktopState>,
    session_id: Uuid,
) -> Result<(), ParticipantError> {
    ensure_upload_window(&state.journal, session_id)?;
    state
        .journal
        .lock()
        .map_err(|_| "Local evidence is unavailable.")?
        .retry_session_uploads(session_id)
        .map_err(|_| "Could not resume the upload queue.")?;
    state.upload_wakeup.notify_waiters();
    state.upload_wakeup.notify_one();
    Ok(())
}

#[tauri::command]
pub(crate) fn set_submission_requested(
    app: AppHandle,
    session_id: Uuid,
    requested: bool,
) -> Result<(), ParticipantError> {
    let state = app.state::<DesktopState>();
    let _transition = state
        .recording_transition
        .try_lock()
        .map_err(|_| "A recording or submission is already starting. Try again in a moment.")?;
    if crate::recording_active(&app)? {
        return Err(ParticipantError::new(
            FailureReason::CaptureActive,
            "Stop recording before submitting this session.",
        ));
    }
    if requested {
        ensure_upload_window(&state.journal, session_id)?;
    }
    let journal = state
        .journal
        .lock()
        .map_err(|_| "Local evidence is unavailable.")?;
    if !requested
        && journal
            .evidence_queue(session_id)
            .map_err(|_| "Could not read the submission request.")?
            .submission_locked
    {
        return Err("The manifest has already been prepared. Retry submission to recover the server receipt.".into());
    }
    journal
        .set_submission_requested(session_id, requested)
        .map_err(|_| "Could not save the submission request.")?;
    Ok(())
}

#[tauri::command]
pub async fn sync_session(
    app: AppHandle,
    session_id: String,
) -> Result<SessionSyncReport, ParticipantError> {
    let session_id =
        Uuid::parse_str(&session_id).map_err(|_| "Session identifier is invalid.".to_owned())?;
    let api_base = crate::installation::api_base()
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
            read_keyring_entry(&format!("session:{session_id}"))?.ok_or_else(|| {
                ParticipantError::new(
                    FailureReason::SavedCredentialMissing,
                    "No admitted credential exists for this session.",
                )
            })?,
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
    .map_err(|_| "Transfer worker stopped; local evidence remains available.")?
}

fn interactive_upload_config(api_base: String) -> UploadConfig {
    let mut config = UploadConfig::new(api_base);
    #[cfg(target_os = "linux")]
    if crate::installation::get().is_some_and(|c| c.managed_linux) {
        config.managed_socket = Some("/run/proctoring-transfer/transfer.sock".into());
    }
    if crate::installation::get().is_none() {
        match env::var("PROCTORING_UPLOAD_TRANSPORT").as_deref() {
            Ok("direct") | Err(_) => {}
            Ok("api_relay") => {
                let relay_base = env::var("PROCTORING_UPLOAD_RELAY_BASE")
                    .expect("PROCTORING_UPLOAD_RELAY_BASE is required for API relay uploads");
                config.use_api_relay(relay_base);
            }
            Ok(_) => panic!("PROCTORING_UPLOAD_TRANSPORT must be direct or api_relay"),
        }
    }
    config.operation_timeout = Duration::from_secs(45);
    config.request_timeout = Duration::from_secs(15);
    config.max_attempts = 1;
    config
}

/// Fetch capabilities with the admitted session credential. Credentials stay in Rust.
#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
pub async fn fetch_session_capabilities(session_id: Uuid) -> Result<SessionCapabilities, String> {
    session_capabilities_result(session_id)
        .await
        .map_err(|failure| failure.message)
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
pub(crate) struct CapabilitiesFailure {
    pub message: String,
    pub unavailable: bool,
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
pub(crate) async fn session_capabilities_result(
    session_id: Uuid,
) -> Result<SessionCapabilities, CapabilitiesFailure> {
    let rejected = |message: String| CapabilitiesFailure {
        message,
        unavailable: false,
    };
    let api_base = crate::installation::api_base()
        .ok_or_else(|| rejected("No proctoring API is configured.".into()))?;
    let credential = read_session_credential(session_id).map_err(rejected)?;
    let client = Client::builder()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(4))
        .build()
        .map_err(|_| rejected("Could not create the capability request.".into()))?;
    let response = client
        .get(format!(
            "{}/sessions/{session_id}/capabilities",
            api_base.trim_end_matches('/')
        ))
        .query(&[("media_profile", proctoring_contracts::fmp4::PROFILE)])
        .bearer_auth(credential.as_str())
        .send()
        .await
        .map_err(|error| CapabilitiesFailure {
            message: "Could not reach the server to verify this session’s rules.".into(),
            unavailable: error.is_timeout() || error.is_connect(),
        })?;
    if !response.status().is_success() {
        return Err(CapabilitiesFailure {
            message: "The server could not verify this session’s rules.".into(),
            unavailable: matches!(response.status().as_u16(), 502..=504),
        });
    }
    let capabilities = response
        .json::<SessionCapabilities>()
        .await
        .map_err(|_| rejected("The server returned invalid session rules.".into()))?;
    if capabilities.session_id != session_id {
        return Err(rejected(
            "The server returned a different session’s rules.".into(),
        ));
    }
    Ok(capabilities)
}

fn ensure_upload_window(
    journal: &std::sync::Mutex<Journal>,
    session_id: Uuid,
) -> Result<(), ParticipantError> {
    let (status, deadline) = journal
        .lock()
        .map_err(|_| "Local session journal is unavailable.".to_owned())?
        .session_sync_state(session_id)
        .map_err(|_| "Could not read the admitted session.".to_owned())?
        .ok_or_else(|| "Session is not present in the local journal.".to_owned())?;
    if status != "admitted" {
        return Err("Session is not open for evidence upload.".into());
    }
    if unix_time()? >= deadline {
        return Err(ParticipantError::new(
            FailureReason::UploadDeadlinePassed,
            "The admitted upload deadline has passed; evidence remains preserved locally.",
        ));
    }
    Ok(())
}

#[tauri::command]
pub fn begin_authorization(app: AppHandle) -> Result<AuthorizationStatus, ParticipantError> {
    Ok(begin_browser_flow(&app, None)?)
}

fn open_authorization_url(url: &Url) -> Result<(), String> {
    // Keep browser access native-only and revalidate at both launch and reopen.
    checked_https_url(
        url.as_str(),
        cfg!(any(test, feature = "ci-installed-qualification")),
    )?;
    #[cfg(feature = "ci-installed-qualification")]
    if crate::demo_bench::browser_handoff(url)? {
        return Ok(());
    }
    open::that_detached(url.as_str()).map_err(|_| "Could not open the system browser.".to_owned())
}

#[tauri::command]
pub(crate) fn reopen_authorization(
    auth: State<'_, AuthorizationState>,
) -> Result<(), ParticipantError> {
    let mut flow = auth
        .0
        .lock()
        .map_err(|_| "Authorization state is unavailable.")?;
    flow.expire(unix_time()?);
    let url = flow
        .browser_url
        .as_ref()
        .filter(|_| flow.status.state == "authorizing")
        .ok_or("There is no active browser tab to reopen. Start sign-in again.")?;
    Ok(open_authorization_url(url)?)
}

#[tauri::command]
pub(crate) fn retry_admission(app: AppHandle) -> Result<AuthorizationStatus, ParticipantError> {
    let auth = app.state::<AuthorizationState>();
    let mut flow = auth
        .0
        .lock()
        .map_err(|_| "Authorization state is unavailable.")?;
    if flow.status.state != "error" || !flow.status.retry_admission || flow.attempt.is_some() {
        return Err("There is no admission waiting to retry. Start sign-in again.".into());
    }
    let Some((pending, token)) = read_pending()?.and_then(|pending| {
        let token = Zeroizing::new(pending.access_token.clone()?);
        Some((pending, token))
    }) else {
        flow.status.retry_admission = false;
        flow.status.message = "Saved sign-in is unavailable. Start sign-in again.".into();
        flow.status.reason = Some(FailureReason::AuthorizationRestart);
        return Ok(flow.status.clone());
    };
    if !access_token_is_current(&token, unix_time()?) {
        flow.status.retry_admission = false;
        flow.status.message = "The saved sign-in expired. Start sign-in again.".into();
        flow.status.reason = Some(FailureReason::AuthorizationExpired);
        return Ok(flow.status.clone());
    }
    flow.status.state = "processing".into();
    flow.status.retry_admission = false;
    flow.status.message = "Connecting to your session…".into();
    flow.status.reason = None;
    let current = flow.status.clone();
    drop(flow);
    tauri::async_runtime::spawn(async move {
        publish_authorization_result(&app, admit_with_token(&app, pending, token.as_str()).await);
    });
    Ok(current)
}

#[tauri::command]
pub(crate) fn restore_saved_authorization(
    app: AppHandle,
    session_id: Uuid,
) -> Result<AuthorizationStatus, ParticipantError> {
    let auth = app.state::<AuthorizationState>();
    let mut flow = auth
        .0
        .lock()
        .map_err(|_| "Authorization state is unavailable.")?;
    flow.expire(unix_time()?);
    if matches!(flow.status.state.as_str(), "authorizing" | "processing") {
        return Err("Finish or cancel browser sign-in first.".into());
    }
    let state = app.state::<DesktopState>();
    ensure_upload_window(&state.journal, session_id).map_err(|error| {
        if error.reason == FailureReason::UploadDeadlinePassed {
            ParticipantError::new(FailureReason::SavedUploadExpired, error.detail)
        } else {
            error
        }
    })?;
    check_saved_credential(session_id)?;
    delete_keyring_entry(PENDING_FLOW_USER)?;
    flow.attempt = None;
    flow.browser_url = None;
    flow.status = restored_admission(session_id);
    Ok(flow.status.clone())
}

#[tauri::command]
pub fn cancel_authorization(
    auth: State<'_, AuthorizationState>,
) -> Result<AuthorizationStatus, ParticipantError> {
    let mut flow = auth
        .0
        .lock()
        .map_err(|_| "Authorization state is unavailable.")?;
    if flow.status.state != "authorizing" {
        return Err("There is no browser sign-in to cancel.".into());
    }
    if read_pending()?
        .is_some_and(|pending| pending.code.is_none() && pending.access_token.is_none())
    {
        delete_keyring_entry(PENDING_FLOW_USER)?;
    }
    flow.cancel()?;
    Ok(flow.status.clone())
}

fn begin_browser_flow(
    app: &AppHandle,
    requested_entitlement: Option<String>,
) -> Result<AuthorizationStatus, String> {
    if crate::installation::machine_mode() {
        return Err("This workstation uses machine credentials.".into());
    }
    let auth = app.state::<AuthorizationState>();
    let (attempt, initial) = {
        let mut flow = auth
            .0
            .lock()
            .map_err(|_| "Authorization state is unavailable.")?;
        (flow.begin()?, flow.status.clone())
    };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let result = begin_authorization_inner(&app, requested_entitlement, attempt).await;
        if let Err(message) = result {
            let auth = app.state::<AuthorizationState>();
            if let Ok(mut flow) = auth.0.lock() {
                if flow.attempt == Some(attempt) {
                    flow.attempt = None;
                    flow.status.state = "error".into();
                    flow.status.message = message;
                    flow.status.reason = Some(FailureReason::AuthorizationFailed);
                    flow.status.expires_at = None;
                }
            };
        }
    });
    Ok(initial)
}

async fn begin_authorization_inner(
    app: &AppHandle,
    requested_entitlement: Option<String>,
    attempt: Uuid,
) -> Result<(), String> {
    let issuer = crate::installation::issuer()
        .ok_or_else(|| "This branded build has no OIDC issuer configured.".to_owned())?
        .to_owned();
    let client_id = crate::installation::client_id()
        .ok_or_else(|| "This branded build has no OIDC client ID configured.".to_owned())?
        .to_owned();
    let api_base = crate::installation::api_base()
        .ok_or_else(|| "This branded build has no proctoring API configured.".to_owned())?
        .to_owned();
    if client_id.trim().is_empty() || client_id.len() > 256 {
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
    let api_base = api_url.as_str().trim_end_matches('/').to_owned();
    let client = http_client()?;
    let (authorization_endpoint, _, require_issuer) = discover(&client, &issuer).await?;
    let auth = app.state::<AuthorizationState>();
    let mut flow = auth
        .0
        .lock()
        .map_err(|_| "Authorization state is unavailable.")?;
    if flow.attempt != Some(attempt) {
        return Ok(());
    }
    let (code_verifier, code_challenge) = pkce_pair();
    let state = random_token();
    // Keep the idempotency key only with an unfinished admission. A later
    // intentional session for the same entitlement gets a fresh key, while a
    // retry after a lost response reuses the pending operation's key.
    let prior = read_pending()?;
    let prior = prior.filter(|pending| {
        pending.requested_entitlement == requested_entitlement
            && pending.previous_collection.is_none()
    });
    let callback = crate::portable::enabled()
        .then(crate::portable::Callback::bind)
        .transpose()?;
    let pending = PendingAuthorization {
        exchange_started: false,
        loopback_port: callback.as_ref().map(crate::portable::Callback::port),
        require_issuer,
        state: state.clone(),
        code_verifier,
        code: None,
        access_token: None,
        issuer,
        client_id: client_id.clone(),
        api_base,
        requested_entitlement,
        previous_collection: None,
        entitlement_id: prior
            .as_ref()
            .and_then(|pending| pending.entitlement_id.clone()),
        idempotency_key: prior
            .as_ref()
            .map_or_else(Uuid::new_v4, |pending| pending.idempotency_key),
        created_at: unix_time()?,
    };
    let authorization_url = authorization_request(
        authorization_endpoint,
        &pending,
        &code_challenge,
        crate::installation::audience(),
    )?;
    write_pending(&pending)?;
    if let Some(callback) = callback {
        let handle = app.clone();
        let redirect = pending.redirect_uri();
        let issuer = pending.issuer.clone();
        let expected = Zeroizing::new(state);
        std::thread::Builder::new()
            .name("portable-oidc".into())
            .spawn(move || {
                let current = || {
                    handle
                        .state::<AuthorizationState>()
                        .0
                        .lock()
                        .is_ok_and(|flow| flow.attempt == Some(attempt))
                };
                let accept = |link: &str| {
                    valid_return(link, &redirect, &issuer, require_issuer, &expected).is_ok()
                };
                if let Some(link) = callback.receive(
                    Duration::from_secs(AUTHORIZATION_TTL_SECS as u64),
                    current,
                    accept,
                ) {
                    handle_deep_link(handle, link);
                }
            })
            .map_err(|_| "Could not start the browser callback listener.".to_owned())?;
    }
    open_authorization_url(&authorization_url)?;
    flow.browser_url = Some(authorization_url);
    flow.status.browser_ready = true;
    flow.status.message = "Complete sign-in in the system browser.".into();
    flow.status.expires_at = Some(pending.created_at + AUTHORIZATION_TTL_SECS);
    Ok(())
}

pub fn handle_deep_link(app: AppHandle, link: String) {
    if let Some(requested_entitlement) = launch_entitlement(&link) {
        let _ = begin_browser_flow(&app, requested_entitlement);
        return;
    }
    tauri::async_runtime::spawn(async move {
        let link = Zeroizing::new(link);
        finish_authorization(app, link.as_str()).await;
    });
}

fn launch_entitlement(link: &str) -> Option<Option<String>> {
    let launch = Url::parse(link).ok()?;
    if launch.scheme() != "proctoring"
        || launch.host_str() != Some("launch")
        || launch.port().is_some()
        || !matches!(launch.path(), "" | "/")
        || launch.username() != ""
        || launch.password().is_some()
        || launch.fragment().is_some()
    {
        return None;
    }
    let mut requested = None;
    for (key, value) in launch.query_pairs() {
        if key != "entitlement_id" || requested.is_some() || !valid_entitlement_id(&value) {
            return None;
        }
        requested = Some(value.into_owned());
    }
    Some(requested)
}

fn valid_entitlement_id(id: &str) -> bool {
    !id.trim().is_empty() && id.len() <= 128 && !id.chars().any(char::is_control)
}

async fn finish_authorization(app: AppHandle, link: &str) {
    let Some(auth) = app.try_state::<AuthorizationState>() else {
        return;
    };
    let callback = match claim_callback(&auth, link) {
        Ok(callback) => callback,
        // Ignore unrelated and malformed deep links so an unrelated app
        // cannot overwrite the visible authorization state.
        Err(_) => return,
    };
    let CallbackPayload {
        pending,
        code,
        provider_error,
    } = callback;
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
    let result = if provider_error {
        Err(AuthorizationFailure {
            message: "Sign-in was canceled or declined in the browser.".into(),
            reason: FailureReason::AuthorizationDenied,
            retry_admission: false,
        })
    } else {
        finish_authorization_inner(&app, pending, code.as_str()).await
    };
    publish_authorization_result(&app, result);
}

struct AuthorizationFailure {
    message: String,
    retry_admission: bool,
    reason: FailureReason,
}

impl From<String> for AuthorizationFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            retry_admission: false,
            reason: FailureReason::AuthorizationFailed,
        }
    }
}

impl From<&str> for AuthorizationFailure {
    fn from(message: &str) -> Self {
        message.to_owned().into()
    }
}

impl AuthorizationFailure {
    fn expired(message: &str) -> Self {
        Self {
            message: message.into(),
            retry_admission: false,
            reason: FailureReason::AuthorizationExpired,
        }
    }

    fn temporary() -> Self {
        Self {
            message: "Browser sign-in succeeded. The Proctoring service is temporarily unavailable. Retry opening your session.".into(),
            retry_admission: true,
            reason: FailureReason::AuthorizationRetry,
        }
    }
}

fn publish_authorization_result(
    app: &AppHandle,
    result: Result<(Uuid, bool), AuthorizationFailure>,
) {
    match result {
        Ok((session_id, cleanup_warning)) => set_status(
            app,
            "admitted",
            if cleanup_warning {
                "Session opened. Some optional recovery data could not be saved."
            } else {
                "Session opened."
            },
            Some(session_id.to_string()),
            None,
        ),
        Err(failure) => {
            let auth = app.state::<AuthorizationState>();
            if let Ok(mut flow) = auth.0.lock() {
                flow.attempt = None;
                flow.browser_url = None;
                flow.status = AuthorizationStatus {
                    state: "error".into(),
                    message: failure.message,
                    reason: Some(failure.reason),
                    retry_admission: failure.retry_admission,
                    ..AuthorizationStatus::default()
                };
            };
        }
    }
}

struct CallbackPayload {
    pending: PendingAuthorization,
    code: Zeroizing<String>,
    provider_error: bool,
}

fn validate_callback(link: &str) -> Result<CallbackPayload, String> {
    let pending = read_pending()?
        .ok_or_else(|| "No sign-in request is waiting for a callback.".to_owned())?;
    checked_callback(link, pending)
}

fn checked_callback(link: &str, pending: PendingAuthorization) -> Result<CallbackPayload, String> {
    let (code, provider_error) = valid_return(
        link,
        &pending.redirect_uri(),
        &pending.issuer,
        pending.require_issuer,
        &pending.state,
    )?;
    Ok(CallbackPayload {
        pending,
        code: code.unwrap_or_default(),
        provider_error,
    })
}

// Validate before consuming the one-shot loopback listener, and again against
// the current keyring entry when claiming either kind of callback.
fn valid_return(
    link: &str,
    redirect: &str,
    issuer: &str,
    require_issuer: bool,
    state: &str,
) -> Result<(Option<Zeroizing<String>>, bool), String> {
    let (returned_state, code, provider_error) = parse_return(link, redirect)?;
    if !constant_time_equal(returned_state.as_bytes(), state.as_bytes()) {
        return Err("Authorization callback state did not match.".into());
    }
    let url = Url::parse(link).map_err(|_| "Invalid callback.")?;
    let mut issuers = url.query_pairs().filter(|(k, _)| k == "iss");
    match issuers.next() {
        Some((_, value)) if value == issuer && issuers.next().is_none() => {}
        None if !require_issuer => {}
        _ => return Err("Unexpected callback issuer.".into()),
    }
    Ok((code, provider_error))
}

#[cfg(test)]
fn callback_parameters(link: &str) -> Result<(String, Option<Zeroizing<String>>, bool), String> {
    parse_return(link, REDIRECT_URI)
}

fn parse_return(
    link: &str,
    redirect: &str,
) -> Result<(String, Option<Zeroizing<String>>, bool), String> {
    if link.split_once('?').map(|(base, _)| base) != Some(redirect) || link.contains('#') {
        return Err("Authorization callback is not for this application.".into());
    }
    let callback = Url::parse(link).map_err(|_| "Authorization callback is invalid.".to_owned())?;
    let mut code = None;
    let mut returned_state = None;
    let mut has_error = false;
    for (key, value) in callback.query_pairs() {
        match key.as_ref() {
            "code" if code.is_none() => code = Some(Zeroizing::new(value.into_owned())),
            "state" if returned_state.is_none() => returned_state = Some(value.into_owned()),
            "error" if !has_error && !value.is_empty() => has_error = true,
            "code" | "state" | "error" => return Err("Authorization callback is invalid.".into()),
            _ => {}
        }
    }
    let returned_state =
        returned_state.ok_or_else(|| "Authorization callback did not include state.".to_owned())?;
    if has_error {
        if code.is_some() {
            return Err("Conflicting authorization response.".into());
        }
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
) -> Result<(Uuid, bool), AuthorizationFailure> {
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
            return Err(AuthorizationFailure::expired(
                "The saved sign-in expired before admission completed. Start sign-in again.",
            ));
        }
        Zeroizing::new(token.clone())
    } else {
        if unix_time()?.saturating_sub(pending.created_at) > AUTHORIZATION_TTL_SECS {
            return Err(AuthorizationFailure::expired(
                "Browser sign-in expired. Start a new authorization request.",
            ));
        }
        if pending.exchange_started {
            return Err("Sign-in code was already submitted. Start sign-in again.".into());
        }
        // An interrupted exchange has an unknown outcome. Never replay its code.
        pending.exchange_started = true;
        write_pending(&pending)?;
        let token = exchange_code(&pending, code).await?;
        if !access_token_is_current(token.as_str(), unix_time()?) {
            return Err(AuthorizationFailure::expired(
                "Identity provider returned an expired access token.",
            ));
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
) -> Result<(Uuid, bool), AuthorizationFailure> {
    let admission = request_admission(&pending, access_token).await?;
    let (session_id, warning) = persist_admission(app, admission)?;
    Ok((
        session_id,
        warning || delete_keyring_entry(PENDING_FLOW_USER).is_err(),
    ))
}

#[cfg(target_os = "linux")]
pub(crate) fn admit_machine(app: &AppHandle, admission: AdmissionResponse) -> Result<Uuid, String> {
    if !crate::installation::machine_mode() || admission.recording_deadline <= unix_time()? {
        return Err("Machine recording unavailable.".into());
    }
    let (session, _) = persist_admission(app, admission)?;
    set_status(
        app,
        "admitted",
        "Machine authorized.",
        Some(session.to_string()),
        None,
    );
    Ok(session)
}

fn persist_admission(
    app: &AppHandle,
    mut admission: AdmissionResponse,
) -> Result<(Uuid, bool), String> {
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
    Ok((admission.session_id, policy_cache_warning))
}

fn unix_time() -> Result<i64, String> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .map_err(|_| "System clock is before Unix epoch.".into())
}

async fn discover(client: &Client, issuer: &str) -> Result<(Url, Url, bool), String> {
    checked_https_url(
        issuer,
        cfg!(any(test, feature = "ci-installed-qualification")),
    )?;
    let discovery_url = format!(
        "{}/.well-known/openid-configuration",
        issuer.trim_end_matches('/')
    );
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
    checked_https_url(
        &metadata.issuer,
        cfg!(any(test, feature = "ci-installed-qualification")),
    )?;
    let authorization_endpoint = checked_https_url(
        &metadata.authorization_endpoint,
        cfg!(any(test, feature = "ci-installed-qualification")),
    )?;
    let token_endpoint = checked_https_url(
        &metadata.token_endpoint,
        cfg!(any(test, feature = "ci-installed-qualification")),
    )?;
    if metadata.issuer != issuer {
        return Err("OIDC provider issuer did not match configuration.".into());
    }

    Ok((
        authorization_endpoint,
        token_endpoint,
        metadata.authorization_response_iss_parameter_supported,
    ))
}

fn authorization_request(
    authorization_endpoint: Url,
    pending: &PendingAuthorization,
    code_challenge: &str,
    audience: Option<&str>,
) -> Result<Url, String> {
    if authorization_endpoint.query_pairs().any(|(k, _)| {
        matches!(
            k.as_ref(),
            "client_id"
                | "redirect_uri"
                | "response_type"
                | "state"
                | "code_challenge"
                | "code_challenge_method"
                | "audience"
                | "scope"
        )
    }) {
        return Err("Ambiguous discovery endpoint.".into());
    }
    let mut authorization_url = authorization_endpoint;
    authorization_url
        .query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &pending.client_id)
        .append_pair("redirect_uri", &pending.redirect_uri())
        .append_pair("scope", "openid")
        .append_pair("state", &pending.state)
        .append_pair("code_challenge", code_challenge)
        .append_pair("code_challenge_method", "S256");
    if let Some(audience) = audience.filter(|value| !value.is_empty()) {
        authorization_url
            .query_pairs_mut()
            .append_pair("audience", audience);
    }
    Ok(authorization_url)
}

async fn exchange_code(
    pending: &PendingAuthorization,
    code: &str,
) -> Result<Zeroizing<String>, String> {
    let client = http_client()?;
    let (_, token_endpoint, _) = discover(&client, &pending.issuer).await?;
    let response = client
        .post(token_endpoint)
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", pending.client_id.as_str()),
            ("code", code),
            ("redirect_uri", pending.redirect_uri().as_str()),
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
) -> Result<AdmissionResponse, AuthorizationFailure> {
    let client = http_client()?;
    // The launch link only selects a claim. The API verifies the signed grant.
    let entitlement_id = participant_entitlement(
        access_token,
        pending.requested_entitlement.as_deref(),
        pending.previous_collection,
        unix_time()?,
    )?;
    let idempotency_key = pending_operation_key(Some(pending), &entitlement_id);
    if pending.entitlement_id.as_deref() != Some(entitlement_id.as_str()) {
        // Persist the selected grant before admission so a retry after a lost
        // response uses the same key for this grant.
        let mut persisted = read_pending()?.ok_or("Sign-in recovery is unavailable.")?;
        if persisted.state != pending.state {
            return Err("A newer sign-in has replaced this request.".into());
        }
        persisted.entitlement_id = Some(entitlement_id.clone());
        persisted.idempotency_key = idempotency_key;
        write_pending(&persisted)?;
    }
    let request = AdmissionRequest {
        entitlement_id,
        idempotency_key,
    };
    let endpoint = format!("{}/sessions/admit", pending.api_base);
    let response = client
        .post(endpoint)
        .header(
            proctoring_contracts::LIVE_POLICY_SUPPORT_HEADER,
            proctoring_contracts::LIVE_POLICY_SUPPORT_VERSION,
        )
        .bearer_auth(access_token)
        .json(&request)
        .send()
        .await
        .map_err(|_| AuthorizationFailure::temporary())?;
    if matches!(response.status().as_u16(), 408 | 429 | 500..=599) {
        return Err(AuthorizationFailure::temporary());
    }
    if response.status() == reqwest::StatusCode::UPGRADE_REQUIRED {
        return Err("Update Proctoring to open sessions that require live sharing.".into());
    }
    if !response.status().is_success() {
        return Err("The proctoring service rejected session admission.".into());
    }
    response.json().await.map_err(|error| {
        if error.is_timeout() || error.is_body() {
            AuthorizationFailure::temporary()
        } else {
            "The Proctoring service returned an invalid admission response.".into()
        }
    })
}

fn matches_identity(claims: &serde_json::Value, issuer: &str, audience: &str) -> bool {
    claims["iss"].as_str() == Some(issuer)
        && (claims["aud"].as_str() == Some(audience)
            || claims["aud"].as_array().is_some_and(|list| {
                list.iter().all(|x| x.is_string())
                    && list.iter().any(|x| x.as_str() == Some(audience))
            }))
}

fn participant_entitlement(
    access_token: &str,
    requested: Option<&str>,
    previous_collection: Option<Uuid>,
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
    if let Some(c) = crate::installation::get() {
        if !matches_identity(&claims, &c.issuer, &c.audience) {
            return Err("Unexpected access token issuer or audience.".into());
        }
    }
    let claim_path = crate::installation::claim_path().unwrap_or("ext.proctoring");
    let grants = claim_path
        .split('.')
        .try_fold(&claims, |value, key| value.get(key))
        .and_then(|value| value.get("entitlements"))
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| "Your account has no recording session.".to_owned())?;
    let matches = grants
        .iter()
        .filter_map(|grant| {
            let kind = grant.get("kind")?.as_str()?;
            let collection_id = Uuid::parse_str(grant.get("collection_id")?.as_str()?).ok()?;
            let scopes = grant.get("scopes")?.as_array()?;
            let may_create = scopes
                .iter()
                .any(|scope| scope.as_str() == Some("session:create"));
            let recording_deadline =
                proctoring_contracts::oidc_epoch_seconds(grant.get("recording_deadline")?)?;
            let upload_deadline =
                proctoring_contracts::oidc_epoch_seconds(grant.get("upload_deadline")?)?;
            let retention_deadline =
                proctoring_contracts::oidc_epoch_seconds(grant.get("retention_deadline")?)?;
            let id = grant.get("id")?.as_str()?;
            (kind == "participant"
                && previous_collection.is_none_or(|expected| collection_id == expected)
                && requested.is_none_or(|expected| id == expected)
                && may_create
                && now < recording_deadline
                && upload_deadline >= recording_deadline
                && retention_deadline >= upload_deadline
                && valid_entitlement_id(id))
            .then(|| id.to_owned())
        })
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [id] => Ok(id.clone()),
        [] => Err("No active recording session is assigned to your account.".into()),
        _ => Err(
            "Several recording sessions are available. Open the session link from your organizer."
                .into(),
        ),
    }
}

fn recovery_code(pending: &PendingAuthorization, now: i64) -> Option<Zeroizing<String>> {
    if pending.exchange_started
        || pending.access_token.is_some()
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
        .filter(|pending| {
            pending.entitlement_id.as_deref() == Some(entitlement_id)
                || pending.entitlement_id.is_none()
                || pending.previous_collection.is_some()
        })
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
            let record: PendingAuthorization = serde_json::from_str(value.as_str())
                .map_err(|_| "Stored browser authorization state is invalid.".to_owned())?;
            if crate::installation::get().is_some_and(|c| {
                c.issuer != record.issuer
                    || c.api_base != record.api_base
                    || c.client_id != record.client_id
            }) {
                return Err("Stored authorization belongs to a different installation.".to_owned());
            }
            Ok(record)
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

fn credential_entry(username: &str) -> Result<Entry, String> {
    let scoped =
        crate::installation::get().map(|c| format!("{}.{}", KEYRING_SERVICE, c.namespace()));
    let service = scoped.as_deref().unwrap_or(KEYRING_SERVICE);
    #[cfg(feature = "ci-installed-qualification")]
    let demo_service = crate::demo_bench::enabled()
        .then(|| std::env::var("PROCTORING_DEMO_KEYRING_SERVICE").ok())
        .flatten();
    #[cfg(feature = "ci-installed-qualification")]
    let service = demo_service.as_deref().unwrap_or(service);
    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
    let entry = {
        use keyring_core::api::CredentialStoreApi;
        // Match keyring 3's default target as well as service and username.
        // Reconnect on each operation so the next retry can recover a lost bus.
        let modifiers = std::collections::HashMap::from([("target", "default")]);
        dbus_secret_service_keyring_store::Store::new()
            .and_then(|store| store.build(service, username, Some(&modifiers)))
    };
    #[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd")))]
    let entry = Entry::new(service, username);
    entry.map_err(|_| "OS credential store is unavailable.".to_owned())
}

pub(crate) fn read_keyring_entry(username: &str) -> Result<Option<String>, String> {
    let entry = credential_entry(username)?;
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

pub(crate) fn write_keyring_entry(username: &str, value: &str) -> Result<(), String> {
    let entry = credential_entry(username)?;
    entry
        .set_password(value)
        .map_err(|_| "Could not write OS credential store.".into())
}

pub(crate) fn delete_keyring_entry(username: &str) -> Result<(), String> {
    let entry = credential_entry(username)?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(_) => Err("Could not clear OS credential store.".into()),
    }
}

fn cleanup_session_keyring(session_id: Uuid) {
    for entry in [
        format!("session:{session_id}"),
        format!("process-risk-policy:{session_id}"),
        format!("live-policy:{session_id}"),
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

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires an isolated D-Bus session with an unlocked Secret Service"]
    fn linux_keyring_legacy_interop() {
        use dbus_secret_service::{EncryptionType, SecretService};
        use std::collections::HashMap;

        let bus = SecretService::connect(EncryptionType::Dh).unwrap();
        let collection = bus.get_default_collection().unwrap();
        let user = format!("session:{}", Uuid::new_v4());
        let other = format!("session:{}", Uuid::new_v4());
        // Seed the attributes written by keyring 3 independently of the new store.
        let attributes = HashMap::from([
            ("service", KEYRING_SERVICE),
            ("username", user.as_str()),
            ("target", "default"),
            ("application", "rust-keyring"),
        ]);
        let legacy = collection
            .create_item("Legacy fixture", attributes, b"old", false, "text/plain")
            .unwrap();
        assert_eq!(read_keyring_entry(&user).unwrap().as_deref(), Some("old"));
        assert_eq!(read_keyring_entry(&other).unwrap(), None);
        write_keyring_entry(&other, "separate").unwrap();
        write_keyring_entry(&user, "renewed").unwrap();
        assert_eq!(legacy.get_secret().unwrap().as_slice(), b"renewed");
        delete_keyring_entry(&user).unwrap();
        delete_keyring_entry(&user).unwrap();
        assert_eq!(read_keyring_entry(&user).unwrap(), None);
        assert_eq!(
            read_keyring_entry(&other).unwrap().as_deref(),
            Some("separate")
        );
        delete_keyring_entry(&other).unwrap();
    }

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
            last_upload_reason: None,
            submission_requested: false,
        };

        assert!(restorable_admission(&session("admitted", 101, 201), 100));
        assert!(!restorable_admission(&session("recording", 101, 201), 100));
        assert!(!restorable_admission(&session("completed", 101, 201), 100));
        assert!(!restorable_admission(&session("admitted", 100, 201), 100));
        assert!(!restorable_admission(&session("admitted", 101, 100), 100));

        let mut interrupted = session("admitted", 100, 201);
        interrupted.interrupted_segments = 1;
        assert!(restorable_admission(&interrupted, 100));
        interrupted.interrupted_segments = 0;
        interrupted.pending_segments = 1;
        assert!(restorable_admission(&interrupted, 100));
        interrupted.pending_segments = 0;
        interrupted.confirmed_segments = 1;
        assert!(restorable_admission(&interrupted, 100));
        interrupted.confirmed_segments = 0;
        interrupted.submission_requested = true;
        assert!(restorable_admission(&interrupted, 100));
        assert!(!restorable_admission(&interrupted, 201));
    }

    #[test]
    fn startup_recovers_queued_submission_from_the_reopened_journal() {
        let id = Uuid::new_v4();
        let root = std::env::temp_dir().join(format!("proctoring-admission-recovery-{id}"));
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("journal.sqlite");
        let media = root.join("media");
        {
            let mut journal = Journal::open_with_media_root(&db, &media).unwrap();
            journal.admit(id, 100, 201).unwrap();
            journal.set_submission_requested(id, true).unwrap();
        }
        let sessions = Journal::open_with_media_root(&db, &media)
            .unwrap()
            .local_sessions()
            .unwrap();
        let restored = saved_admission_status(&sessions, 101, |requested_id| {
            assert_eq!(requested_id, id);
            Ok(())
        })
        .unwrap();
        assert_eq!(restored.state, "admitted");
        assert_eq!(restored.session_id, Some(id.to_string()));
        let missing = saved_admission_status(&sessions, 101, |_| {
            Err(ParticipantError::new(
                FailureReason::SavedCredentialMissing,
                "Saved sign-in is missing.",
            ))
        })
        .unwrap();
        assert_eq!(missing.state, "error");
        assert_eq!(missing.reason, Some(FailureReason::SavedCredentialMissing));
        assert_eq!(missing.session_id, None);
        assert_eq!(missing.saved_session_id, Some(id.to_string()));
        assert!(sessions[0].submission_requested);
        assert!(
            saved_admission_status(&sessions, 201, |_| panic!("expired session checked")).is_none()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn canceling_a_browser_request_prevents_a_late_startup_restore() {
        let mut flow = AuthorizationFlow::default();
        assert!(flow.can_restore_on_startup());
        flow.begin().unwrap();
        flow.cancel().unwrap();
        assert_eq!(flow.status.state, "signed_out");
        assert!(!flow.can_restore_on_startup());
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
    fn token_identity_is_exact() {
        let c = serde_json::json!({"iss":"https://id.test/","aud":["another","a"]});
        assert!(matches_identity(&c, "https://id.test/", "a"));
        assert!(!matches_identity(&c, "https://id.test", "a"));
        assert!(!matches_identity(&c, "https://id.test/", "b"));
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
        let target = "http://127.0.0.1:49152/oauth/callback";
        let link = format!("{target}?code=test&state=xyz");
        assert!(parse_return(&link, target).is_ok());
        assert!(parse_return(&link, REDIRECT_URI).is_err());
        assert!(parse_return(&link, "http://127.0.0.1:49153/oauth/callback").is_err());
        assert!(parse_return(&format!("{link}&error=denied"), target).is_err());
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
    fn organizer_launch_accepts_no_selector_or_one_opaque_entitlement() {
        assert_eq!(launch_entitlement("proctoring://launch"), Some(None));
        assert_eq!(
            launch_entitlement("proctoring://launch?entitlement_id=session-42"),
            Some(Some("session-42".into()))
        );
        assert!(
            launch_entitlement("proctoring://launch?entitlement_id=x&entitlement_id=y").is_none()
        );
        assert!(launch_entitlement("proctoring://launch?entitlement_id=%00").is_none());
        assert!(
            launch_entitlement("proctoring://launch?issuer=https%3A%2F%2Fother.test").is_none()
        );
        assert!(launch_entitlement("https://launch?entitlement_id=other").is_none());
        assert!(launch_entitlement("proctoring://launch:1234").is_none());
    }

    #[test]
    fn canceled_and_expired_attempts_do_not_survive_a_new_sign_in() {
        let mut flow = AuthorizationFlow::default();
        let first = flow.begin().unwrap();
        assert!(flow.begin().is_err());
        flow.cancel().unwrap();
        assert_ne!(flow.attempt, Some(first));
        let next = flow.begin().unwrap();
        assert_ne!(first, next);
        flow.status.expires_at = Some(10);
        flow.expire(10);
        assert_eq!(flow.status.state, "error");
        assert_eq!(flow.attempt, None);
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
            participant_entitlement(&token, None, None, 100).unwrap(),
            "participant-entitlement"
        );
        assert!(participant_entitlement(&token, None, None, 200).is_err());

        let mut no_scope = entitlement.clone();
        no_scope["scopes"] = serde_json::json!(["analysis:write"]);
        let token = fake_access_token(serde_json::json!({
            "ext": { "proctoring": { "entitlements": [no_scope] } }
        }));
        assert!(participant_entitlement(&token, None, None, 100).is_err());

        let mut short_retention = entitlement;
        short_retention["retention_deadline"] = serde_json::json!(299);
        let token = fake_access_token(serde_json::json!({
            "ext": { "proctoring": { "entitlements": [short_retention] } }
        }));
        assert!(participant_entitlement(&token, None, None, 100).is_err());
    }

    #[test]
    fn pending_flow_round_trips_consumed_code_and_short_lived_token_for_restart() {
        let pending = PendingAuthorization {
            exchange_started: false,
            require_issuer: true,
            loopback_port: None,
            state: "state".into(),
            code_verifier: "verifier".into(),
            code: Some("ephemeral-code".into()),
            access_token: Some("short-lived-access-token".into()),
            issuer: "https://auth.example.test".into(),
            client_id: "desktop-client".into(),
            api_base: "https://proctoring.example.test/v1".into(),
            requested_entitlement: None,
            previous_collection: None,
            entitlement_id: Some("entitlement".into()),
            idempotency_key: Uuid::new_v4(),
            created_at: 1,
        };
        let value = serde_json::to_string(&pending).unwrap();
        // Pending authorization is serialized only into the OS keyring. Keep
        // the exchange result there so a restart won't replay a consumed code.
        assert!(value.contains("short-lived-access-token"));
        let restored: PendingAuthorization = serde_json::from_str(&value).unwrap();
        assert_eq!(restored.state, pending.state);
        assert!(restored.require_issuer);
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
            exchange_started: false,
            require_issuer: false,
            loopback_port: None,
            state: "state".into(),
            code_verifier: "verifier".into(),
            code: Some("one-time-code".into()),
            access_token: None,
            issuer: "https://auth.example.test".into(),
            client_id: "desktop-client".into(),
            api_base: "https://proctoring.example.test/v1".into(),
            requested_entitlement: None,
            previous_collection: None,
            entitlement_id: Some("entitlement".into()),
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

        pending.exchange_started = true;
        assert!(recovery_code(&pending, 1_001).is_none());
        pending.exchange_started = false;
        pending.access_token = Some("already-exchanged-token".into());
        assert!(recovery_code(&pending, 1_001).is_none());
    }

    #[test]
    fn admission_key_is_stable_for_an_unfinished_operation_but_fresh_for_a_new_one() {
        let prior = PendingAuthorization {
            exchange_started: false,
            require_issuer: false,
            loopback_port: None,
            state: "old-state".into(),
            code_verifier: "old-verifier".into(),
            code: None,
            access_token: None,
            issuer: "https://auth.example.test".into(),
            client_id: "desktop-client".into(),
            api_base: "https://proctoring.example.test/v1".into(),
            requested_entitlement: None,
            previous_collection: None,
            entitlement_id: Some("entitlement-a".into()),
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
    fn multiple_recording_grants_require_an_explicit_match() {
        let collection = "94bf5865-a762-42e4-bebb-5a8adf48fc67";
        let claim = |id: &str, kind: &str| {
            serde_json::json!({
                "id": id, "kind": kind, "collection_id": collection, "scopes": ["session:create"],
                "recording_deadline": 2000, "upload_deadline": 3000, "retention_deadline": 4000
            })
        };
        let token = fake_access_token(serde_json::json!({
            "ext": { "proctoring": { "entitlements": [
                claim("review", "reviewer"),
                claim("record-one", "participant"),
                claim("record-two", "participant")
            ] } }
        }));
        assert!(participant_entitlement(&token, None, None, 1000).is_err());
        assert_eq!(
            participant_entitlement(&token, Some("record-two"), None, 1000).unwrap(),
            "record-two"
        );
        assert!(participant_entitlement(&token, Some("review"), None, 1000).is_err());
        assert!(participant_entitlement("not-a-token", None, None, 1000).is_err());
    }
}

#[cfg(test)]
#[path = "oidc_tests.rs"]
mod oidc_tests;
