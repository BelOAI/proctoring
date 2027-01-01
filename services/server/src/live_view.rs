//! LiveKit token and viewing-lease primitives.
//!
//! HTTP/OIDC handlers must authorize `live:view` for the exact session (or its
//! collection) before calling `acquire_viewer`, and authorize the admitted
//! participant session credential before calling `acquire_publisher`. This
//! module checks the immutable database binding and session state again. The
//! module intentionally does not call BeloAI.

use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use proctoring_contracts::LiveMediaPolicy;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Row};
use std::{sync::Arc, time::Duration};
use thiserror::Error;
use time::{OffsetDateTime, SignedDuration};
use tokio::sync::Semaphore;
use uuid::Uuid;

const MAX_VIEWERS_PER_SESSION: i64 = 50;
const VIEWER_LEASE_TTL_SECS: i64 = 300;
const PUBLISHER_LEASE_TTL_SECS: i64 = 60;
const LIVEKIT_TOKEN_TTL_SECS: i64 = 30;
const LIVEKIT_REQUEST_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Error)]
pub enum LiveViewError {
    #[error("live view is not authorized for this session")]
    Forbidden,
    #[error("session is not currently available for live viewing")]
    SessionUnavailable,
    #[error("live viewer limit reached for this session")]
    ViewerLimitReached,
    #[error("live publisher is already active for this session")]
    PublisherAlreadyActive,
    #[error("a viewer lease is required before live publishing can start")]
    NoActiveViewers,
    #[error("lease ID was already used for a different live-view operation")]
    LeaseIdConflict,
    #[error("live lease has expired or was revoked")]
    LeaseInactive,
    #[error("LiveKit request timed out or failed")]
    LiveKitUnavailable,
    #[error("database operation failed")]
    Database,
    #[error("LiveKit configuration is invalid")]
    InvalidConfiguration,
}

#[derive(Clone)]
pub struct LiveViewService {
    db: PgPool,
    /// Participant-facing WebSocket URL returned in viewer/publisher grants.
    livekit_url: Arc<String>,
    /// HTTP(S) base URL used only for LiveKit's Twirp control API.
    livekit_api_url: Arc<String>,
    api_key: Arc<String>,
    api_secret: Arc<String>,
    http: reqwest::Client,
    livekit_slots: Arc<Semaphore>,
}

/// Authorization context minted by the host-token handler after validating a
/// `live:view` entitlement. The service still checks the collection binding
/// against the authoritative session row and caps the lease at this expiry.
#[derive(Clone, Debug)]
pub struct ViewerAuthorization {
    pub subject: String,
    pub authorized_session_id: Option<Uuid>,
    pub authorized_collection_id: Uuid,
    pub token_expires_at: i64,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveLeaseRole {
    Viewer,
    Publisher,
}

#[derive(Clone, Debug, Serialize)]
pub struct LiveLeaseGrant {
    pub lease_id: Uuid,
    pub session_id: Uuid,
    pub role: LiveLeaseRole,
    pub publish_sources: Vec<String>,
    pub room: String,
    pub participant_identity: String,
    pub livekit_url: String,
    pub token: String,
    /// Unix timestamp in seconds. Both the lease row and its LiveKit token
    /// expire no later than the applicable parent deadline.
    pub expires_at: i64,
    pub token_expires_at: i64,
}

#[derive(Clone, Debug)]
struct SessionBinding {
    subject: String,
    collection_id: Uuid,
    status: String,
    recording_deadline: OffsetDateTime,
    retention_deadline: OffsetDateTime,
}

#[derive(Clone, Debug)]
struct StoredLease {
    lease_id: Uuid,
    session_id: Uuid,
    role: String,
    participant_identity: String,
    expires_at: OffsetDateTime,
    revoked_at: Option<OffsetDateTime>,
}

#[derive(Serialize)]
struct LiveKitClaims {
    iss: String,
    sub: String,
    iat: i64,
    nbf: i64,
    exp: i64,
    video: LiveKitVideoGrant,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LiveKitVideoGrant {
    room_join: bool,
    room: String,
    can_publish: bool,
    can_subscribe: bool,
    can_publish_data: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    can_publish_sources: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    room_admin: Option<bool>,
}

#[derive(Deserialize)]
struct RemoveParticipantResponse {
    #[serde(default)]
    error: Option<String>,
}

impl LiveViewService {
    pub fn new(
        db: PgPool,
        livekit_url: impl Into<String>,
        api_key: impl Into<String>,
        api_secret: impl Into<String>,
    ) -> Result<Self, LiveViewError> {
        let (livekit_url, livekit_api_url) = normalize_livekit_urls(&livekit_url.into())?;
        let api_key = api_key.into();
        let api_secret = api_secret.into();
        if api_key.trim().is_empty() || api_secret.len() < 32 {
            return Err(LiveViewError::InvalidConfiguration);
        }
        let http = reqwest::Client::builder()
            .timeout(LIVEKIT_REQUEST_TIMEOUT)
            .build()
            .map_err(|_| LiveViewError::InvalidConfiguration)?;
        Ok(Self {
            db,
            livekit_url: Arc::new(livekit_url),
            livekit_api_url: Arc::new(livekit_api_url),
            api_key: Arc::new(api_key),
            api_secret: Arc::new(api_secret),
            http,
            livekit_slots: Arc::new(Semaphore::new(16)),
        })
    }

    /// Create or retry a short viewer lease. Authorization must already have
    /// been checked by the host-token route. The returned token only subscribes
    /// in the room for this exact session and expires within 30 seconds.
    pub async fn acquire_viewer(
        &self,
        session_id: Uuid,
        lease_id: Uuid,
        authorization: &ViewerAuthorization,
    ) -> Result<LiveLeaseGrant, LiveViewError> {
        let mut tx = self.db.begin().await.map_err(|_| LiveViewError::Database)?;
        let binding = load_live_session(&mut tx, session_id).await?;
        if authorization.authorized_collection_id != binding.collection_id
            || authorization
                .authorized_session_id
                .is_some_and(|id| id != session_id)
            || authorization.subject.trim().is_empty()
            || authorization.token_expires_at <= OffsetDateTime::now_utc().unix_timestamp()
        {
            return Err(LiveViewError::Forbidden);
        }
        validate_live_session(&binding)?;
        let identity = format!("viewer-{}", lease_id.simple());
        let stored = find_or_create_lease(
            &mut tx,
            session_id,
            lease_id,
            "viewer",
            &identity,
            authorization.token_expires_at,
            VIEWER_LEASE_TTL_SECS,
            binding.recording_deadline,
        )
        .await?;
        if stored.revoked_at.is_some() || stored.expires_at <= OffsetDateTime::now_utc() {
            return Err(LiveViewError::LeaseInactive);
        }
        let active_viewers: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM live_view_leases WHERE session_id=$1 AND role='viewer' AND revoked_at IS NULL AND expires_at>now()",
        )
        .bind(session_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| LiveViewError::Database)?;
        if active_viewers > MAX_VIEWERS_PER_SESSION {
            return Err(LiveViewError::ViewerLimitReached);
        }
        tx.commit().await.map_err(|_| LiveViewError::Database)?;
        self.issue_grant(
            stored,
            LiveLeaseRole::Viewer,
            false,
            authorization.token_expires_at,
        )
        .await
    }

    /// Refresh an active viewer lease using a freshly authorized host token.
    /// The lease can grow only to the new token expiry and recording deadline.
    pub async fn renew_viewer(
        &self,
        session_id: Uuid,
        lease_id: Uuid,
        authorization: &ViewerAuthorization,
    ) -> Result<LiveLeaseGrant, LiveViewError> {
        let mut tx = self.db.begin().await.map_err(|_| LiveViewError::Database)?;
        let binding = load_live_session(&mut tx, session_id).await?;
        if authorization.authorized_collection_id != binding.collection_id
            || authorization
                .authorized_session_id
                .is_some_and(|id| id != session_id)
            || authorization.subject.trim().is_empty()
            || authorization.token_expires_at <= OffsetDateTime::now_utc().unix_timestamp()
        {
            return Err(LiveViewError::Forbidden);
        }
        validate_live_session(&binding)?;
        let lease = get_lease(&mut tx, lease_id)
            .await?
            .ok_or(LiveViewError::LeaseInactive)?;
        if lease.session_id != session_id
            || lease.role != "viewer"
            || lease.participant_identity != format!("viewer-{}", lease_id.simple())
            || lease.revoked_at.is_some()
            || lease.expires_at <= OffsetDateTime::now_utc()
        {
            return Err(LiveViewError::LeaseInactive);
        }
        let requested = bounded_expiry(
            authorization.token_expires_at,
            VIEWER_LEASE_TTL_SECS,
            binding.recording_deadline,
        )?;
        let lease = extend_lease(&mut tx, lease, requested).await?;
        tx.commit().await.map_err(|_| LiveViewError::Database)?;
        self.issue_grant(
            lease,
            LiveLeaseRole::Viewer,
            false,
            authorization.token_expires_at,
        )
        .await
    }

    /// Create or renew a publisher lease only while a reviewer lease is active.
    /// The participant subject must match the immutable admitted session owner.
    /// The resulting publisher token is short-lived and cannot subscribe.
    pub async fn publisher_requested(&self, session_id: Uuid) -> Result<bool, LiveViewError> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM live_view_leases v JOIN sessions s ON s.id=v.session_id \
             WHERE s.id=$1 AND s.status IN ('recording','uploading') AND s.recording_deadline>now() \
             AND s.retention_deadline>now() AND v.role='viewer' AND v.revoked_at IS NULL AND v.expires_at>now())",
        )
        .bind(session_id)
        .fetch_one(&self.db)
        .await
        .map_err(|_| LiveViewError::Database)
    }

    pub async fn acquire_publisher(
        &self,
        session_id: Uuid,
        lease_id: Uuid,
        participant_subject: &str,
    ) -> Result<LiveLeaseGrant, LiveViewError> {
        let mut tx = self.db.begin().await.map_err(|_| LiveViewError::Database)?;
        let binding = load_live_session(&mut tx, session_id).await?;
        if participant_subject != binding.subject {
            return Err(LiveViewError::Forbidden);
        }
        validate_live_session(&binding)?;
        let (active_viewers, latest_viewer_expiry): (i64, Option<OffsetDateTime>) = sqlx::query_as(
            "SELECT count(*),max(expires_at) FROM live_view_leases WHERE session_id=$1 AND role='viewer' AND revoked_at IS NULL AND expires_at>now()",
        )
        .bind(session_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| LiveViewError::Database)?;
        if active_viewers == 0 {
            return Err(LiveViewError::NoActiveViewers);
        }
        let viewer_deadline = latest_viewer_expiry.ok_or(LiveViewError::NoActiveViewers)?;
        let identity = format!("publisher-{}", session_id.simple());
        let existing = get_lease(&mut tx, lease_id).await?;
        if let Some(row) = &existing {
            if row.session_id != session_id
                || row.role != "publisher"
                || row.participant_identity != identity
            {
                return Err(LiveViewError::LeaseIdConflict);
            }
        } else {
            let active_publisher: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM live_view_leases WHERE session_id=$1 AND role='publisher' AND revoked_at IS NULL AND expires_at>now())",
            )
            .bind(session_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|_| LiveViewError::Database)?;
            if active_publisher {
                return Err(LiveViewError::PublisherAlreadyActive);
            }
        }
        let stored = if let Some(row) = existing {
            row
        } else {
            let expiry = bounded_expiry(
                viewer_deadline.unix_timestamp(),
                PUBLISHER_LEASE_TTL_SECS,
                binding.recording_deadline,
            )?;
            insert_lease_at(
                &mut tx,
                session_id,
                lease_id,
                "publisher",
                &identity,
                expiry,
            )
            .await?
        };
        if stored.revoked_at.is_some() || stored.expires_at <= OffsetDateTime::now_utc() {
            return Err(LiveViewError::LeaseInactive);
        }
        tx.commit().await.map_err(|_| LiveViewError::Database)?;
        self.issue_grant(
            stored,
            LiveLeaseRole::Publisher,
            false,
            viewer_deadline
                .unix_timestamp()
                .min(binding.recording_deadline.unix_timestamp()),
        )
        .await
    }

    /// Refresh an active publisher lease. It cannot be extended beyond the
    /// latest active viewer lease, recording deadline, or the 60-second lease
    /// window. It refuses to mint any token if all viewers have left.
    pub async fn renew_publisher(
        &self,
        session_id: Uuid,
        lease_id: Uuid,
        participant_subject: &str,
    ) -> Result<LiveLeaseGrant, LiveViewError> {
        let mut tx = self.db.begin().await.map_err(|_| LiveViewError::Database)?;
        let binding = load_live_session(&mut tx, session_id).await?;
        if participant_subject != binding.subject {
            return Err(LiveViewError::Forbidden);
        }
        validate_live_session(&binding)?;
        let lease = get_lease(&mut tx, lease_id)
            .await?
            .ok_or(LiveViewError::LeaseInactive)?;
        if lease.session_id != session_id
            || lease.role != "publisher"
            || lease.participant_identity != format!("publisher-{}", session_id.simple())
            || lease.revoked_at.is_some()
            || lease.expires_at <= OffsetDateTime::now_utc()
        {
            return Err(LiveViewError::LeaseInactive);
        }
        let latest_viewer_expiry: Option<OffsetDateTime> = sqlx::query_scalar(
            "SELECT max(expires_at) FROM live_view_leases WHERE session_id=$1 AND role='viewer' AND revoked_at IS NULL AND expires_at>now()",
        )
        .bind(session_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| LiveViewError::Database)?;
        let viewer_deadline = latest_viewer_expiry.ok_or(LiveViewError::NoActiveViewers)?;
        let requested = bounded_expiry(
            viewer_deadline.unix_timestamp(),
            PUBLISHER_LEASE_TTL_SECS,
            binding.recording_deadline,
        )?;
        let lease = extend_lease(&mut tx, lease, requested).await?;
        tx.commit().await.map_err(|_| LiveViewError::Database)?;
        self.issue_grant(
            lease,
            LiveLeaseRole::Publisher,
            false,
            viewer_deadline
                .unix_timestamp()
                .min(binding.recording_deadline.unix_timestamp()),
        )
        .await
    }

    /// Release a lease idempotently. When the last viewer leaves, the publisher
    /// is immediately removed from LiveKit. A periodic caller must also invoke
    /// `terminate_inactive_publishers` so natural lease expiry stops publishing.
    pub async fn release_lease(&self, lease_id: Uuid) -> Result<(), LiveViewError> {
        let row = sqlx::query_as::<_, (Uuid, String, String)>(
            "UPDATE live_view_leases SET revoked_at=COALESCE(revoked_at,now()) WHERE lease_id=$1 RETURNING session_id,role,participant_identity",
        )
        .bind(lease_id)
        .fetch_optional(&self.db)
        .await
        .map_err(|_| LiveViewError::Database)?;
        let Some((session_id, role, identity)) = row else {
            return Ok(());
        };
        self.remove_participant(session_id, &identity).await?;
        sqlx::query(
            "UPDATE live_view_leases SET removed_at=COALESCE(removed_at,now()),removal_claimed_until=NULL,removal_retry_at=NULL WHERE lease_id=$1",
        )
        .bind(lease_id)
        .execute(&self.db)
        .await
        .map_err(|_| LiveViewError::Database)?;
        if role == "viewer" {
            self.terminate_inactive_publisher(session_id).await?;
        }
        Ok(())
    }

    /// Remove the current publisher when a participant withdraws media
    /// consent. A fresh publisher lease can then receive only the sources
    /// still allowed by the session policy and active consent rows.
    pub async fn revoke_publisher(&self, session_id: Uuid) -> Result<(), LiveViewError> {
        let lease_id: Option<Uuid> = sqlx::query_scalar(
            "SELECT lease_id FROM live_view_leases WHERE session_id=$1 AND role='publisher' AND revoked_at IS NULL ORDER BY created_at LIMIT 1",
        )
        .bind(session_id)
        .fetch_optional(&self.db)
        .await
        .map_err(|_| LiveViewError::Database)?;
        if let Some(lease_id) = lease_id {
            self.release_lease(lease_id).await?;
        }
        Ok(())
    }

    /// Mark all leases revoked and remove their LiveKit participants. Call this
    /// from the session-revocation route after committing the session status.
    pub async fn revoke_session(&self, session_id: Uuid) -> Result<(), LiveViewError> {
        let rows = sqlx::query_as::<_, (Uuid, String)>(
            "UPDATE live_view_leases SET revoked_at=COALESCE(revoked_at,now()) WHERE session_id=$1 AND removed_at IS NULL RETURNING lease_id,participant_identity",
        )
        .bind(session_id)
        .fetch_all(&self.db)
        .await
        .map_err(|_| LiveViewError::Database)?;
        for (lease_id, identity) in rows {
            self.remove_participant(session_id, &identity).await?;
            sqlx::query("UPDATE live_view_leases SET removed_at=COALESCE(removed_at,now()),removal_claimed_until=NULL,removal_retry_at=NULL WHERE lease_id=$1")
                .bind(lease_id)
                .execute(&self.db)
                .await
                .map_err(|_| LiveViewError::Database)?;
        }
        Ok(())
    }

    /// Reconcile expired/revoked participants and publishers whose last viewer
    /// lease expired or was released. Run this from a bounded background
    /// interval; database state is durable and removals are idempotent.
    pub async fn terminate_inactive_publishers(&self, limit: i64) -> Result<u64, LiveViewError> {
        let limit = limit.clamp(1, 100);
        let rows = sqlx::query_as::<_, (Uuid, Uuid, String)>(
            "WITH due AS (SELECT l.lease_id FROM live_view_leases l JOIN sessions s ON s.id=l.session_id WHERE l.removed_at IS NULL AND (l.removal_retry_at IS NULL OR l.removal_retry_at<=now()) AND (l.removal_claimed_until IS NULL OR l.removal_claimed_until<=now()) AND (l.revoked_at IS NOT NULL OR l.expires_at<=now() OR s.status NOT IN ('recording','uploading') OR s.recording_deadline<=now() OR (l.role='publisher' AND NOT EXISTS(SELECT 1 FROM live_view_leases v WHERE v.session_id=l.session_id AND v.role='viewer' AND v.revoked_at IS NULL AND v.expires_at>now()))) ORDER BY l.removal_retry_at NULLS FIRST,l.expires_at,l.lease_id LIMIT $1 FOR UPDATE OF l SKIP LOCKED) UPDATE live_view_leases l SET removal_claimed_until=now()+interval '30 seconds',removal_attempts=l.removal_attempts+1 FROM due WHERE l.lease_id=due.lease_id RETURNING l.lease_id,l.session_id,l.participant_identity",
        )
        .bind(limit)
        .fetch_all(&self.db)
        .await
        .map_err(|_| LiveViewError::Database)?;
        let mut removed = 0u64;
        let mut failure = false;
        for (lease_id, session_id, identity) in rows {
            match self.remove_participant(session_id, &identity).await {
                Ok(()) => {
                    sqlx::query("UPDATE live_view_leases SET revoked_at=COALESCE(revoked_at,now()),removed_at=COALESCE(removed_at,now()),removal_claimed_until=NULL,removal_retry_at=NULL WHERE lease_id=$1")
                        .bind(lease_id)
                        .execute(&self.db)
                        .await
                        .map_err(|_| LiveViewError::Database)?;
                    removed += 1;
                }
                Err(_) => {
                    // Exponential retry delay (5s to 640s) prevents an
                    // unavailable LiveKit cluster from pinning the front of
                    // the queue while allowing other rows and nodes to work.
                    sqlx::query("UPDATE live_view_leases SET removal_claimed_until=NULL,removal_retry_at=now()+interval '1 second' * LEAST(640,5 * (1 << LEAST(removal_attempts-1,7))) WHERE lease_id=$1")
                        .bind(lease_id)
                        .execute(&self.db)
                        .await
                        .map_err(|_| LiveViewError::Database)?;
                    failure = true;
                }
            }
        }
        if failure {
            return Err(LiveViewError::LiveKitUnavailable);
        }
        Ok(removed)
    }

    async fn issue_grant(
        &self,
        lease: StoredLease,
        role: LiveLeaseRole,
        room_admin: bool,
        parent_expiry: i64,
    ) -> Result<LiveLeaseGrant, LiveViewError> {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let token_expires_at = (now + LIVEKIT_TOKEN_TTL_SECS)
            .min(lease.expires_at.unix_timestamp())
            .min(parent_expiry);
        if token_expires_at <= now {
            return Err(LiveViewError::LeaseInactive);
        }
        let room = room_name(lease.session_id);
        let (can_publish, can_subscribe, can_publish_sources) = match role {
            LiveLeaseRole::Viewer => (false, true, None),
            LiveLeaseRole::Publisher => (
                true,
                false,
                Some(self.authorized_publish_sources(lease.session_id).await?),
            ),
        };
        let claims = LiveKitClaims {
            iss: self.api_key.to_string(),
            sub: lease.participant_identity.clone(),
            iat: now,
            nbf: now,
            exp: token_expires_at,
            video: LiveKitVideoGrant {
                room_join: true,
                room: room.clone(),
                can_publish,
                can_subscribe,
                can_publish_data: false,
                can_publish_sources: can_publish_sources.clone(),
                room_admin: room_admin.then_some(true),
            },
        };
        let token = encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(self.api_secret.as_bytes()),
        )
        .map_err(|_| LiveViewError::InvalidConfiguration)?;
        Ok(LiveLeaseGrant {
            lease_id: lease.lease_id,
            session_id: lease.session_id,
            role,
            publish_sources: can_publish_sources.unwrap_or_default(),
            room,
            participant_identity: lease.participant_identity,
            livekit_url: self.livekit_url.to_string(),
            token,
            expires_at: lease.expires_at.unix_timestamp(),
            token_expires_at,
        })
    }

    async fn authorized_publish_sources(
        &self,
        session_id: Uuid,
    ) -> Result<Vec<String>, LiveViewError> {
        let policy_json: serde_json::Value =
            sqlx::query_scalar("SELECT live_media_policy FROM sessions WHERE id=$1")
                .bind(session_id)
                .fetch_optional(&self.db)
                .await
                .map_err(|_| LiveViewError::Database)?
                .ok_or(LiveViewError::SessionUnavailable)?;
        let policy: LiveMediaPolicy =
            serde_json::from_value(policy_json).map_err(|_| LiveViewError::Database)?;
        let consented: Vec<String> = sqlx::query_scalar(
            "SELECT source FROM live_media_consents WHERE session_id=$1 AND policy_version=$2 AND revoked_at IS NULL",
        )
        .bind(session_id)
        .bind(policy.version as i32)
        .fetch_all(&self.db)
        .await
        .map_err(|_| LiveViewError::Database)?;
        Ok(allowed_live_publish_sources(&policy, &consented))
    }

    async fn terminate_inactive_publisher(&self, session_id: Uuid) -> Result<u64, LiveViewError> {
        let publisher = sqlx::query_as::<_, (Uuid, String)>(
            "SELECT p.lease_id,p.participant_identity FROM live_view_leases p JOIN sessions s ON s.id=p.session_id WHERE p.session_id=$1 AND p.role='publisher' AND p.revoked_at IS NULL AND (p.expires_at<=now() OR s.status NOT IN ('recording','uploading') OR s.recording_deadline<=now() OR NOT EXISTS(SELECT 1 FROM live_view_leases v WHERE v.session_id=p.session_id AND v.role='viewer' AND v.revoked_at IS NULL AND v.expires_at>now())) ORDER BY p.created_at LIMIT 1",
        )
        .bind(session_id)
        .fetch_optional(&self.db)
        .await
        .map_err(|_| LiveViewError::Database)?;
        let Some((lease_id, identity)) = publisher else {
            return Ok(0);
        };
        self.remove_participant(session_id, &identity).await?;
        sqlx::query("UPDATE live_view_leases SET revoked_at=COALESCE(revoked_at,now()),removed_at=COALESCE(removed_at,now()),removal_claimed_until=NULL,removal_retry_at=NULL WHERE lease_id=$1")
            .bind(lease_id)
            .execute(&self.db)
            .await
            .map_err(|_| LiveViewError::Database)?;
        Ok(1)
    }

    async fn remove_participant(
        &self,
        session_id: Uuid,
        identity: &str,
    ) -> Result<(), LiveViewError> {
        let _slot = tokio::time::timeout(
            Duration::from_secs(2),
            self.livekit_slots.clone().acquire_owned(),
        )
        .await
        .map_err(|_| LiveViewError::LiveKitUnavailable)?
        .map_err(|_| LiveViewError::LiveKitUnavailable)?;
        let room = room_name(session_id);
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let claims = LiveKitClaims {
            iss: self.api_key.to_string(),
            sub: format!("proctoring-admin-{session_id}"),
            iat: now,
            nbf: now,
            exp: now + 15,
            video: LiveKitVideoGrant {
                room_join: false,
                room: room.clone(),
                can_publish: false,
                can_subscribe: false,
                can_publish_data: false,
                can_publish_sources: None,
                room_admin: Some(true),
            },
        };
        let token = encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(self.api_secret.as_bytes()),
        )
        .map_err(|_| LiveViewError::InvalidConfiguration)?;
        let response = self
            .http
            .post(format!(
                "{}/twirp/livekit.RoomService/RemoveParticipant",
                self.livekit_api_url
            ))
            .bearer_auth(token)
            .json(&serde_json::json!({ "room": room, "identity": identity }))
            .send()
            .await
            .map_err(|_| LiveViewError::LiveKitUnavailable)?;
        if response.status().is_success() || response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(());
        }
        // LiveKit's Twirp 404 may indicate a missing room or participant. Those
        // are already disconnected, so they are safe idempotent outcomes.
        let status = response.status();
        let body = response
            .json::<RemoveParticipantResponse>()
            .await
            .ok()
            .and_then(|body| body.error);
        if status == reqwest::StatusCode::BAD_REQUEST
            && body.as_deref().is_some_and(|error| {
                error.to_ascii_lowercase().contains("participant")
                    && error.to_ascii_lowercase().contains("not found")
            })
        {
            return Ok(());
        }
        Err(LiveViewError::LiveKitUnavailable)
    }
}

async fn load_live_session(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    session_id: Uuid,
) -> Result<SessionBinding, LiveViewError> {
    let row = sqlx::query(
        "SELECT subject,collection_id,status,recording_deadline,retention_deadline FROM sessions WHERE id=$1 FOR UPDATE",
    )
    .bind(session_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|_| LiveViewError::Database)?
    .ok_or(LiveViewError::SessionUnavailable)?;
    Ok(SessionBinding {
        subject: row
            .try_get("subject")
            .map_err(|_| LiveViewError::Database)?,
        collection_id: row
            .try_get("collection_id")
            .map_err(|_| LiveViewError::Database)?,
        status: row.try_get("status").map_err(|_| LiveViewError::Database)?,
        recording_deadline: row
            .try_get("recording_deadline")
            .map_err(|_| LiveViewError::Database)?,
        retention_deadline: row
            .try_get("retention_deadline")
            .map_err(|_| LiveViewError::Database)?,
    })
}

fn allowed_live_publish_sources(policy: &LiveMediaPolicy, consented: &[String]) -> Vec<String> {
    policy
        .allowed_sources
        .iter()
        .filter_map(|source| {
            let entitlement_name = serde_json::to_value(source).ok()?.as_str()?.to_owned();
            (*source == proctoring_contracts::LiveMediaSource::ScreenShare
                || consented
                    .iter()
                    .any(|consented| consented == &entitlement_name))
            .then(|| source.livekit_name().to_owned())
        })
        .collect()
}

fn validate_live_session(binding: &SessionBinding) -> Result<(), LiveViewError> {
    let now = OffsetDateTime::now_utc();
    if !matches!(binding.status.as_str(), "recording" | "uploading")
        || binding.recording_deadline <= now
        || binding.retention_deadline <= now
    {
        return Err(LiveViewError::SessionUnavailable);
    }
    Ok(())
}

async fn find_or_create_lease(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    session_id: Uuid,
    lease_id: Uuid,
    role: &str,
    identity: &str,
    parent_expiry: i64,
    ttl_secs: i64,
    recording_deadline: OffsetDateTime,
) -> Result<StoredLease, LiveViewError> {
    if let Some(row) = get_lease(tx, lease_id).await? {
        if row.session_id != session_id || row.role != role || row.participant_identity != identity
        {
            return Err(LiveViewError::LeaseIdConflict);
        }
        return Ok(row);
    }
    let expires_at = bounded_expiry(parent_expiry, ttl_secs, recording_deadline)?;
    insert_lease_at(tx, session_id, lease_id, role, identity, expires_at).await
}

async fn insert_lease_at(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    session_id: Uuid,
    lease_id: Uuid,
    role: &str,
    identity: &str,
    expires_at: OffsetDateTime,
) -> Result<StoredLease, LiveViewError> {
    let row = sqlx::query(
        "INSERT INTO live_view_leases(lease_id,session_id,role,participant_identity,issued_at,expires_at) VALUES($1,$2,$3,$4,now(),$5) RETURNING lease_id,session_id,role,participant_identity,expires_at,revoked_at",
    )
    .bind(lease_id)
    .bind(session_id)
    .bind(role)
    .bind(identity)
    .bind(expires_at)
    .fetch_one(&mut **tx)
    .await
    .map_err(|_| LiveViewError::Database)?;
    stored_lease_from_row(&row)
}

async fn extend_lease(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    lease: StoredLease,
    requested_expiry: OffsetDateTime,
) -> Result<StoredLease, LiveViewError> {
    if lease.revoked_at.is_some() || lease.expires_at <= OffsetDateTime::now_utc() {
        return Err(LiveViewError::LeaseInactive);
    }
    // The refreshed parent authorization is authoritative; never leave an
    // older lease deadline behind it when the host token has a shorter life.
    let expires_at = requested_expiry;
    let row = sqlx::query(
        "UPDATE live_view_leases SET expires_at=$2 WHERE lease_id=$1 RETURNING lease_id,session_id,role,participant_identity,expires_at,revoked_at",
    )
    .bind(lease.lease_id)
    .bind(expires_at)
    .fetch_one(&mut **tx)
    .await
    .map_err(|_| LiveViewError::Database)?;
    stored_lease_from_row(&row)
}

async fn get_lease(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    lease_id: Uuid,
) -> Result<Option<StoredLease>, LiveViewError> {
    let row = sqlx::query(
        "SELECT lease_id,session_id,role,participant_identity,expires_at,revoked_at FROM live_view_leases WHERE lease_id=$1 FOR UPDATE",
    )
    .bind(lease_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|_| LiveViewError::Database)?;
    row.as_ref().map(stored_lease_from_row).transpose()
}

fn stored_lease_from_row(row: &sqlx::postgres::PgRow) -> Result<StoredLease, LiveViewError> {
    Ok(StoredLease {
        lease_id: row
            .try_get("lease_id")
            .map_err(|_| LiveViewError::Database)?,
        session_id: row
            .try_get("session_id")
            .map_err(|_| LiveViewError::Database)?,
        role: row.try_get("role").map_err(|_| LiveViewError::Database)?,
        participant_identity: row
            .try_get("participant_identity")
            .map_err(|_| LiveViewError::Database)?,
        expires_at: row
            .try_get("expires_at")
            .map_err(|_| LiveViewError::Database)?,
        revoked_at: row
            .try_get("revoked_at")
            .map_err(|_| LiveViewError::Database)?,
    })
}

fn bounded_expiry(
    parent_expiry: i64,
    ttl_secs: i64,
    session_deadline: OffsetDateTime,
) -> Result<OffsetDateTime, LiveViewError> {
    let now = OffsetDateTime::now_utc();
    let expiry = (now + SignedDuration::seconds(ttl_secs))
        .min(
            OffsetDateTime::from_unix_timestamp(parent_expiry)
                .map_err(|_| LiveViewError::Forbidden)?,
        )
        .min(session_deadline);
    if expiry <= now {
        return Err(LiveViewError::SessionUnavailable);
    }
    Ok(expiry)
}

fn room_name(session_id: Uuid) -> String {
    format!("proctoring-{}", session_id.simple())
}

fn normalize_livekit_urls(value: &str) -> Result<(String, String), LiveViewError> {
    let trimmed = value.trim().trim_end_matches('/');
    let (participant_scheme, api_scheme, rest) = if let Some(rest) = trimmed.strip_prefix("wss://")
    {
        ("wss://", "https://", rest)
    } else if let Some(rest) = trimmed.strip_prefix("ws://") {
        ("ws://", "http://", rest)
    } else if let Some(rest) = trimmed.strip_prefix("https://") {
        ("wss://", "https://", rest)
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        ("ws://", "http://", rest)
    } else {
        return Err(LiveViewError::InvalidConfiguration);
    };
    if rest.is_empty()
        || rest
            .chars()
            .any(|character| matches!(character, '?' | '#' | '@'))
    {
        return Err(LiveViewError::InvalidConfiguration);
    }
    let participant_url = format!("{participant_scheme}{rest}");
    let api_url = format!("{api_scheme}{rest}");
    let participant =
        url::Url::parse(&participant_url).map_err(|_| LiveViewError::InvalidConfiguration)?;
    let api = url::Url::parse(&api_url).map_err(|_| LiveViewError::InvalidConfiguration)?;
    if participant.host_str().is_none() || api.host_str().is_none() {
        return Err(LiveViewError::InvalidConfiguration);
    }
    Ok((
        participant.as_str().trim_end_matches('/').to_owned(),
        api.as_str().trim_end_matches('/').to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{DecodingKey, Validation, decode};

    #[test]
    fn publisher_source_grant_requires_policy_and_active_consent() {
        let default_policy = LiveMediaPolicy::default();
        assert_eq!(
            allowed_live_publish_sources(&default_policy, &[]),
            vec!["screen_share"]
        );

        let expanded = LiveMediaPolicy {
            required: false,
            version: 2,
            allowed_sources: vec![
                proctoring_contracts::LiveMediaSource::ScreenShare,
                proctoring_contracts::LiveMediaSource::Microphone,
                proctoring_contracts::LiveMediaSource::Camera,
                proctoring_contracts::LiveMediaSource::SystemAudio,
            ],
        };
        assert_eq!(
            allowed_live_publish_sources(&expanded, &[]),
            vec!["screen_share"]
        );
        assert_eq!(
            allowed_live_publish_sources(&expanded, &["microphone".into()]),
            vec!["screen_share", "microphone"]
        );
        assert_eq!(
            allowed_live_publish_sources(&expanded, &["microphone".into(), "camera".into()]),
            vec!["screen_share", "microphone", "camera"]
        );
        assert_eq!(
            allowed_live_publish_sources(
                &expanded,
                &["microphone".into(), "camera".into(), "system_audio".into()]
            ),
            vec!["screen_share", "microphone", "camera", "screen_share_audio"]
        );
    }

    #[test]
    fn viewer_and_publisher_tokens_have_separate_narrow_grants() {
        let secret = "a-secret-long-enough-for-hmac-signing-in-tests";
        let key = EncodingKey::from_secret(secret.as_bytes());
        let mut validation = Validation::new(Algorithm::HS256);
        validation.validate_exp = false;
        let viewer = LiveKitClaims {
            iss: "key".into(),
            sub: "viewer-1".into(),
            iat: 1_000,
            nbf: 1_000,
            exp: 1_030,
            video: LiveKitVideoGrant {
                room_join: true,
                room: "proctoring-session".into(),
                can_publish: false,
                can_subscribe: true,
                can_publish_data: false,
                can_publish_sources: None,
                room_admin: None,
            },
        };
        let publisher = LiveKitClaims {
            iss: "key".into(),
            sub: "publisher-1".into(),
            iat: 1_000,
            nbf: 1_000,
            exp: 1_030,
            video: LiveKitVideoGrant {
                room_join: true,
                room: "proctoring-session".into(),
                can_publish: true,
                can_subscribe: false,
                can_publish_data: false,
                can_publish_sources: Some(vec!["screen_share".to_owned()]),
                room_admin: None,
            },
        };
        let viewer_token = encode(&Header::new(Algorithm::HS256), &viewer, &key).unwrap();
        let publisher_token = encode(&Header::new(Algorithm::HS256), &publisher, &key).unwrap();
        let viewer_claims = decode::<serde_json::Value>(
            &viewer_token,
            &DecodingKey::from_secret(secret.as_bytes()),
            &validation,
        )
        .unwrap()
        .claims;
        let publisher_claims = decode::<serde_json::Value>(
            &publisher_token,
            &DecodingKey::from_secret(secret.as_bytes()),
            &validation,
        )
        .unwrap()
        .claims;
        assert_eq!(viewer_claims["video"]["canPublish"], false);
        assert_eq!(viewer_claims["video"]["canSubscribe"], true);
        assert_eq!(publisher_claims["video"]["canPublish"], true);
        assert_eq!(publisher_claims["video"]["canSubscribe"], false);
        assert_eq!(publisher_claims["video"]["canPublishData"], false);
        assert_eq!(
            publisher_claims["video"]["canPublishSources"],
            serde_json::json!(["screen_share"])
        );
        assert_eq!(viewer_claims["video"].get("canPublishSources"), None);
    }

    #[test]
    fn lease_expiry_is_capped_by_parent_and_recording_deadline() {
        let now = OffsetDateTime::now_utc();
        let deadline = now + SignedDuration::seconds(90);
        let requested_parent = (now + SignedDuration::seconds(600)).unix_timestamp();
        let expiry = bounded_expiry(requested_parent, VIEWER_LEASE_TTL_SECS, deadline).unwrap();
        assert!(expiry <= deadline);
        assert!(expiry <= OffsetDateTime::from_unix_timestamp(requested_parent).unwrap());
        assert!(expiry > now);
    }

    #[test]
    fn livekit_urls_keep_websocket_for_participants_and_http_for_control() {
        assert_eq!(
            normalize_livekit_urls("wss://meet.example/").unwrap(),
            ("wss://meet.example".into(), "https://meet.example".into())
        );
        assert_eq!(
            normalize_livekit_urls("ws://localhost:7880").unwrap(),
            ("ws://localhost:7880".into(), "http://localhost:7880".into())
        );
        assert_eq!(
            normalize_livekit_urls("https://meet.example/path").unwrap(),
            (
                "wss://meet.example/path".into(),
                "https://meet.example/path".into()
            )
        );
        assert!(normalize_livekit_urls("ftp://meet.example").is_err());
    }

    #[test]
    fn room_names_are_scoped_to_full_session_uuid() {
        let id = Uuid::parse_str("7d2d02cf-7f3f-421d-a093-220b39ae39a3").unwrap();
        assert_eq!(room_name(id), "proctoring-7d2d02cf7f3f421da093220b39ae39a3");
    }
}
