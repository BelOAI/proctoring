//! Rust-owned LiveKit publisher lease control.
//!
//! This controller manages the authorized lease lifecycle only. The native
//! LiveKit media transport is not connected yet, so an acquired lease is
//! explicitly reported as `lease_only`; no audio or video is published.
//! Publisher JWTs are parsed and immediately zeroized without crossing Tauri
//! IPC or being persisted.

use crate::{auth, DesktopState};
use serde::{Deserialize, Deserializer, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{command, State};
use tokio::sync::Mutex;
use url::Url;
use uuid::Uuid;
use zeroize::Zeroizing;

#[derive(Default)]
pub struct LivePublisherState(Mutex<LeaseState>);

#[derive(Default)]
enum LeaseState {
    #[default]
    Idle,
    Active(ActiveLease),
}

#[derive(Clone)]
struct ActiveLease {
    session_id: Uuid,
    lease_id: Uuid,
    expires_at: i64,
    token_expires_at: i64,
    livekit_url: String,
    room: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LivePublisherStatus {
    pub state: &'static str,
    pub session_id: Option<String>,
    pub lease_id: Option<String>,
    pub expires_at: Option<i64>,
    pub token_expires_at: Option<i64>,
    pub livekit_url: Option<String>,
    pub room: Option<String>,
    pub media_transport: &'static str,
    pub message: &'static str,
}

#[derive(Deserialize)]
pub(crate) struct PublisherGrant {
    pub(crate) lease_id: Uuid,
    pub(crate) session_id: Uuid,
    pub(crate) role: String,
    #[serde(default)]
    pub(crate) publish_sources: Vec<String>,
    pub(crate) room: String,
    pub(crate) livekit_url: String,
    #[serde(deserialize_with = "deserialize_livekit_token")]
    pub(crate) token: Zeroizing<String>,
    pub(crate) expires_at: i64,
    pub(crate) token_expires_at: i64,
}

fn deserialize_livekit_token<'de, D>(deserializer: D) -> Result<Zeroizing<String>, D::Error>
where
    D: Deserializer<'de>,
{
    String::deserialize(deserializer).map(Zeroizing::new)
}

fn idle_status() -> LivePublisherStatus {
    LivePublisherStatus {
        state: "idle",
        session_id: None,
        lease_id: None,
        expires_at: None,
        token_expires_at: None,
        livekit_url: None,
        room: None,
        media_transport: "unavailable",
        message: "Native LiveKit media transport is not connected; no media is being published.",
    }
}

fn active_status(lease: &ActiveLease) -> LivePublisherStatus {
    let expired = unix_time().is_ok_and(|now| now >= lease.expires_at);
    LivePublisherStatus {
        state: if expired { "expired" } else { "lease_only" },
        session_id: Some(lease.session_id.to_string()),
        lease_id: Some(lease.lease_id.to_string()),
        expires_at: Some(lease.expires_at),
        token_expires_at: Some(lease.token_expires_at),
        livekit_url: Some(lease.livekit_url.clone()),
        room: Some(lease.room.clone()),
        media_transport: "unavailable",
        message: if expired {
            "Publisher lease expired; no media was published. Release it or acquire a new lease."
        } else {
            "Publisher lease is authorized, but native media transport is not connected. No audio or video is being published."
        },
    }
}

fn unix_time() -> Result<i64, String> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .map_err(|error| format!("system clock is before Unix epoch: {error}"))
}

fn api_base() -> Result<String, String> {
    let value = option_env!("PROCTORING_API_BASE")
        .ok_or_else(|| "This branded build has no proctoring API configured.".to_owned())?;
    let url =
        Url::parse(value).map_err(|_| "Configured proctoring API URL is invalid.".to_owned())?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || url.username() != ""
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.path().trim_end_matches('/').ends_with("/v1")
    {
        return Err("Configured proctoring API URL must be an HTTPS /v1 endpoint.".into());
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

pub(crate) async fn reviewer_requested(session_id: Uuid) -> Result<bool, String> {
    static CLIENT: std::sync::OnceLock<Result<reqwest::Client, reqwest::Error>> =
        std::sync::OnceLock::new();
    let client = CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(5))
                .redirect(reqwest::redirect::Policy::none())
                .build()
        })
        .as_ref()
        .map_err(|_| "Could not initialize the live-view client.")?;
    let credential = auth::read_session_credential(session_id)?;
    let base = api_base()?;
    let response = client
        .get(format!("{base}/sessions/{session_id}/live-view/publisher"))
        .bearer_auth(credential.as_str())
        .send()
        .await
        .map_err(|_| "Could not check for reviewer requests.")?;
    if !response.status().is_success() {
        return Err("The server could not authorize reviewer requests for this session.".into());
    }
    response
        .json()
        .await
        .map_err(|_| "The server returned an invalid reviewer request.".into())
}

async fn publisher_request(
    session_id: Uuid,
    lease_id: Uuid,
    credential: &str,
    renew: bool,
) -> Result<PublisherGrant, String> {
    let base = api_base()?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "Could not initialize the proctoring API client.".to_owned())?;
    let endpoint = if renew {
        format!("{base}/sessions/{session_id}/live-view/publisher/{lease_id}/renew")
    } else {
        format!("{base}/sessions/{session_id}/live-view/publisher")
    };
    let mut request = client.post(endpoint).bearer_auth(credential);
    if !renew {
        request = request.json(&serde_json::json!({ "lease_id": lease_id }));
    }
    let response = request
        .send()
        .await
        .map_err(|_| "Could not reach the proctoring live-view API.".to_owned())?;
    let status = response.status();
    if !status.is_success() {
        return Err(match status.as_u16() {
            401 | 403 => "This session is not authorized to publish live media.".into(),
            409 => {
                "No authorized viewers are active, or the publisher lease is no longer available."
                    .into()
            }
            429 => "The live-view API is busy; retry shortly.".into(),
            _ => "The live-view API could not grant a publisher lease.".into(),
        });
    }
    response
        .json::<PublisherGrant>()
        .await
        .map_err(|_| "The proctoring API returned an invalid publisher grant.".to_owned())
}

pub(crate) async fn request_publisher_grant(
    session_id: Uuid,
    lease_id: Uuid,
    renew: bool,
) -> Result<PublisherGrant, String> {
    let credential = auth::read_session_credential(session_id)?;
    let grant = publisher_request(session_id, lease_id, credential.as_str(), renew).await?;
    validate_grant(&grant, session_id, lease_id)?;
    Ok(grant)
}

pub(crate) async fn record_microphone_consent(
    session_id: Uuid,
    policy_version: u32,
) -> Result<(), String> {
    consent_request(session_id, "microphone", Some(policy_version)).await
}

pub(crate) async fn revoke_microphone_consent(session_id: Uuid) -> Result<(), String> {
    consent_request(session_id, "microphone", None).await
}

pub(crate) async fn record_camera_consent(
    session_id: Uuid,
    policy_version: u32,
) -> Result<(), String> {
    consent_request(session_id, "camera", Some(policy_version)).await
}

pub(crate) async fn revoke_camera_consent(session_id: Uuid) -> Result<(), String> {
    consent_request(session_id, "camera", None).await
}

pub(crate) async fn record_system_audio_consent(
    session_id: Uuid,
    policy_version: u32,
) -> Result<(), String> {
    consent_request(session_id, "system_audio", Some(policy_version)).await
}

pub(crate) async fn revoke_system_audio_consent(session_id: Uuid) -> Result<(), String> {
    consent_request(session_id, "system_audio", None).await
}

pub(crate) async fn consent_request(
    session_id: Uuid,
    source: &'static str,
    policy_version: Option<u32>,
) -> Result<(), String> {
    let credential = auth::read_session_credential(session_id)?;
    let base = api_base()?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "Could not initialize the live-media consent client.".to_owned())?;
    let response = if let Some(policy_version) = policy_version {
        client
            .post(format!("{base}/sessions/{session_id}/live-view/consents"))
            .bearer_auth(credential.as_str())
            .json(&serde_json::json!({ "source": source, "policy_version": policy_version }))
            .send()
            .await
    } else {
        client
            .delete(format!(
                "{base}/sessions/{session_id}/live-view/consents/{source}"
            ))
            .bearer_auth(credential.as_str())
            .send()
            .await
    }
    .map_err(|_| "Could not reach the live-media consent endpoint.".to_owned())?;
    if response.status().is_success() {
        Ok(())
    } else if policy_version.is_some() {
        Err("The host policy does not authorize this live-media source for this session.".into())
    } else {
        Err("The server could not clear live-media consent for this session.".into())
    }
}

pub(crate) async fn release_publisher_lease(
    session_id: Uuid,
    lease_id: Uuid,
) -> Result<(), String> {
    let credential = auth::read_session_credential(session_id)?;
    let base = api_base()?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "Could not initialize the proctoring API client.".to_owned())?;
    let response = client
        .delete(format!(
            "{base}/sessions/{session_id}/live-view/publisher/{lease_id}"
        ))
        .bearer_auth(credential.as_str())
        .send()
        .await
        .map_err(|_| {
            "Could not reach the proctoring API to release the live publisher.".to_owned()
        })?;
    if !response.status().is_success() {
        return Err("The proctoring API did not confirm publisher lease release.".into());
    }
    Ok(())
}

fn validate_grant(grant: &PublisherGrant, session_id: Uuid, lease_id: Uuid) -> Result<(), String> {
    if grant.session_id != session_id
        || grant.lease_id != lease_id
        || grant.role != "publisher"
        || grant.room.is_empty()
        || grant.room.len() > 128
        || grant.expires_at <= unix_time()?
        || grant.token_expires_at <= unix_time()?
        || grant.token_expires_at > grant.expires_at
    {
        return Err(
            "The server returned a publisher grant with invalid bindings or deadlines.".into(),
        );
    }
    let livekit = Url::parse(&grant.livekit_url)
        .map_err(|_| "The server returned an invalid LiveKit URL.".to_owned())?;
    if !matches!(livekit.scheme(), "wss" | "ws")
        || livekit.host_str().is_none()
        || livekit.username() != ""
        || livekit.password().is_some()
        || livekit.query().is_some()
        || livekit.fragment().is_some()
        || grant.token.is_empty()
    {
        return Err("The server returned an unsafe or incomplete LiveKit grant.".into());
    }
    Ok(())
}

fn lease_from_grant(grant: PublisherGrant) -> ActiveLease {
    // No media transport is connected in this release. Do not retain a usable
    // LiveKit JWT after validating the server response.
    let _token = grant.token;
    ActiveLease {
        session_id: grant.session_id,
        lease_id: grant.lease_id,
        expires_at: grant.expires_at,
        token_expires_at: grant.token_expires_at,
        livekit_url: grant.livekit_url,
        room: grant.room,
    }
}

#[command]
pub async fn live_publisher_status(
    state: State<'_, LivePublisherState>,
) -> Result<LivePublisherStatus, String> {
    let mut lease_state = state.0.lock().await;
    match &*lease_state {
        LeaseState::Idle => Ok(idle_status()),
        LeaseState::Active(lease) if unix_time()? >= lease.expires_at => {
            *lease_state = LeaseState::Idle;
            Ok(idle_status())
        }
        LeaseState::Active(lease) => Ok(active_status(lease)),
    }
}

/// Acquire a short-lived publisher lease only if an authorized viewer is
/// already present. Current builds retain no LiveKit token and publish no
/// media; this API remains useful to exercise the admission/release lifecycle.
#[command]
pub async fn live_publisher_start(
    state: State<'_, LivePublisherState>,
    desktop: State<'_, DesktopState>,
    session_id: String,
) -> Result<LivePublisherStatus, String> {
    let session_id =
        Uuid::parse_str(&session_id).map_err(|_| "Session identifier is invalid.".to_owned())?;
    let now = unix_time()?;
    let session = desktop
        .journal
        .lock()
        .map_err(|_| "Local session journal is unavailable.")?
        .local_sessions()
        .map_err(|error| error.to_string())?
        .into_iter()
        .find(|session| session.id == session_id.to_string())
        .ok_or_else(|| "Session is not present in the local journal.".to_owned())?;
    if !matches!(session.status.as_str(), "admitted" | "recording")
        || session.recording_deadline <= now
    {
        return Err(
            "Live publishing requires an admitted session before its recording deadline.".into(),
        );
    }

    let mut lease_state = state.0.lock().await;
    if let LeaseState::Active(existing) = &*lease_state {
        if existing.expires_at > now {
            return Err("A publisher lease is already active in this client.".into());
        }
        *lease_state = LeaseState::Idle;
    }
    let lease_id = Uuid::new_v4();
    let credential = auth::read_session_credential(session_id)?;
    let grant = publisher_request(session_id, lease_id, credential.as_str(), false).await?;
    validate_grant(&grant, session_id, lease_id)?;
    let lease = lease_from_grant(grant);
    let status = active_status(&lease);
    *lease_state = LeaseState::Active(lease);
    Ok(status)
}

/// Refresh the publisher JWT and server lease for a future native transport.
/// Until that transport exists, the new short-lived JWT is zeroized immediately.
#[command]
pub async fn live_publisher_renew(
    state: State<'_, LivePublisherState>,
) -> Result<LivePublisherStatus, String> {
    let mut lease_state = state.0.lock().await;
    let LeaseState::Active(active) = &*lease_state else {
        return Err("No publisher lease is active in this client.".into());
    };
    if unix_time()? >= active.expires_at {
        *lease_state = LeaseState::Idle;
        return Err("Publisher lease has expired.".into());
    }
    let (session_id, lease_id) = (active.session_id, active.lease_id);
    let credential = auth::read_session_credential(session_id)?;
    let grant = publisher_request(session_id, lease_id, credential.as_str(), true).await?;
    validate_grant(&grant, session_id, lease_id)?;
    let lease = lease_from_grant(grant);
    let status = active_status(&lease);
    *lease_state = LeaseState::Active(lease);
    Ok(status)
}

/// Release the publisher lease and remove its LiveKit participant. If the
/// request fails, the state remains available for a retry; server lease expiry
/// is the bounded fallback after a process crash.
#[command]
pub async fn live_publisher_stop(
    state: State<'_, LivePublisherState>,
) -> Result<LivePublisherStatus, String> {
    let mut lease_state = state.0.lock().await;
    let LeaseState::Active(active) = &*lease_state else {
        return Ok(idle_status());
    };
    let (session_id, lease_id) = (active.session_id, active.lease_id);
    let credential = auth::read_session_credential(session_id)?;
    let base = api_base()?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "Could not initialize the proctoring API client.".to_owned())?;
    let response = client
        .delete(format!(
            "{base}/sessions/{session_id}/live-view/publisher/{lease_id}"
        ))
        .bearer_auth(credential.as_str())
        .send()
        .await
        .map_err(|_| "Could not reach the proctoring live-view API; retry release.".to_owned())?;
    if !response.status().is_success() {
        return Err("The proctoring API did not confirm publisher lease release; retry it.".into());
    }
    *lease_state = LeaseState::Idle;
    Ok(idle_status())
}
