use aws_credential_types::Credentials;
use aws_sdk_s3::{Client as S3Client, config::Region, presigning::PresigningConfig};
use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Extension, Query, Request, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{
        HeaderMap, StatusCode,
        header::{AUTHORIZATION, CACHE_CONTROL},
    },
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use futures_util::{SinkExt, StreamExt};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use proctoring_analysis_runtime::activity::{ProcessRiskPolicy, ProcessRule};
use proctoring_contracts::{
    API_VERSION, AdmissionRequest, AdmissionResponse, AuditEvent, AuditPage, ChangeEvent,
    ChangePage, CoveragePage, CoverageRange, CoverageState, EventAck, EventBatch,
    EvidenceCompletionRequest, EvidenceIntegrityVerification, EvidenceReceipt,
    EvidenceRegistration, EvidenceState, EvidenceUpload, LiveMediaConsentReceipt,
    LiveMediaConsentRequest, LiveMediaPolicy, LiveMediaSource, MAX_PROCESS_RISK_POLICY_JSON_BYTES,
    PlaybackItem, PlaybackPage, ProcessRiskPolicySpec, RetentionStatus, ReviewAnnotation,
    ReviewAnnotationCreate, ReviewAnnotationPage, RevokeRequest, SessionCapabilities,
    SessionManifestReceipt, SessionManifestRequest, SessionSnapshot, SessionStatus,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, postgres::PgPoolOptions};
use std::{collections::BTreeMap, env, sync::Arc, time::Duration};
use time::OffsetDateTime;
use tokio::sync::{Mutex, OwnedSemaphorePermit, RwLock, Semaphore};
use uuid::Uuid;

mod analysis;
mod analysis_jobs;
mod live_view;
mod media_validation;
mod metrics;
mod multipart;
mod recovery;
mod review;

use analysis::{
    AnalysisAuthError, AnalysisAuthFuture, AnalysisAuthorizer, AnalysisGrant, AnalysisPrincipal,
    AnalysisState,
};
use live_view::{LiveLeaseGrant, LiveViewError, LiveViewService, ViewerAuthorization};

#[derive(Clone)]
struct AppState {
    db: PgPool,
    oidc: Arc<OidcVerifier>,
    machine_oidc: Option<Arc<OidcVerifier>>,
    credential_key: Arc<Vec<u8>>,
    analysis_worker_secret: Arc<Vec<u8>>,
    storage: Arc<ObjectStorage>,
    storage_slots: Arc<Semaphore>,
    upload_relay: multipart::UploadRelaySettings,
    live_view: LiveViewService,
    change_ws_slots: Arc<Semaphore>,
}
#[derive(Clone)]
struct ObjectStorage {
    client: S3Client,
    bucket: String,
}
#[derive(Debug, Serialize)]
struct ApiError {
    code: &'static str,
    message: &'static str,
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = match self.code {
            "unauthorized" => StatusCode::UNAUTHORIZED,
            "forbidden" => StatusCode::FORBIDDEN,
            "conflict" => StatusCode::CONFLICT,
            "client_update_required" => StatusCode::UPGRADE_REQUIRED,
            "too_many_requests" => StatusCode::TOO_MANY_REQUESTS,
            "invalid_request" | "review_window_too_dense" => StatusCode::BAD_REQUEST,
            "not_found" => StatusCode::NOT_FOUND,
            "integrity_error" => StatusCode::UNPROCESSABLE_ENTITY,
            _ => StatusCode::SERVICE_UNAVAILABLE,
        };
        let mut response = (status, Json(self)).into_response();
        if matches!(
            status,
            StatusCode::SERVICE_UNAVAILABLE | StatusCode::TOO_MANY_REQUESTS
        ) {
            response
                .headers_mut()
                .insert("retry-after", axum::http::HeaderValue::from_static("1"));
        }
        response
    }
}
#[derive(Serialize)]
struct Health {
    status: &'static str,
    api_version: u32,
}
async fn health() -> Json<Health> {
    Json(Health {
        status: "ok",
        api_version: API_VERSION,
    })
}

async fn runtime_database_pool(url: &str, max_connections: u32) -> Result<PgPool, sqlx::Error> {
    let warm = max_connections.min(20);
    let pool = PgPoolOptions::new()
        .max_connections(max_connections)
        // Finish connection setup before accepting the first admission burst.
        // Keep the existing ceiling, including deployments configured below 20.
        .min_connections(warm)
        .acquire_timeout(Duration::from_secs(2))
        .connect_lazy(url)?;
    // Hold each lease until the whole batch connects. Sequential SQLx startup
    // shares a single acquire deadline across all of the handshakes.
    let acquire = || async {
        for _ in 0..2 {
            match pool.acquire().await {
                Err(sqlx::Error::PoolTimedOut) => continue,
                result => return result,
            }
        }
        pool.acquire().await
    };
    let mut leases = Vec::with_capacity(warm as usize);
    while leases.len() < warm as usize {
        let count = (warm as usize - leases.len()).min(4);
        leases.extend(futures_util::future::try_join_all((0..count).map(|_| acquire())).await?);
    }
    drop(leases);
    Ok(pool)
}

async fn migrate_database(database_url: &str) -> Result<(), sqlx::Error> {
    let db = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(5))
        .connect(database_url)
        .await?;
    sqlx::migrate!().run(&db).await?;
    let version: i64 =
        sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations WHERE success")
            .fetch_one(&db)
            .await?;
    tracing::info!(schema_version = version, "database migration verified");
    db.close().await;
    Ok(())
}

fn migrations_skipped() -> bool {
    match env::var("SKIP_MIGRATIONS") {
        Ok(value) if value.eq_ignore_ascii_case("true") => true,
        Ok(value) if value.is_empty() || value.eq_ignore_ascii_case("false") => false,
        Ok(_) => panic!("SKIP_MIGRATIONS must be true or false"),
        Err(env::VarError::NotPresent) => false,
        Err(error) => panic!("could not read SKIP_MIGRATIONS: {error}"),
    }
}

/// Readiness reflects the dependency needed for every durable API operation.
/// Keep liveness independent so a database outage does not cause a restart loop.
async fn ready(Extension(db): Extension<PgPool>) -> Response {
    let probe = async {
        let mut connection = db.acquire().await?;
        sqlx::query_scalar::<_, i32>("SELECT 1")
            .fetch_one(&mut *connection)
            .await
    };
    match tokio::time::timeout(Duration::from_millis(750), probe).await {
        Ok(Ok(1)) => Json(Health {
            status: "ready",
            api_version: API_VERSION,
        })
        .into_response(),
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(Health {
                status: "not_ready",
                api_version: API_VERSION,
            }),
        )
            .into_response(),
    }
}

/// Bounds the number of API handlers doing database, identity-provider, or
/// object-store work at once. Under overload, callers get a retryable 429
/// instead of an unbounded queue of requests and retained request bodies.
async fn limit_api_work(
    State(slots): State<Arc<Semaphore>>,
    request: Request,
    next: Next,
) -> Response {
    let started = std::time::Instant::now();
    let permit = tokio::time::timeout(Duration::from_millis(100), slots.acquire()).await;
    metrics::observe_api_slot_wait(started.elapsed().as_secs_f64());
    let Ok(Ok(_permit)) = permit else {
        metrics::increment_api_overload();
        return ApiError {
            code: "too_many_requests",
            message: "Proctoring service is at capacity; retry shortly",
        }
        .into_response();
    };
    next.run(request).await
}

#[derive(Clone)]
struct OidcVerifier {
    issuer: String,
    audience: String,
    jwks_url: String,
    proctoring_claim_path: Vec<String>,
    allowed_algorithms: Vec<Algorithm>,
    client: reqwest::Client,
    keys: Arc<RwLock<Option<(std::time::Instant, Vec<Jwk>)>>>,
    keys_refresh: Arc<Mutex<()>>,
}

struct OidcAnalysisAuthorizer {
    oidc: Arc<OidcVerifier>,
    db: PgPool,
    credential_key: Arc<Vec<u8>>,
}

impl AnalysisAuthorizer for OidcAnalysisAuthorizer {
    fn authorize<'a>(&'a self, headers: &'a HeaderMap) -> AnalysisAuthFuture<'a> {
        Box::pin(async move {
            let token = headers
                .get(AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("Bearer "))
                .ok_or(AnalysisAuthError::Unauthorized)?;
            let task_grant = if is_worker_task_credential(token) {
                worker_task_grant(&self.db, &self.credential_key, token)
                    .await
                    .map_err(|_| AnalysisAuthError::Unavailable)?
            } else {
                None
            };
            if let Some(grant) = task_grant {
                return Ok(AnalysisPrincipal {
                    subject: grant.subject,
                    token_expires_at: grant.expires_at,
                    grants: vec![AnalysisGrant {
                        kind: "system_analysis".into(),
                        session_id: Some(grant.session_id),
                        collection_id: grant.collection_id,
                        scopes: vec![
                            "review:read".into(),
                            "analysis:write".into(),
                            "retention:read".into(),
                        ],
                    }],
                });
            }
            let claims = self.oidc.validate(token).await.map_err(|error| {
                if error.code == "unauthorized" {
                    AnalysisAuthError::Unauthorized
                } else {
                    AnalysisAuthError::Unavailable
                }
            })?;
            let grants = self
                .oidc
                .proctoring_entitlements(&claims)
                .unwrap_or_default()
                .into_iter()
                .map(|grant| AnalysisGrant {
                    kind: grant.kind,
                    session_id: grant.session_id,
                    collection_id: grant.collection_id,
                    scopes: grant.scopes,
                })
                .collect();
            Ok(AnalysisPrincipal {
                subject: claims.sub,
                token_expires_at: claims.exp as i64,
                grants,
            })
        })
    }
}
#[derive(Clone, Deserialize)]
struct JwkSet {
    keys: Vec<Jwk>,
}
#[derive(Clone, Deserialize)]
struct Jwk {
    kid: String,
    kty: String,
    n: String,
    e: String,
    alg: Option<String>,
    #[serde(rename = "use")]
    use_: Option<String>,
}
#[derive(Clone, Debug, Deserialize)]
struct HostClaims {
    iss: String,
    sub: String,
    aud: Audiences,
    exp: usize,
    nbf: Option<usize>,
    #[serde(flatten)]
    additional: serde_json::Map<String, serde_json::Value>,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
enum Audiences {
    One(String),
    Many(Vec<String>),
}
impl Audiences {
    fn has(&self, expected: &str) -> bool {
        match self {
            Self::One(a) => a == expected,
            Self::Many(a) => a.iter().any(|v| v == expected),
        }
    }
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProctoringClaim {
    schema_version: u32,
    entitlements: Vec<Entitlement>,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entitlement {
    id: String,
    kind: String,
    host_reference: Option<String>,
    session_id: Option<Uuid>,
    collection_id: Uuid,
    scopes: Vec<String>,
    capture_policy_version: u32,
    #[serde(default)]
    process_risk_policy: Option<ProcessRiskPolicySpec>,
    #[serde(default)]
    live_media_policy: Option<LiveMediaPolicy>,
    #[serde(default)]
    device_policy: proctoring_contracts::DevicePolicy,
    #[serde(default)]
    recovery_policy: proctoring_contracts::RecoveryPolicy,
    #[serde(deserialize_with = "proctoring_contracts::deserialize_oidc_epoch_seconds")]
    recording_deadline: i64,
    #[serde(deserialize_with = "proctoring_contracts::deserialize_oidc_epoch_seconds")]
    upload_deadline: i64,
    #[serde(deserialize_with = "proctoring_contracts::deserialize_oidc_epoch_seconds")]
    retention_deadline: i64,
}

struct PersistedAdmissionBinding {
    entitlement_id: String,
    capture_policy_version: i32,
    recording_deadline: OffsetDateTime,
    upload_deadline: OffsetDateTime,
    retention_deadline: OffsetDateTime,
    subject: String,
    host_reference: Option<String>,
    collection_id: Uuid,
    scopes: Vec<String>,
    process_risk_policy: Option<serde_json::Value>,
    live_media_policy: LiveMediaPolicy,
    device_policy: proctoring_contracts::DevicePolicy,
    recovery_policy: proctoring_contracts::RecoveryPolicy,
}

fn admission_binding_matches(
    entitlement: &Entitlement,
    persisted: &PersistedAdmissionBinding,
) -> bool {
    persisted.entitlement_id == entitlement.id
        && persisted.device_policy == entitlement.device_policy
        && persisted.recovery_policy == entitlement.recovery_policy
        && persisted.capture_policy_version == entitlement.capture_policy_version as i32
        && persisted.recording_deadline.unix_timestamp() == entitlement.recording_deadline
        && persisted.upload_deadline.unix_timestamp() == entitlement.upload_deadline
        && persisted.retention_deadline.unix_timestamp() == entitlement.retention_deadline
        && persisted.host_reference == entitlement.host_reference
        && persisted.collection_id == entitlement.collection_id
        && persisted
            .scopes
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            == entitlement
                .scopes
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
        && match entitlement.process_risk_policy.as_ref() {
            Some(policy) => serde_json::to_value(policy)
                .is_ok_and(|value| persisted.process_risk_policy.as_ref() == Some(&value)),
            None => persisted.process_risk_policy.is_none(),
        }
        && match &entitlement.live_media_policy {
            Some(policy) => persisted.live_media_policy == *policy,
            None => {
                // Keep existing implicit screen-only admissions retryable
                // without broadening the policy already stored on the session.
                persisted.live_media_policy == LiveMediaPolicy::default()
                    || (!persisted.live_media_policy.required
                        && persisted.live_media_policy.version == 1
                        && persisted.live_media_policy.allowed_sources
                            == [LiveMediaSource::ScreenShare])
            }
        }
}

impl OidcVerifier {
    async fn cached_jwks(&self) -> Option<Vec<Jwk>> {
        self.keys
            .read()
            .await
            .as_ref()
            .filter(|(at, _)| at.elapsed() <= Duration::from_secs(300))
            .map(|(_, keys)| keys.clone())
    }

    async fn current_jwks(&self) -> Result<Vec<Jwk>, ApiError> {
        if let Some(keys) = self.cached_jwks().await {
            return Ok(keys);
        }
        // Coalesce concurrent cache misses, and never hold the read lock over
        // an identity-provider request.
        let _refresh = self.keys_refresh.lock().await;
        if let Some(keys) = self.cached_jwks().await {
            return Ok(keys);
        }
        let response = self
            .client
            .get(&self.jwks_url)
            .send()
            .await
            .map_err(|_| unavailable())?;
        if !response.status().is_success() {
            return Err(unavailable());
        }
        let set = response.json::<JwkSet>().await.map_err(|_| unavailable())?;
        let keys = set.keys;
        *self.keys.write().await = Some((std::time::Instant::now(), keys.clone()));
        Ok(keys)
    }

    fn proctoring_entitlements(&self, claims: &HostClaims) -> Result<Vec<Entitlement>, ApiError> {
        let mut value = serde_json::Value::Object(claims.additional.clone());
        for segment in &self.proctoring_claim_path {
            value = value.get(segment).cloned().ok_or_else(forbidden)?;
        }
        let claim: ProctoringClaim = serde_json::from_value(value).map_err(|_| forbidden())?;
        // Entitlement IDs are used to select one admission grant. Reject an
        // ambiguous or excessively large host claim instead of making the
        // selected grant depend on array order or wasting request resources.
        if claim.schema_version != 1
            || claim.entitlements.is_empty()
            || claim.entitlements.len() > 256
        {
            return Err(forbidden());
        }
        let mut ids = std::collections::HashSet::with_capacity(claim.entitlements.len());
        if claim.entitlements.iter().any(|entitlement| {
            entitlement.id.trim().is_empty()
                || entitlement.id.len() > 128
                || !ids.insert(entitlement.id.as_str())
        }) {
            return Err(forbidden());
        }
        if claim.entitlements.iter().any(|entitlement| {
            entitlement.kind == "reviewer" && !reviewer_entitlement_is_valid(entitlement)
        }) {
            return Err(forbidden());
        }
        Ok(claim.entitlements)
    }

    async fn validate(&self, token: &str) -> Result<HostClaims, ApiError> {
        let header = decode_header(token).map_err(|_| unauthorized())?;
        if !self.allowed_algorithms.contains(&header.alg) {
            return Err(unauthorized());
        }
        let kid = header.kid.ok_or_else(unauthorized)?;
        let keys = self.current_jwks().await?;
        let algorithm_name = match header.alg {
            Algorithm::RS256 => "RS256",
            Algorithm::RS384 => "RS384",
            Algorithm::RS512 => "RS512",
            _ => return Err(unauthorized()),
        };
        let jwk = keys
            .iter()
            .find(|j| {
                j.kid == kid
                    && j.kty == "RSA"
                    && j.alg.as_deref().is_none_or(|a| a == algorithm_name)
                    && j.use_.as_deref().is_none_or(|u| u == "sig")
            })
            .ok_or_else(unauthorized)?;
        let decoding =
            DecodingKey::from_rsa_components(&jwk.n, &jwk.e).map_err(|_| unauthorized())?;
        let mut validation = Validation::new(header.alg);
        validation.validate_aud = false;
        validation.required_spec_claims = ["iss", "sub", "exp"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let claims = decode::<HostClaims>(token, &decoding, &validation)
            .map_err(|_| unauthorized())?
            .claims;
        let now = OffsetDateTime::now_utc().unix_timestamp();
        if claims.iss != self.issuer
            || !claims.aud.has(&self.audience)
            || claims.sub.trim().is_empty()
            || !host_token_expiry_is_current(claims.exp, now)
            || claims.nbf.is_some_and(|v| v > now as usize)
        {
            return Err(unauthorized());
        }
        Ok(claims)
    }
}
// Machine trust is opt-in and is only consulted by the admission handler.
// Never select a verifier from an unverified token or a client-supplied URL.
fn machine_verifier(host: &OidcVerifier) -> Option<Arc<OidcVerifier>> {
    let names = [
        "MACHINE_OIDC_ISSUER",
        "MACHINE_OIDC_AUDIENCE",
        "MACHINE_OIDC_JWKS_URL",
    ];
    if names.iter().all(|name| env::var_os(name).is_none()) {
        return None;
    }
    let [issuer, audience, jwks_url] = names.map(|name| {
        env::var(name)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| panic!("{name} required for machine authentication"))
    });
    assert!(issuer != host.issuer, "machine issuer must be separate");
    for value in [&issuer, &jwks_url] {
        let url = url::Url::parse(value).expect("invalid machine provider URL");
        assert!(
            url.has_host()
                && url.username().is_empty()
                && url.password().is_none()
                && url.fragment().is_none()
                && (url.scheme() == "https"
                    || (url.scheme() == "http" && url.host_str() == Some("127.0.0.1"))),
            "invalid machine provider URL"
        );
    }
    Some(Arc::new(OidcVerifier {
        issuer,
        audience,
        jwks_url,
        client: reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        keys: Arc::new(RwLock::new(None)),
        keys_refresh: Arc::new(Mutex::new(())),
        ..host.clone()
    }))
}

fn machine_subject(claims: &HostClaims) -> String {
    let mut digest = Sha256::new();
    digest.update(claims.iss.as_bytes());
    digest.update([0]);
    digest.update(claims.sub.as_bytes());
    format!("machine:{}", hex::encode(digest.finalize()))
}

fn configured_algorithms() -> Vec<Algorithm> {
    let configured = env::var("OIDC_ALLOWED_ALGORITHMS").unwrap_or_else(|_| "RS256".into());
    let algorithms: Vec<Algorithm> = configured
        .split(',')
        .map(str::trim)
        .map(|name| match name {
            "RS256" => Algorithm::RS256,
            "RS384" => Algorithm::RS384,
            "RS512" => Algorithm::RS512,
            _ => panic!("unsupported OIDC signing algorithm: {name}"),
        })
        .collect();
    assert!(
        !algorithms.is_empty(),
        "OIDC_ALLOWED_ALGORITHMS must not be empty"
    );
    algorithms
}
fn host_token_expiry_is_current(exp: usize, now: i64) -> bool {
    i64::try_from(exp).is_ok_and(|exp| exp > now)
}
fn configured_proctoring_claim_path() -> Vec<String> {
    let configured =
        env::var("OIDC_PROCTORING_CLAIM_PATH").unwrap_or_else(|_| "ext.proctoring".into());
    let segments: Vec<String> = configured.split('.').map(str::to_owned).collect();
    assert!(
        !segments.is_empty() && segments.iter().all(|segment| !segment.trim().is_empty()),
        "OIDC_PROCTORING_CLAIM_PATH must be a dot-separated JSON claim path"
    );
    segments
}
struct WorkerTaskGrant {
    worker_id: Uuid,
    attempt: i32,
    job_id: Uuid,
    session_id: Uuid,
    collection_id: Uuid,
    capture_policy_version: i32,
    recording_deadline: i64,
    upload_deadline: i64,
    retention_deadline: i64,
    expires_at: i64,
    subject: String,
}

async fn worker_task_grant(
    db: &PgPool,
    credential_key: &[u8],
    token: &str,
) -> Result<Option<WorkerTaskGrant>, ApiError> {
    let token_hash = hex::encode(Sha256::digest([credential_key, token.as_bytes()].concat()));
    let row = sqlx::query_as::<_, (Uuid, Uuid, Uuid, i32, i64, i64, i64, i64,Uuid,i32)>(
        "SELECT j.id,s.id,s.collection_id,s.capture_policy_version,
           extract(epoch from s.recording_deadline)::bigint,
           extract(epoch from s.upload_deadline)::bigint,
           extract(epoch from s.retention_deadline)::bigint,
           floor(extract(epoch from least(c.expires_at,j.lease_expires_at,s.retention_deadline)))::bigint,j.worker_id,j.attempt_count
         FROM analysis_task_credentials c
         JOIN analysis_jobs j ON j.id=c.job_id
         JOIN sessions s ON s.id=j.session_id
         WHERE c.token_hash=$1 AND c.expires_at>now()
           AND j.collection_id=s.collection_id AND s.storage_status='complete' AND c.worker_id=j.worker_id AND j.state='leased' AND j.lease_expires_at>now()
           AND s.status='completed' AND s.retention_deadline>now()",
    )
    .bind(token_hash)
    .fetch_optional(db)
    .await
    .map_err(|_| unavailable())?;
    Ok(row.map(|row| WorkerTaskGrant {
        job_id: row.0,
        session_id: row.1,
        collection_id: row.2,
        capture_policy_version: row.3,
        recording_deadline: row.4,
        upload_deadline: row.5,
        retention_deadline: row.6,
        expires_at: row.7,
        worker_id: row.8,
        attempt: row.9,
        subject: format!("system:analysis-worker:{}", row.0),
    }))
}

fn is_worker_task_credential(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn worker_task_claims(state: &AppState, grant: &WorkerTaskGrant) -> HostClaims {
    let entitlement = serde_json::json!({
        "id": format!("system-analysis-{}", grant.job_id),
        "kind": "system_analysis",
        "host_reference": null,
        "session_id": grant.session_id,
        "collection_id": grant.collection_id,
        "scopes": ["review:read", "analysis:write", "retention:read"],
        "capture_policy_version": grant.capture_policy_version,
        "recording_deadline": grant.recording_deadline,
        "upload_deadline": grant.upload_deadline,
        "retention_deadline": grant.retention_deadline
    });
    let mut claim_value = serde_json::json!({"schema_version": 1, "entitlements": [entitlement]});
    for segment in state.oidc.proctoring_claim_path.iter().rev() {
        let mut parent = serde_json::Map::new();
        parent.insert(segment.clone(), claim_value);
        claim_value = serde_json::Value::Object(parent);
    }
    let additional = claim_value.as_object().cloned().unwrap_or_default();
    HostClaims {
        iss: state.oidc.issuer.clone(),
        sub: grant.subject.clone(),
        aud: Audiences::One(state.oidc.audience.clone()),
        exp: grant.expires_at.max(0) as usize,
        nbf: None,
        additional,
    }
}

async fn request_claims(state: &AppState, headers: &HeaderMap) -> Result<HostClaims, ApiError> {
    let value = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(unauthorized)?;
    let token = value
        .strip_prefix("Bearer ")
        .filter(|v| !v.is_empty())
        .ok_or_else(unauthorized)?;
    if is_worker_task_credential(token) {
        if let Some(grant) = worker_task_grant(&state.db, &state.credential_key, token).await? {
            return Ok(worker_task_claims(state, &grant));
        }
    }
    state.oidc.validate(token).await
}
fn require_live_policy_support(required: bool, headers: &HeaderMap) -> Result<(), ApiError> {
    if required
        && headers
            .get(proctoring_contracts::LIVE_POLICY_SUPPORT_HEADER)
            .and_then(|value| value.to_str().ok())
            != Some(proctoring_contracts::LIVE_POLICY_SUPPORT_VERSION)
    {
        return Err(ApiError {
            code: "client_update_required",
            message: "Update Proctoring to open sessions that require live sharing.",
        });
    }
    Ok(())
}

async fn admit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<AdmissionRequest>,
) -> Result<Response, ApiError> {
    let check = headers
        .get("x-proctoring-machine")
        .is_some_and(|v| v == "check");
    let machine = match headers.get("x-proctoring-machine") {
        None => false,
        Some(value) if check || value == "1" => true,
        _ => return Err(invalid_request()),
    };
    let (claims, verifier) = if machine {
        let verifier = state.machine_oidc.as_deref().ok_or_else(forbidden)?;
        let token = headers
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(unauthorized)?;
        let mut claims = verifier.validate(token).await?;
        claims.sub = machine_subject(&claims);
        (claims, verifier)
    } else {
        let claims = request_claims(&state, &headers).await?;
        if state.machine_oidc.is_some() && claims.sub.starts_with("machine:") {
            return Err(forbidden());
        }
        (claims, state.oidc.as_ref())
    };
    let entitlements = verifier.proctoring_entitlements(&claims)?;
    let ent = entitlements
        .iter()
        .find(|e| e.id == body.entitlement_id)
        .ok_or_else(forbidden)?;
    if !recording_grant_valid(ent, machine) {
        return Err(forbidden());
    }
    require_live_policy_support(
        ent.live_media_policy
            .as_ref()
            .is_some_and(|policy| policy.required),
        &headers,
    )?;
    if check {
        if ent.recording_deadline <= OffsetDateTime::now_utc().unix_timestamp() {
            return Err(forbidden());
        }
        sqlx::query("SELECT 1")
            .execute(&state.db)
            .await
            .map_err(|_| unavailable())?;
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    let session_id = Uuid::new_v4();
    let mut secret = Sha256::digest(
        [
            state.credential_key.as_slice(),
            claims.sub.as_bytes(),
            body.idempotency_key.as_bytes(),
        ]
        .concat(),
    )
    .to_vec();
    let credential = URL_SAFE_NO_PAD.encode(&secret);
    let transfer =
        Sha256::digest([b"proctoring-transfer-v1:".as_slice(), credential.as_bytes()].concat());
    let transfer_hash = hex::encode(Sha256::digest(
        [state.credential_key.as_slice(), &transfer[..]].concat(),
    ));
    let digest = Sha256::digest([state.credential_key.as_slice(), &secret].concat());
    let process_risk_policy = ent
        .process_risk_policy
        .as_ref()
        .map(serde_json::to_value)
        .transpose()
        .map_err(|_| invalid_request())?;
    let live_media_policy = ent.live_media_policy.clone().unwrap_or_default();
    let live_media_policy_json =
        serde_json::to_value(&live_media_policy).map_err(|_| invalid_request())?;
    let mut tx = state.db.begin().await.map_err(|_| unavailable())?;
    let inserted: Option<Uuid> = sqlx::query_scalar(
        "WITH inserted AS ( \
            INSERT INTO sessions(id,subject,entitlement_id,collection_id,status,scopes,capture_policy_version,recording_deadline,upload_deadline,retention_deadline,credential_hash,admission_idempotency_key,host_reference,process_risk_policy,live_media_policy,device_policy,recovery_policy,transfer_hash,revision) \
            VALUES($1,$2,$3,$4,'admitted',$5,$6,to_timestamp($7),to_timestamp($8),to_timestamp($9),$10,$11,$12,$13,$14,$15,$16,$17,1) \
            ON CONFLICT(subject,admission_idempotency_key) DO NOTHING \
            RETURNING id \
        ), outboxed AS ( \
            INSERT INTO outbox(aggregate_id,revision,event_type,payload) \
            SELECT id,1,'session.admitted',jsonb_build_object('session_id',id::text,'subject',$2::text,'collection_id',$4::text,'host_reference',$12::text) \
            FROM inserted \
            RETURNING aggregate_id \
        ) \
        SELECT inserted.id FROM inserted JOIN outboxed ON outboxed.aggregate_id=inserted.id",
    )
        .bind(session_id).bind(&claims.sub).bind(&ent.id).bind(ent.collection_id).bind(&ent.scopes).bind(ent.capture_policy_version as i32).bind(ent.recording_deadline as f64).bind(ent.upload_deadline as f64).bind(ent.retention_deadline as f64).bind(hex::encode(digest)).bind(body.idempotency_key).bind(&ent.host_reference).bind(&process_risk_policy).bind(&live_media_policy_json).bind(sqlx::types::Json(ent.device_policy)).bind(sqlx::types::Json(ent.recovery_policy)).bind(transfer_hash).fetch_optional(&mut *tx).await.map_err(|_| unavailable())?;
    let now = OffsetDateTime::now_utc().unix_timestamp();
    if inserted.is_some()
        && !(if machine {
            ent.recording_deadline > now
        } else {
            participant_entitlement_is_admissible(ent, now)
        })
    {
        // Check after the insert: the request or database may have taken long
        // enough for the recording window to close. The row is still in this
        // transaction, so returning rolls it back.
        return Err(forbidden());
    }
    if inserted.is_none() {
        let prior = sqlx::query_as::<_, (Uuid,String,String,i32,OffsetDateTime,OffsetDateTime,OffsetDateTime,String,Option<String>,Uuid,Vec<String>,Option<serde_json::Value>,String,serde_json::Value,serde_json::Value,serde_json::Value)>("SELECT id,entitlement_id,credential_hash,capture_policy_version,recording_deadline,upload_deadline,retention_deadline,subject,host_reference,collection_id,scopes,process_risk_policy,status,live_media_policy,device_policy,recovery_policy FROM sessions WHERE subject=$1 AND admission_idempotency_key=$2")
            .bind(&claims.sub).bind(body.idempotency_key).fetch_optional(&mut *tx).await.map_err(|_| unavailable())?.ok_or_else(unavailable)?;
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let persisted = PersistedAdmissionBinding {
            entitlement_id: prior.1.clone(),
            capture_policy_version: prior.3,
            recording_deadline: prior.4,
            upload_deadline: prior.5,
            retention_deadline: prior.6,
            subject: prior.7.clone(),
            host_reference: prior.8.clone(),
            collection_id: prior.9,
            scopes: prior.10.clone(),
            process_risk_policy: prior.11.clone(),
            recovery_policy: serde_json::from_value(prior.15.clone()).map_err(|_| unavailable())?,
            device_policy: serde_json::from_value(prior.14.clone()).map_err(|_| unavailable())?,
            live_media_policy: serde_json::from_value(prior.13.clone())
                .map_err(|_| unavailable())?,
        };
        let expected_hash = hex::encode(Sha256::digest(
            [state.credential_key.as_slice(), &secret].concat(),
        ));
        if !admission_binding_matches(ent, &persisted)
            || persisted.subject != claims.sub
            || !constant_time_equal(prior.2.as_bytes(), expected_hash.as_bytes())
            // An idempotency replay only recovers the existing credential;
            // allow that recovery through the upload deadline after recording
            // has ended, but never after the credential's upload window.
            || prior.5.unix_timestamp() <= now
            || prior.12 == "revoked"
        {
            return Err(conflict());
        }
        tx.commit().await.map_err(|_| unavailable())?;
        secret.fill(0);
        return Ok((
            StatusCode::OK,
            Json(AdmissionResponse {
                session_id: prior.0,
                credential,
                recording_deadline: prior.4.unix_timestamp(),
                upload_deadline: prior.5.unix_timestamp(),
                capture_policy_version: prior.3 as u32,
                process_risk_policy: ent.process_risk_policy.clone(),
            }),
        )
            .into_response());
    }
    tx.commit().await.map_err(|_| unavailable())?;
    secret.fill(0);
    Ok((
        StatusCode::CREATED,
        Json(AdmissionResponse {
            session_id,
            credential,
            recording_deadline: ent.recording_deadline,
            upload_deadline: ent.upload_deadline,
            capture_policy_version: ent.capture_policy_version,
            process_risk_policy: ent.process_risk_policy.clone(),
        }),
    )
        .into_response())
}

fn participant_entitlement_is_admissible(ent: &Entitlement, now: i64) -> bool {
    participant_entitlement_has_valid_shape(ent) && ent.recording_deadline > now
}

fn reviewer_entitlement_is_valid(ent: &Entitlement) -> bool {
    const REVIEWER_SCOPES: [&str; 3] = ["review:read", "review:annotate", "live:view"];
    !ent.scopes.is_empty()
        && ent.scopes.iter().enumerate().all(|(index, scope)| {
            REVIEWER_SCOPES.contains(&scope.as_str()) && !ent.scopes[..index].contains(scope)
        })
        && ent.process_risk_policy.is_none()
        && ent.live_media_policy.is_none()
        && ent.device_policy.is_default()
        && ent.recovery_policy.disabled()
}

fn entitlement_grants_session(
    ent: &Entitlement,
    session_id: Uuid,
    collection_id: Uuid,
    required_scope: &str,
) -> bool {
    ent.collection_id == collection_id
        && ent
            .session_id
            .is_none_or(|authorized_session| authorized_session == session_id)
        && ent.scopes.iter().any(|scope| scope == required_scope)
}

fn review_access_allowed(
    grants: &[Entitlement],
    session_id: Uuid,
    collection_id: Uuid,
    required_scope: &str,
) -> bool {
    let reviewer_scope = if required_scope == "review:annotation:read" {
        "review:read"
    } else {
        required_scope
    };
    grants.iter().any(|grant| {
        (grant.kind == "reviewer"
            && entitlement_grants_session(grant, session_id, collection_id, reviewer_scope))
            || (grant.kind == "system_analysis"
                && required_scope == "review:read"
                && entitlement_grants_session(grant, session_id, collection_id, "review:read"))
    })
}

fn participant_entitlement_has_valid_shape(ent: &Entitlement) -> bool {
    recording_grant_valid(ent, false)
}

fn recording_grant_valid(ent: &Entitlement, machine: bool) -> bool {
    const UPLOAD_GRACE_SECS: i64 = 7 * 24 * 60 * 60;
    const PARTICIPANT_SCOPES: [&str; 5] = [
        "session:create",
        "session:write",
        "evidence:write",
        "live:publish",
        "analysis:process-risk",
    ];
    let expected = if machine { "machine" } else { "participant" };
    ent.kind == expected
        && (!machine || ent.scopes.iter().any(|scope| scope == "evidence:write"))
        && !ent
            .host_reference
            .as_ref()
            .is_some_and(|reference| reference.trim().is_empty() || reference.len() > 256)
        && ent.session_id.is_none()
        && ent.scopes.len() <= 64
        && ent
            .scopes
            .iter()
            .all(|scope| !scope.trim().is_empty() && scope.len() <= 128)
        && ent.scopes.iter().enumerate().all(|(index, scope)| {
            PARTICIPANT_SCOPES.contains(&scope.as_str()) && !ent.scopes[..index].contains(scope)
        })
        && ent.scopes.iter().any(|scope| scope == "session:create")
        && ent.scopes.iter().any(|scope| scope == "session:write")
        && (ent.process_risk_policy.is_none()
            || ent
                .scopes
                .iter()
                .any(|scope| scope == "analysis:process-risk"))
        && (ent.live_media_policy.is_none()
            || ent.scopes.iter().any(|scope| scope == "live:publish"))
        && process_risk_policy_is_valid(ent.process_risk_policy.as_ref())
        && live_media_policy_is_valid(ent.live_media_policy.as_ref())
        && ent.recording_deadline.checked_add(UPLOAD_GRACE_SECS) == Some(ent.upload_deadline)
        && ent.retention_deadline >= ent.upload_deadline
        // These values are later converted to PostgreSQL TIMESTAMPTZ and
        // returned as Unix seconds. Reject signed but unrepresentable values
        // here rather than letting a host token trigger a DB range error.
        && [
            ent.recording_deadline,
            ent.upload_deadline,
            ent.retention_deadline,
        ]
        .into_iter()
        .all(deadline_in_range)
        && (1..=i32::MAX as u32).contains(&ent.capture_policy_version)
}

// Preserve the previously accepted upper year even with time's large-dates
// feature enabled for existing PostgreSQL rows beyond year 9999.
fn deadline_in_range(seconds: i64) -> bool {
    OffsetDateTime::from_unix_timestamp(seconds)
        .is_ok_and(|date| (-4_712..=262_142).contains(&date.year()))
}

fn live_media_policy_is_valid(policy: Option<&LiveMediaPolicy>) -> bool {
    let Some(policy) = policy else {
        return true;
    };
    policy.version > 0
        && !policy.allowed_sources.is_empty()
        && policy.allowed_sources.len() <= 4
        && policy
            .allowed_sources
            .contains(&LiveMediaSource::ScreenShare)
        && policy
            .allowed_sources
            .iter()
            .enumerate()
            .all(|(index, source)| !policy.allowed_sources[..index].contains(source))
}

fn process_risk_policy_is_valid(policy: Option<&ProcessRiskPolicySpec>) -> bool {
    let Some(policy) = policy else {
        return true;
    };
    if !(30..=3600).contains(&policy.snapshot_interval_secs)
        || !matches!(
            policy.serialized_size_bytes(),
            Ok(size) if size <= MAX_PROCESS_RISK_POLICY_JSON_BYTES
        )
    {
        return false;
    }
    let rules: Vec<ProcessRule> = policy
        .rules
        .iter()
        .map(|rule| ProcessRule {
            id: rule.id.clone(),
            executable_names: rule.executable_names.clone(),
        })
        .collect();
    ProcessRiskPolicy::new(&policy.version, &rules).is_ok()
}
async fn session_status(
    State(state): State<AppState>,
    axum::extract::Path(session_id): axum::extract::Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<SessionSnapshot>, ApiError> {
    let (revision, status) = authorize_session(&state, session_id, &headers).await?;
    let status = match status.as_str() {
        "admitted" => SessionStatus::Admitted,
        "recording" => SessionStatus::Recording,
        "uploading" => SessionStatus::Uploading,
        "completed" => SessionStatus::Completed,
        _ => SessionStatus::Revoked,
    };
    let (capture_status, storage_status, media_validation_status, review_status) = sqlx::query_as::<_, (String,String,String,String)>("SELECT capture_status,storage_status,media_validation_status,review_status FROM sessions WHERE id=$1")
        .bind(session_id).fetch_one(&state.db).await.map_err(|_| unavailable())?;
    Ok(Json(SessionSnapshot {
        session_id,
        status,
        revision,
        capture_status,
        storage_status,
        media_validation_status,
        review_status,
    }))
}

#[derive(serde::Deserialize)]
struct CapabilitiesQuery {
    media_profile: Option<String>,
}

async fn session_capabilities(
    State(state): State<AppState>,
    axum::extract::Path(session_id): axum::extract::Path<Uuid>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<CapabilitiesQuery>,
) -> Result<Json<SessionCapabilities>, ApiError> {
    authorize_session(&state, session_id, &headers).await?;
    let row = sqlx::query_as::<_, (Vec<String>, i32, i64, i64, i64, Option<serde_json::Value>, serde_json::Value, serde_json::Value, serde_json::Value)>(
        "SELECT scopes,capture_policy_version,extract(epoch FROM recording_deadline)::bigint,extract(epoch FROM upload_deadline)::bigint,extract(epoch FROM retention_deadline)::bigint,process_risk_policy,live_media_policy,device_policy,recovery_policy FROM sessions WHERE id=$1 AND status <> 'revoked'",
    )
    .bind(session_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|_| unavailable())?
    .ok_or_else(unauthorized)?;
    let process_risk_policy = if row.0.iter().any(|scope| scope == "analysis:process-risk") {
        row.5
            .map(serde_json::from_value::<ProcessRiskPolicySpec>)
            .transpose()
            .map_err(|_| unavailable())?
    } else {
        None
    };
    Ok(Json(SessionCapabilities {
        session_id,
        allowed_operations: row.0,
        media_profile: query
            .media_profile
            .filter(|value| value == proctoring_contracts::fmp4::PROFILE),
        capture_policy_version: row.1 as u32,
        recording_deadline: row.2,
        upload_deadline: row.3,
        retention_deadline: row.4,
        process_risk_policy,
        recovery_policy: serde_json::from_value(row.8).map_err(|_| unavailable())?,
        device_policy: serde_json::from_value(row.7).map_err(|_| unavailable())?,
        live_media_policy: serde_json::from_value(row.6).map_err(|_| unavailable())?,
    }))
}

async fn authorize_session(
    state: &AppState,
    session_id: Uuid,
    headers: &HeaderMap,
) -> Result<(i64, String), ApiError> {
    let bearer = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or_else(unauthorized)?;
    let secret = URL_SAFE_NO_PAD.decode(bearer).map_err(|_| unauthorized())?;
    let row = sqlx::query_as::<_, (String, i64, String)>("SELECT credential_hash, revision, status FROM sessions WHERE id=$1 AND upload_deadline > now() AND status <> 'revoked'")
        .bind(session_id).fetch_optional(&state.db).await.map_err(|error| { tracing::error!(error = %error, "session credential lookup failed"); unavailable() })?.ok_or_else(unauthorized)?;
    let calculated = hex::encode(Sha256::digest(
        [state.credential_key.as_slice(), &secret].concat(),
    ));
    if !constant_time_equal(row.0.as_bytes(), calculated.as_bytes()) {
        return Err(unauthorized());
    }
    Ok((row.1, row.2))
}

async fn consent_live_media_source(
    State(state): State<AppState>,
    axum::extract::Path(session_id): axum::extract::Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<LiveMediaConsentRequest>,
) -> Result<Json<LiveMediaConsentReceipt>, ApiError> {
    authorize_session(&state, session_id, &headers).await?;
    let mut tx = state.db.begin().await.map_err(|_| unavailable())?;
    // Lock the parent session so concurrent consent retries and revocations
    // have one authoritative order, including the paired audit record.
    let row = sqlx::query_as::<_, (Vec<String>, serde_json::Value, String)>(
        "SELECT scopes,live_media_policy,subject FROM sessions WHERE id=$1 AND status <> 'revoked' AND upload_deadline>now() FOR UPDATE",
    )
    .bind(session_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| unavailable())?
    .ok_or_else(unauthorized)?;
    if !row.0.iter().any(|scope| scope == "live:publish") {
        return Err(forbidden());
    }
    let policy: LiveMediaPolicy = serde_json::from_value(row.1).map_err(|_| unavailable())?;
    if body.policy_version != policy.version || !policy.allowed_sources.contains(&body.source) {
        return Err(forbidden());
    }
    let source = serde_json::to_value(body.source)
        .map_err(|_| invalid_request())?
        .as_str()
        .ok_or_else(invalid_request)?
        .to_owned();
    let prior = sqlx::query_as::<
        _,
        (OffsetDateTime, Option<OffsetDateTime>),
    >("SELECT accepted_at,revoked_at FROM live_media_consents WHERE session_id=$1 AND source=$2 AND policy_version=$3 FOR UPDATE")
    .bind(session_id)
    .bind(&source)
    .bind(body.policy_version as i32)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    let accepted_at = match prior {
        Some((accepted_at, None)) => accepted_at,
        Some((_, Some(_))) => {
            let accepted_at = OffsetDateTime::now_utc();
            sqlx::query("UPDATE live_media_consents SET accepted_at=$4,revoked_at=NULL WHERE session_id=$1 AND source=$2 AND policy_version=$3")
                .bind(session_id)
                .bind(&source)
                .bind(body.policy_version as i32)
                .bind(accepted_at)
                .execute(&mut *tx)
                .await
                .map_err(|_| unavailable())?;
            sqlx::query("INSERT INTO audit_events(session_id,collection_id,actor_subject,action,details) SELECT id,collection_id,$2,'live_media.consent_granted',$3 FROM sessions WHERE id=$1")
                .bind(session_id)
                .bind(&row.2)
                .bind(serde_json::json!({"source": source, "policy_version": body.policy_version}))
                .execute(&mut *tx)
                .await
                .map_err(|_| unavailable())?;
            accepted_at
        }
        None => {
            let accepted_at = OffsetDateTime::now_utc();
            sqlx::query("INSERT INTO live_media_consents(session_id,source,policy_version,accepted_at) VALUES($1,$2,$3,$4)")
                .bind(session_id)
                .bind(&source)
                .bind(body.policy_version as i32)
                .bind(accepted_at)
                .execute(&mut *tx)
                .await
                .map_err(|_| unavailable())?;
            sqlx::query("INSERT INTO audit_events(session_id,collection_id,actor_subject,action,details) SELECT id,collection_id,$2,'live_media.consent_granted',$3 FROM sessions WHERE id=$1")
                .bind(session_id)
                .bind(&row.2)
                .bind(serde_json::json!({"source": source, "policy_version": body.policy_version}))
                .execute(&mut *tx)
                .await
                .map_err(|_| unavailable())?;
            accepted_at
        }
    };
    tx.commit().await.map_err(|_| unavailable())?;
    Ok(Json(LiveMediaConsentReceipt {
        session_id,
        source: body.source,
        policy_version: body.policy_version,
        accepted_at_ms: accepted_at.unix_timestamp() * 1_000 + i64::from(accepted_at.millisecond()),
    }))
}

async fn revoke_live_media_consent(
    State(state): State<AppState>,
    axum::extract::Path((session_id, source)): axum::extract::Path<(Uuid, String)>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    authorize_session(&state, session_id, &headers).await?;
    let source: LiveMediaSource =
        serde_json::from_value(serde_json::Value::String(source)).map_err(|_| invalid_request())?;
    let wire_source = serde_json::to_value(source)
        .map_err(|_| invalid_request())?
        .as_str()
        .ok_or_else(invalid_request)?
        .to_owned();
    let mut tx = state.db.begin().await.map_err(|_| unavailable())?;
    let actor: String = sqlx::query_scalar(
        "SELECT subject FROM sessions WHERE id=$1 AND status <> 'revoked' AND upload_deadline>now() FOR UPDATE",
    )
    .bind(session_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| unavailable())?
    .ok_or_else(unauthorized)?;
    let revoked = sqlx::query("UPDATE live_media_consents SET revoked_at=now() WHERE session_id=$1 AND source=$2 AND revoked_at IS NULL")
        .bind(session_id)
        .bind(&wire_source)
        .execute(&mut *tx)
        .await
        .map_err(|_| unavailable())?
        .rows_affected() > 0;
    if revoked {
        sqlx::query("INSERT INTO audit_events(session_id,collection_id,actor_subject,action,details) SELECT id,collection_id,$2,'live_media.consent_revoked',$3 FROM sessions WHERE id=$1")
            .bind(session_id)
            .bind(&actor)
            .bind(serde_json::json!({"source": wire_source}))
            .execute(&mut *tx)
            .await
            .map_err(|_| unavailable())?;
    }
    tx.commit().await.map_err(|_| unavailable())?;
    if revoked {
        state
            .live_view
            .revoke_publisher(session_id)
            .await
            .map_err(live_view_api_error)?;
    }
    Ok(StatusCode::NO_CONTENT)
}
async fn submit_events(
    State(state): State<AppState>,
    axum::extract::Path(session_id): axum::extract::Path<Uuid>,
    headers: HeaderMap,
    Json(batch): Json<EventBatch>,
) -> Result<Json<EventAck>, ApiError> {
    authorize_session(&state, session_id, &headers).await?;
    store_events(&state.db, session_id, batch).await
}

async fn store_events(
    db: &PgPool,
    session_id: Uuid,
    batch: EventBatch,
) -> Result<Json<EventAck>, ApiError> {
    if batch.events.is_empty() || batch.events.len() > 100 {
        return Err(invalid_request());
    }
    let mut tx = db.begin().await.map_err(|_| unavailable())?;
    let (mut revision, mut last_sequence): (i64, i64) = sqlx::query_as("SELECT revision,last_sequence FROM sessions WHERE id=$1 AND status IN ('admitted','recording','uploading') FOR UPDATE")
        .bind(session_id).fetch_optional(&mut *tx).await.map_err(|_| unavailable())?.ok_or_else(forbidden)?;
    let mut coverage_states = Vec::new();
    let mut outbox_events = Vec::new();
    for mut event in batch.events {
        let is_ocr = event.kind == proctoring_contracts::ocr::EVENT;
        if is_ocr {
            event.payload = proctoring_contracts::ocr::summary(&event.payload);
        }
        if event.sequence <= 0
            || event.kind.is_empty()
            || event.kind.len() > 96
            || event.payload.to_string().len() > 16_384
            || event.occurred_at_ms <= 0
        {
            return Err(invalid_request());
        }
        if event.sequence <= last_sequence {
            // PostgreSQL JSONB equality is authoritative for ordinary
            // events. An old OCR acknowledgement may have been lost before
            // upgrade, so compare its approved projection on retry.
            let prior: Option<(bool, Option<serde_json::Value>)> = sqlx::query_as(
                "SELECT payload=$5,CASE WHEN event_type='analysis.ocr' THEN payload END
                 FROM session_events WHERE session_id=$1 AND sequence=$2
                 AND event_type=$3 AND occurred_at=to_timestamp($4::double precision/1000.0)",
            )
            .bind(session_id)
            .bind(event.sequence)
            .bind(&event.kind)
            .bind(event.occurred_at_ms)
            .bind(&event.payload)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|_| unavailable())?;
            if prior.is_some_and(|(same, legacy)| {
                same || legacy.is_some_and(|stored| {
                    proctoring_contracts::ocr::summary(&stored) == event.payload
                })
            }) {
                continue;
            }
            return Err(conflict());
        }
        if event.sequence != last_sequence + 1 {
            return Err(conflict());
        }
        if let Some(state) = metrics::capture_coverage_state(&event.kind, &event.payload) {
            coverage_states.push(state);
        }
        let event_id = Uuid::new_v4();
        let payload = serde_json::json!({"event_id":event_id,"sequence":event.sequence,"kind":event.kind,"occurred_at_ms":event.occurred_at_ms,"payload":event.payload});
        sqlx::query("INSERT INTO session_events(session_id,sequence,event_id,event_type,occurred_at,payload) VALUES($1,$2,$3,$4,to_timestamp($5),$6)")
            .bind(session_id).bind(event.sequence).bind(event_id).bind(&event.kind).bind(event.occurred_at_ms as f64/1000.0).bind(&payload["payload"])
            .execute(&mut *tx).await.map_err(|_| conflict())?;
        revision += 1;
        outbox_events.push((revision, payload));
        last_sequence = event.sequence;
    }
    sqlx::query("UPDATE sessions SET revision=$2,last_sequence=$3,status=CASE WHEN status='admitted' THEN 'recording' ELSE status END,capture_status=CASE WHEN capture_status='pending' THEN 'recording' ELSE capture_status END,updated_at=now() WHERE id=$1")
        .bind(session_id).bind(revision).bind(last_sequence).execute(&mut *tx).await.map_err(|_| unavailable())?;
    // The outbox trigger holds the collection cursor lock until commit.
    // Finish session-local writes before acquiring it.
    for (revision, payload) in outbox_events {
        sqlx::query("INSERT INTO outbox(aggregate_id,revision,event_type,payload) VALUES($1,$2,'session.event',$3)")
            .bind(session_id).bind(revision).bind(payload).execute(&mut *tx).await.map_err(|_| unavailable())?;
    }
    tx.commit().await.map_err(|_| unavailable())?;
    for state in coverage_states {
        metrics::increment_capture_coverage_event(state);
    }
    Ok(Json(EventAck {
        acknowledged_sequence: last_sequence,
    }))
}

const MAX_EVIDENCE_BYTES: u64 = 5 * 1024 * 1024 * 1024;
const UPLOAD_URL_TTL_SECS: u64 = 900;
const PLAYBACK_URL_TTL_SECS: u64 = 300;

/// Return a signed-URL lifetime that ends before its parent upload grant.
/// Reserve one full second for signing and clock skew; flooring the remaining
/// duration avoids rounding a URL beyond the authoritative deadline.
pub(crate) fn safe_upload_url_lifetime(
    deadline: OffsetDateTime,
    now: OffsetDateTime,
    max_ttl_secs: u64,
) -> Option<(u64, i64)> {
    let whole_seconds = (deadline - now).whole_seconds();
    let ttl = whole_seconds.saturating_sub(1).max(0) as u64;
    let ttl = ttl.min(max_ttl_secs).min(i64::MAX as u64);
    (ttl > 0).then(|| (ttl, now.unix_timestamp().saturating_add(ttl as i64)))
}

async fn register_evidence(
    State(state): State<AppState>,
    axum::extract::Path(session_id): axum::extract::Path<Uuid>,
    headers: HeaderMap,
    Query(query): Query<EvidenceUploadQuery>,
    Json(body): Json<EvidenceRegistration>,
) -> Result<(StatusCode, Json<EvidenceUpload>), ApiError> {
    authorize_object_transfer(&state, session_id, &headers).await?;
    validate_evidence(&body)?;
    let mut tx = state.db.begin().await.map_err(|error| {
        tracing::error!(error = %error, "evidence registration database operation failed");
        unavailable()
    })?;
    let session = sqlx::query_as::<_, (String, OffsetDateTime, String)>(
        "SELECT status,upload_deadline,storage_status FROM sessions WHERE id=$1 FOR UPDATE",
    )
    .bind(session_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|error| {
        tracing::error!(error = %error, "evidence registration database operation failed");
        unavailable()
    })?
    .ok_or_else(unauthorized)?;
    if !matches!(
        session.0.as_str(),
        "admitted" | "recording" | "uploading" | "completed"
    ) || session.1 <= OffsetDateTime::now_utc()
        || session.2 == "complete"
    {
        return Err(forbidden());
    }
    let object_key = format!("sessions/{session_id}/{}", body.object_id);
    let existing = sqlx::query_as::<_, (String,String,String,i64,i64,i64,String,i64,Option<String>)>("SELECT source_id,sha256,content_md5,size_bytes,started_at_ms,ended_at_ms,content_type,segment_index,media_profile FROM evidence_objects WHERE session_id=$1 AND object_id=$2")
        .bind(session_id).bind(body.object_id).fetch_optional(&mut *tx).await.map_err(|error| { tracing::error!(error = %error, "evidence registration database operation failed"); unavailable() })?;
    let had_existing = existing.is_some();
    let insert_lost = if let Some(row) = existing {
        if row.0 != body.source_id
            || row.1 != body.sha256
            || row.2 != body.content_md5
            || row.3 != body.size_bytes as i64
            || row.4 != body.started_at_ms
            || row.5 != body.ended_at_ms
            || row.6 != body.content_type
            || row.7 != body.segment_index as i64
            || row.8 != body.media_profile
        {
            return Err(conflict());
        }
        false
    } else {
        let result = sqlx::query("INSERT INTO evidence_objects(session_id,object_id,source_id,segment_index,started_at_ms,ended_at_ms,size_bytes,content_type,sha256,content_md5,object_key,media_profile) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12) ON CONFLICT DO NOTHING")
            .bind(session_id).bind(body.object_id).bind(&body.source_id).bind(body.segment_index as i64).bind(body.started_at_ms).bind(body.ended_at_ms).bind(body.size_bytes as i64).bind(&body.content_type).bind(&body.sha256).bind(&body.content_md5).bind(&object_key).bind(&body.media_profile).execute(&mut *tx).await.map_err(|error| { tracing::error!(error = %error, "evidence registration database operation failed"); unavailable() })?;
        result.rows_affected() == 0
    };
    if insert_lost {
        let identical: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM evidence_objects WHERE session_id=$1 AND object_id=$2 AND source_id=$3 AND segment_index=$4 AND started_at_ms=$5 AND ended_at_ms=$6 AND size_bytes=$7 AND content_type=$8 AND sha256=$9 AND content_md5=$10 AND media_profile IS NOT DISTINCT FROM $11)")
            .bind(session_id).bind(body.object_id).bind(&body.source_id).bind(body.segment_index as i64).bind(body.started_at_ms).bind(body.ended_at_ms).bind(body.size_bytes as i64).bind(&body.content_type).bind(&body.sha256).bind(&body.content_md5).bind(&body.media_profile)
            .fetch_one(&mut *tx).await.map_err(|error| { tracing::error!(error = %error, "evidence registration database operation failed"); unavailable() })?;
        if !identical {
            return Err(conflict());
        }
    }
    let row = sqlx::query_as::<
        _,
        (
            String,
            Option<OffsetDateTime>,
            Option<String>,
            String,
        ),
    >(
        "SELECT state,verified_at,storage_etag,object_key FROM evidence_objects WHERE session_id=$1 AND object_id=$2",
    )
    .bind(session_id)
    .bind(body.object_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|error| { tracing::error!(error = %error, "evidence registration database operation failed"); unavailable() })?
    .ok_or_else(conflict)?;
    if !had_existing && !insert_lost {
        let revision: i64 = sqlx::query_scalar(
            "UPDATE sessions SET revision=revision+1,updated_at=now() WHERE id=$1 RETURNING revision",
        )
        .bind(session_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|error| { tracing::error!(error = %error, "evidence registration database operation failed"); unavailable() })?;
        sqlx::query("INSERT INTO outbox(aggregate_id,revision,event_type,payload) VALUES($1,$2,'evidence.upload_registered',jsonb_build_object('session_id',$1::text,'object_id',$3::text,'source_id',$4::text,'segment_index',$5::bigint,'started_at_ms',$6::bigint,'ended_at_ms',$7::bigint,'size_bytes',$8::bigint,'sha256',$9::text))")
            .bind(session_id)
            .bind(revision)
            .bind(body.object_id)
            .bind(&body.source_id)
            .bind(body.segment_index as i64)
            .bind(body.started_at_ms)
            .bind(body.ended_at_ms)
            .bind(body.size_bytes as i64)
            .bind(&body.sha256)
            .execute(&mut *tx)
            .await
            .map_err(|error| { tracing::error!(error = %error, "evidence registration database operation failed"); unavailable() })?;
    }
    tx.commit().await.map_err(|error| {
        tracing::error!(error = %error, "evidence registration database operation failed");
        unavailable()
    })?;
    if row.0 == "verified" {
        let multipart = sqlx::query_as::<_, (String, Option<String>)>(
            "SELECT state,completed_etag FROM evidence_multipart_uploads WHERE session_id=$1 AND object_id=$2",
        )
        .bind(session_id)
        .bind(body.object_id)
        .fetch_optional(&state.db)
        .await
        .map_err(|error| { tracing::error!(error = %error, "evidence registration database operation failed"); unavailable() })?;
        let integrity_verification = integrity_verification_for_verified_object(
            &body.sha256,
            row.2.as_deref(),
            multipart
                .as_ref()
                .map(|(state, etag)| (state.as_str(), etag.as_deref())),
        )?;
        return Ok((
            StatusCode::OK,
            Json(EvidenceUpload {
                object_id: body.object_id,
                state: EvidenceState::Verified,
                integrity_verification: Some(integrity_verification),
                upload_url: None,
                expires_at: None,
                required_headers: Default::default(),
            }),
        ));
    }
    let multipart_active: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM evidence_multipart_uploads WHERE session_id=$1 AND object_id=$2 AND state IN ('active','checking','completing','completed'))",
    )
    .bind(session_id)
    .bind(body.object_id)
    .fetch_one(&state.db)
    .await
    .map_err(|error| { tracing::error!(error = %error, "evidence registration database operation failed"); unavailable() })?;
    if multipart_active {
        return Ok((
            StatusCode::OK,
            Json(EvidenceUpload {
                object_id: body.object_id,
                state: EvidenceState::Uploading,
                integrity_verification: None,
                upload_url: None,
                expires_at: None,
                required_headers: Default::default(),
            }),
        ));
    }
    match query.transport.as_deref() {
        Some("api_relay") if !state.upload_relay.enabled => return Err(not_found()),
        Some("api_relay") => {
            return Ok((
                StatusCode::OK,
                Json(EvidenceUpload {
                    object_id: body.object_id,
                    state: EvidenceState::Uploading,
                    integrity_verification: None,
                    upload_url: None,
                    expires_at: None,
                    required_headers: Default::default(),
                }),
            ));
        }
        None | Some("direct") => {}
        Some(_) => return Err(invalid_request()),
    }
    let sha = hex::decode(&body.sha256).map_err(|_| invalid_request())?;
    let sha_b64 = STANDARD.encode(sha);
    let (ttl, expiry) =
        safe_upload_url_lifetime(session.1, OffsetDateTime::now_utc(), UPLOAD_URL_TTL_SECS)
            .ok_or_else(forbidden)?;
    let signed = state
        .storage
        .client
        .put_object()
        .bucket(&state.storage.bucket)
        .key(&row.3)
        .content_type(&body.content_type)
        .content_md5(&body.content_md5)
        .checksum_sha256(sha_b64.clone())
        .presigned(
            PresigningConfig::expires_in(Duration::from_secs(ttl)).map_err(|error| {
                tracing::error!(error = %error, "evidence registration database operation failed");
                unavailable()
            })?,
        )
        .await
        .map_err(|error| {
            tracing::error!(error = %error, "failed to create signed evidence upload URL");
            unavailable()
        })?;
    let mut required_headers = std::collections::BTreeMap::new();
    required_headers.insert("content-type".to_owned(), body.content_type);
    required_headers.insert("content-md5".to_owned(), body.content_md5);
    required_headers.insert("x-amz-checksum-sha256".to_owned(), sha_b64);
    Ok((
        StatusCode::CREATED,
        Json(EvidenceUpload {
            object_id: body.object_id,
            state: EvidenceState::Uploading,
            integrity_verification: None,
            upload_url: Some(signed.uri().to_string()),
            expires_at: Some(expiry),
            required_headers,
        }),
    ))
}

#[derive(Deserialize)]
struct EvidenceUploadQuery {
    transport: Option<String>,
}

async fn complete_evidence(
    State(state): State<AppState>,
    axum::extract::Path((session_id, object_id)): axum::extract::Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    Json(body): Json<EvidenceCompletionRequest>,
) -> Result<Json<EvidenceReceipt>, ApiError> {
    authorize_object_transfer(&state, session_id, &headers).await?;
    if !valid_sha256(&body.sha256) {
        return Err(invalid_request());
    }
    // Read the immutable upload expectations without holding a database
    // transaction while waiting for the object store.
    let row = sqlx::query_as::<_, (String,String,String,i64,Option<String>,Option<OffsetDateTime>,String)>("SELECT object_key,sha256,content_md5,size_bytes,storage_etag,verified_at,state FROM evidence_objects WHERE session_id=$1 AND object_id=$2")
        .bind(session_id).bind(object_id).fetch_optional(&state.db).await.map_err(|_| unavailable())?.ok_or_else(not_found)?;
    if row.1 != body.sha256 {
        return Err(conflict());
    }
    if let Some(verified_at) = row.5 {
        let multipart = sqlx::query_as::<_, (String, Option<String>)>(
            "SELECT state,completed_etag FROM evidence_multipart_uploads WHERE session_id=$1 AND object_id=$2",
        )
        .bind(session_id)
        .bind(object_id)
        .fetch_optional(&state.db)
        .await
        .map_err(|_| unavailable())?;
        let integrity_verification = integrity_verification_for_verified_object(
            &row.1,
            row.4.as_deref(),
            multipart
                .as_ref()
                .map(|(state, etag)| (state.as_str(), etag.as_deref())),
        )?;
        return Ok(Json(EvidenceReceipt {
            object_id,
            state: EvidenceState::Verified,
            size_bytes: row.3 as u64,
            integrity_verification,
            sha256: row.1,
            verified_at: Some(verified_at.unix_timestamp()),
            media_validation_status: "pending".into(),
            review_status: "pending".into(),
        }));
    }
    if row.6 != "uploading" {
        return Err(conflict());
    }
    let multipart_in_progress: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM evidence_multipart_uploads WHERE session_id=$1 AND object_id=$2 AND state IN ('active','checking','completing','completed'))",
    )
    .bind(session_id)
    .bind(object_id)
    .fetch_one(&state.db)
    .await
    .map_err(|_| unavailable())?;
    if multipart_in_progress {
        return Err(conflict());
    }
    let storage_slot = acquire_storage_slot(&state).await?;
    let head = state
        .storage
        .client
        .head_object()
        .bucket(&state.storage.bucket)
        .key(&row.0)
        .checksum_mode(aws_sdk_s3::types::ChecksumMode::Enabled)
        .send()
        .await
        .map_err(|_| unavailable())?;
    drop(storage_slot);
    let actual_size = head.content_length().unwrap_or(-1);
    let expected_checksum = STANDARD.encode(hex::decode(&row.1).map_err(|_| invalid_request())?);
    // A matching ETag/Content-MD5 is not a substitute for the registered
    // SHA-256: providers may use multipart or opaque ETags, and MD5 only
    // confirms a weaker digest. Fail closed if the store cannot return the
    // SHA-256 checksum that was attached to the signed PUT request.
    if !direct_upload_integrity_matches(
        actual_size,
        row.3,
        head.checksum_sha256(),
        &expected_checksum,
    ) {
        return Err(integrity_error());
    }
    let etag = head.e_tag().unwrap_or_default().to_owned();
    // Reacquire the row lock after provider verification and fence against
    // retries or a multipart upload replacing the direct-upload object key.
    let mut tx = state.db.begin().await.map_err(|_| unavailable())?;
    let current: (String, String, Option<OffsetDateTime>, Option<String>) = sqlx::query_as(
        "SELECT state,object_key,verified_at,storage_etag FROM evidence_objects WHERE session_id=$1 AND object_id=$2 FOR UPDATE",
    )
    .bind(session_id)
    .bind(object_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    if current.0 == "verified" {
        let multipart = sqlx::query_as::<_, (String, Option<String>)>(
            "SELECT state,completed_etag FROM evidence_multipart_uploads WHERE session_id=$1 AND object_id=$2",
        )
        .bind(session_id)
        .bind(object_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| unavailable())?;
        let integrity_verification = integrity_verification_for_verified_object(
            &row.1,
            current.3.as_deref(),
            multipart
                .as_ref()
                .map(|(state, etag)| (state.as_str(), etag.as_deref())),
        )?;
        tx.commit().await.map_err(|_| unavailable())?;
        return Ok(Json(EvidenceReceipt {
            object_id,
            state: EvidenceState::Verified,
            size_bytes: row.3 as u64,
            integrity_verification,
            sha256: row.1,
            verified_at: current.2.map(|at| at.unix_timestamp()),
            media_validation_status: "pending".into(),
            review_status: "pending".into(),
        }));
    }
    if current.0 != "uploading" || current.1 != row.0 {
        return Err(conflict());
    }
    let multipart_in_progress: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM evidence_multipart_uploads WHERE session_id=$1 AND object_id=$2 AND state IN ('active','checking','completing','completed'))",
    )
    .bind(session_id)
    .bind(object_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    if multipart_in_progress {
        return Err(conflict());
    }
    let session = sqlx::query_as::<_, (String, OffsetDateTime)>(
        "SELECT status,upload_deadline FROM sessions WHERE id=$1 FOR UPDATE",
    )
    .bind(session_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| unavailable())?
    .ok_or_else(unauthorized)?;
    if session.0 == "revoked" || session.1 <= OffsetDateTime::now_utc() {
        return Err(forbidden());
    }
    let updated: Option<OffsetDateTime> = sqlx::query_scalar("UPDATE evidence_objects SET state='verified',stored_size_bytes=$3,storage_etag=$4,verified_at=now(),updated_at=now() WHERE session_id=$1 AND object_id=$2 AND state='uploading' AND object_key=$5 RETURNING verified_at")
        .bind(session_id).bind(object_id).bind(actual_size).bind(&etag).bind(&row.0).fetch_optional(&mut *tx).await.map_err(|_| unavailable())?;
    if let Some(at) = updated {
        let revision: i64 = sqlx::query_scalar("UPDATE sessions SET revision=revision+1,status=CASE WHEN status='admitted' OR status='recording' THEN 'uploading' ELSE status END,updated_at=now() WHERE id=$1 RETURNING revision")
            .bind(session_id).fetch_one(&mut *tx).await.map_err(|_| unavailable())?;
        sqlx::query("INSERT INTO outbox(aggregate_id,revision,event_type,payload) VALUES($1,$2,'evidence.verified',jsonb_build_object('session_id',$1::text,'object_id',$3::text,'size_bytes',$4::bigint,'sha256',$5::text,'integrity_verification',jsonb_build_object('object_size','provider_verified','storage_checksum',jsonb_build_object('method','provider_sha256_full_object','value',$5::text),'whole_object_sha256','provider_verified')))" )
            .bind(session_id).bind(revision).bind(object_id).bind(actual_size).bind(&row.1).execute(&mut *tx).await.map_err(|_| unavailable())?;
        tx.commit().await.map_err(|_| unavailable())?;
        return Ok(Json(EvidenceReceipt {
            object_id,
            state: EvidenceState::Verified,
            size_bytes: actual_size as u64,
            integrity_verification: EvidenceIntegrityVerification::direct_provider_sha256(
                row.1.clone(),
            ),
            sha256: row.1,
            verified_at: Some(at.unix_timestamp()),
            media_validation_status: "pending".into(),
            review_status: "pending".into(),
        }));
    }
    tx.rollback().await.map_err(|_| unavailable())?;
    let (verified, storage_etag): (OffsetDateTime, Option<String>) = sqlx::query_as("SELECT verified_at,storage_etag FROM evidence_objects WHERE session_id=$1 AND object_id=$2 AND state='verified'").bind(session_id).bind(object_id).fetch_one(&state.db).await.map_err(|_| unavailable())?;
    let multipart = sqlx::query_as::<_, (String, Option<String>)>(
        "SELECT state,completed_etag FROM evidence_multipart_uploads WHERE session_id=$1 AND object_id=$2",
    )
    .bind(session_id)
    .bind(object_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|_| unavailable())?;
    let integrity_verification = integrity_verification_for_verified_object(
        &row.1,
        storage_etag.as_deref(),
        multipart
            .as_ref()
            .map(|(state, etag)| (state.as_str(), etag.as_deref())),
    )?;
    Ok(Json(EvidenceReceipt {
        object_id,
        state: EvidenceState::Verified,
        size_bytes: row.3 as u64,
        integrity_verification,
        sha256: row.1,
        verified_at: Some(verified.unix_timestamp()),
        media_validation_status: "pending".into(),
        review_status: "pending".into(),
    }))
}

// A delegated token may register and confirm media but cannot write events,
// access live viewing, issue consent, or complete a manifest.
async fn authorize_object_transfer(
    state: &AppState,
    session_id: Uuid,
    headers: &HeaderMap,
) -> Result<(), ApiError> {
    let Some(encoded) = headers
        .get(AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer transfer."))
    else {
        return authorize_evidence_write(state, session_id, headers).await;
    };
    let secret = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| unauthorized())?;
    let hash = hex::encode(Sha256::digest(
        [state.credential_key.as_slice(), &secret].concat(),
    ));
    let expected=sqlx::query_scalar::<_,String>("SELECT transfer_hash FROM sessions WHERE id=$1 AND status<>'revoked' AND upload_deadline>now() AND transfer_hash IS NOT NULL AND 'evidence:write'=ANY(scopes)")
       .bind(session_id).fetch_optional(&state.db).await.map_err(|_|unavailable())?.ok_or_else(unauthorized)?;
    if !constant_time_equal(hash.as_bytes(), expected.as_bytes()) {
        return Err(unauthorized());
    }
    Ok(())
}

async fn authorize_evidence_write(
    state: &AppState,
    session_id: Uuid,
    headers: &HeaderMap,
) -> Result<(), ApiError> {
    authorize_session(state, session_id, headers).await?;
    let scopes: Vec<String> =
        sqlx::query_scalar("SELECT scopes FROM sessions WHERE id=$1 AND status <> 'revoked'")
            .bind(session_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|error| {
                tracing::error!(error = %error, "evidence write authorization lookup failed");
                unavailable()
            })?
            .ok_or_else(unauthorized)?;
    if scopes.iter().any(|scope| scope == "evidence:write") {
        Ok(())
    } else {
        Err(forbidden())
    }
}

async fn complete_manifest(
    State(state): State<AppState>,
    axum::extract::Path(session_id): axum::extract::Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<SessionManifestRequest>,
) -> Result<(StatusCode, Json<SessionManifestReceipt>), ApiError> {
    authorize_evidence_write(&state, session_id, &headers).await?;
    if body.expected_object_ids.len() > 100_000
        || body.coverage.is_empty()
        || body.coverage.len() > 100_000
        || body.final_event_sequence < 0
    {
        return Err(invalid_request());
    }
    let mut expected_ids = body.expected_object_ids.clone();
    expected_ids.sort_unstable();
    if expected_ids.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(invalid_request());
    }
    let mut coverage = body.coverage.clone();
    for range in &coverage {
        if range.source_id.is_empty()
            || range.source_id.len() > 128
            || range.started_at_ms <= 0
            || range.ended_at_ms <= range.started_at_ms
        {
            return Err(invalid_request());
        }
    }
    coverage.sort_by_key(|range| {
        (
            range.source_id.clone(),
            range.started_at_ms,
            range.ended_at_ms,
            format!("{:?}", range.state),
        )
    });
    let canonical = serde_json::to_vec(&serde_json::json!({
        "manifest_id": body.manifest_id,
        "expected_object_ids": expected_ids,
        "coverage": coverage,
        "final_event_sequence": body.final_event_sequence
    }))
    .map_err(|_| invalid_request())?;
    let digest = hex::encode(Sha256::digest(canonical));
    let coverage_json = serde_json::to_value(&body.coverage).map_err(|_| invalid_request())?;
    let mut tx = state.db.begin().await.map_err(|_| unavailable())?;
    let session = sqlx::query_as::<_, (String,i64,String,String,String,String,Uuid,i32,i64,i64,i64)>("SELECT status,last_sequence,capture_status,storage_status,media_validation_status,review_status,collection_id,capture_policy_version,extract(epoch from recording_deadline)::bigint,extract(epoch from upload_deadline)::bigint,extract(epoch from retention_deadline)::bigint FROM sessions WHERE id=$1 FOR UPDATE")
        .bind(session_id).fetch_optional(&mut *tx).await.map_err(|_| unavailable())?.ok_or_else(unauthorized)?;
    let prior = sqlx::query_as::<_, (Uuid,i32,String,i64)>("SELECT manifest_id,cardinality(object_ids),sha256,extract(epoch from completed_at)::bigint FROM session_manifests WHERE session_id=$1")
        .bind(session_id).fetch_optional(&mut *tx).await.map_err(|_| unavailable())?;
    if let Some((manifest_id, object_count, old_digest, completed_at)) = prior {
        if manifest_id != body.manifest_id || old_digest != digest {
            return Err(conflict());
        }
        tx.commit().await.map_err(|_| unavailable())?;
        return Ok((
            StatusCode::OK,
            Json(SessionManifestReceipt {
                manifest_id,
                object_count: object_count as u32,
                manifest_sha256: digest,
                capture_status: session.2,
                storage_status: session.3,
                media_validation_status: session.4,
                review_status: session.5,
                completed_at,
            }),
        ));
    }
    if session.0 == "revoked" || session.3 == "complete" || session.1 != body.final_event_sequence {
        return Err(conflict());
    }
    let objects = sqlx::query_as::<_, (Uuid,String,String,i64,i64)>("SELECT object_id,state,source_id,started_at_ms,ended_at_ms FROM evidence_objects WHERE session_id=$1 ORDER BY object_id")
        .bind(session_id).fetch_all(&mut *tx).await.map_err(|_| unavailable())?;
    let actual_ids: Vec<Uuid> = objects.iter().map(|(id, _, _, _, _)| *id).collect();
    if actual_ids != expected_ids {
        return Err(conflict());
    }
    if objects
        .iter()
        .any(|(_, status, _, _, _)| status != "verified")
    {
        return Err(conflict());
    }
    let mut intervals_by_source = BTreeMap::<String, Vec<(i64, i64)>>::new();
    for (_, _, source_id, started_at_ms, ended_at_ms) in &objects {
        intervals_by_source
            .entry(source_id.clone())
            .or_default()
            .push((*started_at_ms, *ended_at_ms));
    }
    if !matches_recorded_intervals(intervals_by_source, &coverage) {
        return Err(conflict());
    }

    // The submitted manifest must retain every durable gap/unavailable event.
    // Captured intervals are independently reconciled against registered
    // objects below, so event history cannot invent stored evidence.
    let event_rows = sqlx::query_as::<_, (String, serde_json::Value)>(
        "SELECT event_type,payload FROM session_events
         WHERE session_id=$1 AND event_type IN
           ('capture.coverage_gap','capture.source_failure','capture.source_unavailable','capture.source_state','capture.interrupted')
         ORDER BY sequence LIMIT 100001",
    )
    .bind(session_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    if event_rows.len() > 100_000 {
        return Err(conflict());
    }
    let event_coverage = event_rows
        .iter()
        .map(|(kind, payload)| coverage_range_from_event(kind, payload))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| conflict())?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let submitted_non_captured = coverage
        .iter()
        .filter(|range| range.state != CoverageState::Captured)
        .cloned()
        .collect::<Vec<_>>();
    if !same_coverage_ranges(submitted_non_captured, event_coverage) {
        return Err(conflict());
    }
    let object_ids: Vec<Uuid> = expected_ids.clone();
    sqlx::query("INSERT INTO session_manifests(session_id,manifest_id,object_ids,coverage,final_event_sequence,sha256,duration_ms) VALUES($1,$2,$3,$4,$5,$6,$7)")
        .bind(session_id).bind(body.manifest_id).bind(&object_ids).bind(&coverage_json).bind(body.final_event_sequence).bind(&digest).bind(coverage.iter().map(|c|c.ended_at_ms).max()).execute(&mut *tx).await.map_err(|_| conflict())?;
    let revision: i64 = sqlx::query_scalar("UPDATE sessions SET status='completed',capture_status='complete',storage_status='complete',revision=revision+1,updated_at=now() WHERE id=$1 RETURNING revision")
        .bind(session_id).fetch_one(&mut *tx).await.map_err(|_| unavailable())?;
    // Recovery can scan many intervals. Stage it before the first outbox
    // insert serializes this collection. Workers cannot see jobs until commit.
    let profile = recovery::stage(&mut tx, session_id).await?;
    sqlx::query("INSERT INTO analysis_jobs(id,session_id,collection_id,profile_version) VALUES($1,$2,$3,$4) ON CONFLICT(session_id,profile_version) DO NOTHING")
        .bind(Uuid::new_v4()).bind(session_id).bind(session.6).bind(profile).execute(&mut *tx).await.map_err(|_| unavailable())?;
    let change = media_validation::prepare_status(&mut tx, session_id, &session.4)
        .await
        .map_err(|_| unavailable())?;
    sqlx::query("INSERT INTO outbox(aggregate_id,revision,event_type,payload) VALUES($1,$2,'session.storage_completed',jsonb_build_object('session_id',$1::text,'manifest_id',$3::text,'manifest_sha256',$4::text,'object_count',$5::integer,'final_event_sequence',$6::bigint,'coverage',$7::jsonb,'media_validation_status','pending','review_status','pending'))")
        .bind(session_id).bind(revision).bind(body.manifest_id).bind(&digest).bind(object_ids.len() as i32).bind(body.final_event_sequence).bind(coverage_json).execute(&mut *tx).await.map_err(|_| unavailable())?;
    let validation_status = if let Some(change) = change {
        let status = change.desired.to_owned();
        change.publish(&mut tx).await.map_err(|_| unavailable())?;
        status
    } else {
        session.4
    };
    tx.commit().await.map_err(|_| unavailable())?;
    Ok((
        StatusCode::CREATED,
        Json(SessionManifestReceipt {
            manifest_id: body.manifest_id,
            object_count: object_ids.len() as u32,
            manifest_sha256: digest,
            capture_status: "complete".into(),
            storage_status: "complete".into(),
            media_validation_status: validation_status,
            review_status: session.5,
            completed_at: OffsetDateTime::now_utc().unix_timestamp(),
        }),
    ))
}

// Equality of the two unions proves coverage in both directions. Never merge
// overlapping stored objects: those are a recording conflict. The manifest can
// legitimately describe adjacent fragments with one continuous captured range.
fn matches_recorded_intervals(
    mut stored: BTreeMap<String, Vec<(i64, i64)>>,
    coverage: &[CoverageRange],
) -> bool {
    for intervals in stored.values_mut() {
        if !intervals_are_non_overlapping(intervals) {
            return false;
        }
        coalesce_sorted(intervals);
    }
    let mut captured = BTreeMap::<String, Vec<(i64, i64)>>::new();
    for range in coverage {
        if range.state == CoverageState::Captured {
            captured
                .entry(range.source_id.clone())
                .or_default()
                .push((range.started_at_ms, range.ended_at_ms));
        } else if let Some(spans) = stored.get(&range.source_id) {
            let first = spans.partition_point(|&(_, end)| end <= range.started_at_ms);
            if spans
                .get(first)
                .is_some_and(|&(start, _)| start < range.ended_at_ms)
            {
                return false;
            }
        }
    }
    for intervals in captured.values_mut() {
        intervals.sort_unstable();
        coalesce_sorted(intervals);
    }
    stored == captured
}

fn coalesce_sorted(spans: &mut Vec<(i64, i64)>) {
    spans.dedup_by(|later, earlier| {
        if later.0 > earlier.1 {
            return false;
        }
        earlier.1 = earlier.1.max(later.1);
        true
    });
}

fn intervals_are_non_overlapping(intervals: &mut [(i64, i64)]) -> bool {
    intervals.sort_unstable_by_key(|interval| interval.0);
    intervals.windows(2).all(|pair| pair[0].1 <= pair[1].0)
}

fn coverage_range_from_event(
    event_type: &str,
    payload: &serde_json::Value,
) -> Result<Option<CoverageRange>, ()> {
    let state = match event_type {
        "capture.coverage_gap" => CoverageState::Gap,
        "capture.source_failure" | "capture.source_unavailable" => CoverageState::Unavailable,
        "capture.source_state" => match payload
            .get("coverageState")
            .or_else(|| payload.get("state"))
            .and_then(serde_json::Value::as_str)
        {
            Some("gap") => CoverageState::Gap,
            Some("unavailable") => CoverageState::Unavailable,
            _ => return Err(()),
        },
        "capture.interrupted" => {
            if payload.get("intervalKnown") == Some(&serde_json::Value::Bool(false))
                && payload.get("sourceId").is_none()
            {
                return Ok(None);
            }
            match payload.get("state").and_then(serde_json::Value::as_str) {
                Some("unavailable") | Some("salvaged_with_unavailable_tail") => {
                    CoverageState::Unavailable
                }
                _ => return Err(()),
            }
        }
        _ => return Ok(None),
    };
    let source_id = payload
        .get("sourceId")
        .and_then(serde_json::Value::as_str)
        .filter(|source| !source.is_empty() && source.len() <= 128)
        .ok_or(())?;
    let started_at_ms = payload
        .get("startedAtMs")
        .and_then(serde_json::Value::as_i64)
        .filter(|time| *time > 0)
        .ok_or(())?;
    let ended_at_ms = payload
        .get("endedAtMs")
        .and_then(serde_json::Value::as_i64)
        .filter(|time| *time > started_at_ms)
        .ok_or(())?;
    Ok(Some(CoverageRange {
        source_id: source_id.to_owned(),
        started_at_ms,
        ended_at_ms,
        state,
    }))
}

fn coverage_state_order(state: &CoverageState) -> u8 {
    match state {
        CoverageState::Captured => 0,
        CoverageState::Pending => 1,
        CoverageState::Gap => 2,
        CoverageState::Unavailable => 3,
    }
}

fn same_coverage_ranges(mut left: Vec<CoverageRange>, mut right: Vec<CoverageRange>) -> bool {
    let order = |range: &CoverageRange| {
        (
            range.source_id.clone(),
            range.started_at_ms,
            range.ended_at_ms,
            coverage_state_order(&range.state),
        )
    };
    left.sort_by_key(order);
    right.sort_by_key(order);
    left == right
}

fn validate_evidence(body: &EvidenceRegistration) -> Result<(), ApiError> {
    if body.source_id.is_empty()
        || body.source_id.len() > 128
        || body.segment_index > i64::MAX as u64
        || body.started_at_ms <= 0
        || body.ended_at_ms <= body.started_at_ms
        || body.size_bytes == 0
        || body.size_bytes > MAX_EVIDENCE_BYTES
        || !valid_sha256(&body.sha256)
        || body.content_type.len() > 128
    {
        return Err(invalid_request());
    }
    if let Some(profile) = &body.media_profile {
        if profile != proctoring_contracts::fmp4::PROFILE
            || !matches!(body.content_type.as_str(), "video/mp4" | "audio/mp4")
            || body.size_bytes > proctoring_contracts::fmp4::MAX_OBJECT_BYTES as u64
            || body.ended_at_ms - body.started_at_ms
                > proctoring_contracts::fmp4::MAX_OBJECT_DURATION_MS
        {
            return Err(invalid_request());
        }
    }
    let md5 = STANDARD
        .decode(&body.content_md5)
        .map_err(|_| invalid_request())?;
    if md5.len() != 16
        || !matches!(
            body.content_type.as_str(),
            "video/mp4" | "audio/mp4" | "application/json" | "application/octet-stream"
        )
    {
        return Err(invalid_request());
    }
    Ok(())
}

fn direct_upload_integrity_matches(
    actual_size: i64,
    expected_size: i64,
    actual_sha256: Option<&str>,
    expected_sha256: &str,
) -> bool {
    actual_size == expected_size && actual_sha256 == Some(expected_sha256)
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
async fn revoke_session(
    State(state): State<AppState>,
    axum::extract::Path(session_id): axum::extract::Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<RevokeRequest>,
) -> Result<StatusCode, ApiError> {
    if body.reason.trim().is_empty() || body.reason.len() > 256 {
        return Err(invalid_request());
    }
    let claims = request_claims(&state, &headers).await?;
    let grants = state.oidc.proctoring_entitlements(&claims)?;
    let collection_id: Uuid = sqlx::query_scalar("SELECT collection_id FROM sessions WHERE id=$1")
        .bind(session_id)
        .fetch_optional(&state.db)
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(forbidden)?;
    let allowed = grants.iter().any(|grant| {
        entitlement_grants_session(grant, session_id, collection_id, "session:revoke")
    });
    if !allowed {
        return Err(forbidden());
    }
    let mut tx = state.db.begin().await.map_err(|_| unavailable())?;
    let revision: Option<i64> = sqlx::query_scalar("UPDATE sessions SET status='revoked',revision=revision+1,updated_at=now() WHERE id=$1 AND status <> 'revoked' RETURNING revision")
        .bind(session_id).fetch_optional(&mut *tx).await.map_err(|_| unavailable())?;
    if let Some(revision) = revision {
        sqlx::query("UPDATE analysis_jobs SET state='dead_letter',worker_id=NULL,lease_expires_at=NULL,last_error_code='revoked',updated_at=now() WHERE session_id=$1 AND state IN ('queued','leased','retry')")
            .bind(session_id).execute(&mut *tx).await.map_err(|_|unavailable())?;
        sqlx::query("DELETE FROM analysis_task_credentials c USING analysis_jobs j WHERE c.job_id=j.id AND j.session_id=$1")
            .bind(session_id).execute(&mut *tx).await.map_err(|_|unavailable())?;
        sqlx::query("INSERT INTO outbox(aggregate_id,revision,event_type,payload) VALUES($1,$2,'session.revoked',jsonb_build_object('session_id',$1::text,'reason',$3::text,'actor',$4::text))")
            .bind(session_id).bind(revision).bind(body.reason.trim()).bind(&claims.sub).execute(&mut *tx).await.map_err(|_| unavailable())?;
    }
    tx.commit().await.map_err(|_| unavailable())?;
    if let Err(error) = state.live_view.revoke_session(session_id).await {
        tracing::warn!(%session_id, %error, "live-view revocation deferred to the lease reaper");
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LiveLeaseRequest {
    lease_id: Uuid,
}

fn live_view_api_error(error: LiveViewError) -> ApiError {
    match error {
        LiveViewError::Forbidden => forbidden(),
        LiveViewError::SessionUnavailable
        | LiveViewError::PublisherAlreadyActive
        | LiveViewError::NoActiveViewers
        | LiveViewError::LeaseIdConflict
        | LiveViewError::LeaseInactive => conflict(),
        LiveViewError::ViewerLimitReached => ApiError {
            code: "too_many_requests",
            message: "The session already has the maximum number of live viewers",
        },
        LiveViewError::LiveKitUnavailable
        | LiveViewError::Database
        | LiveViewError::InvalidConfiguration => unavailable(),
    }
}

async fn live_viewer_authorization(
    state: &AppState,
    session_id: Uuid,
    headers: &HeaderMap,
) -> Result<ViewerAuthorization, ApiError> {
    let claims = request_claims(state, headers).await?;
    let grants = state.oidc.proctoring_entitlements(&claims)?;
    let grant = grants
        .iter()
        .find(|grant| {
            grant.kind == "reviewer"
                && grant.scopes.iter().any(|scope| scope == "live:view")
                && (grant.session_id == Some(session_id) || grant.session_id.is_none())
        })
        .ok_or_else(forbidden)?;
    let authorized_session_id = grant.session_id;
    let authorized_collection_id = grant.collection_id;
    Ok(ViewerAuthorization {
        subject: claims.sub,
        authorized_session_id,
        authorized_collection_id,
        token_expires_at: claims.exp as i64,
    })
}

async fn acquire_live_viewer(
    State(state): State<AppState>,
    axum::extract::Path(session_id): axum::extract::Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<LiveLeaseRequest>,
) -> Result<Json<LiveLeaseGrant>, ApiError> {
    let authorization = live_viewer_authorization(&state, session_id, &headers).await?;
    let started = std::time::Instant::now();
    let result = state
        .live_view
        .acquire_viewer(session_id, body.lease_id, &authorization)
        .await;
    metrics::observe_live_lease_grant(
        "viewer",
        if result.is_ok() { "success" } else { "error" },
        started.elapsed().as_secs_f64(),
    );
    result.map(Json).map_err(live_view_api_error)
}

async fn renew_live_viewer(
    State(state): State<AppState>,
    axum::extract::Path((session_id, lease_id)): axum::extract::Path<(Uuid, Uuid)>,
    headers: HeaderMap,
) -> Result<Json<LiveLeaseGrant>, ApiError> {
    let authorization = live_viewer_authorization(&state, session_id, &headers).await?;
    state
        .live_view
        .renew_viewer(session_id, lease_id, &authorization)
        .await
        .map(Json)
        .map_err(live_view_api_error)
}

async fn live_publisher_requested(
    State(state): State<AppState>,
    axum::extract::Path(session_id): axum::extract::Path<Uuid>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    authorize_session(&state, session_id, &headers).await?;
    let scopes: Vec<String> = sqlx::query_scalar("SELECT scopes FROM sessions WHERE id=$1")
        .bind(session_id)
        .fetch_one(&state.db)
        .await
        .map_err(|_| unavailable())?;
    if !scopes.iter().any(|scope| scope == "live:publish") {
        return Err(forbidden());
    }
    let requested = state
        .live_view
        .publisher_requested(session_id)
        .await
        .map_err(live_view_api_error)?;
    Ok(([(CACHE_CONTROL, "no-store")], Json(requested)))
}

async fn acquire_live_publisher(
    State(state): State<AppState>,
    axum::extract::Path(session_id): axum::extract::Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<LiveLeaseRequest>,
) -> Result<Json<LiveLeaseGrant>, ApiError> {
    authorize_session(&state, session_id, &headers).await?;
    let (subject, scopes): (String, Vec<String>) =
        sqlx::query_as("SELECT subject,scopes FROM sessions WHERE id=$1")
            .bind(session_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|_| unavailable())?
            .ok_or_else(unauthorized)?;
    if !scopes.iter().any(|scope| scope == "live:publish") {
        return Err(forbidden());
    }
    let started = std::time::Instant::now();
    let result = state
        .live_view
        .acquire_publisher(session_id, body.lease_id, &subject)
        .await;
    metrics::increment_live_publisher_grant(if result.is_ok() { "success" } else { "error" });
    metrics::observe_live_lease_grant(
        "publisher",
        if result.is_ok() { "success" } else { "error" },
        started.elapsed().as_secs_f64(),
    );
    result.map(Json).map_err(live_view_api_error)
}

async fn renew_live_publisher(
    State(state): State<AppState>,
    axum::extract::Path((session_id, lease_id)): axum::extract::Path<(Uuid, Uuid)>,
    headers: HeaderMap,
) -> Result<Json<LiveLeaseGrant>, ApiError> {
    authorize_session(&state, session_id, &headers).await?;
    let (subject, scopes): (String, Vec<String>) =
        sqlx::query_as("SELECT subject,scopes FROM sessions WHERE id=$1")
            .bind(session_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|_| unavailable())?
            .ok_or_else(unauthorized)?;
    if !scopes.iter().any(|scope| scope == "live:publish") {
        return Err(forbidden());
    }
    state
        .live_view
        .renew_publisher(session_id, lease_id, &subject)
        .await
        .map(Json)
        .map_err(live_view_api_error)
}

async fn release_live_publisher(
    State(state): State<AppState>,
    axum::extract::Path((session_id, lease_id)): axum::extract::Path<(Uuid, Uuid)>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    authorize_session(&state, session_id, &headers).await?;
    let scopes: Vec<String> = sqlx::query_scalar("SELECT scopes FROM sessions WHERE id=$1")
        .bind(session_id)
        .fetch_optional(&state.db)
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(unauthorized)?;
    if !scopes.iter().any(|scope| scope == "live:publish") {
        return Err(forbidden());
    }
    let belongs_to_session: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM live_view_leases WHERE session_id=$1 AND lease_id=$2 AND role='publisher')",
    )
    .bind(session_id)
    .bind(lease_id)
    .fetch_one(&state.db)
    .await
    .map_err(|_| unavailable())?;
    if !belongs_to_session {
        return Err(forbidden());
    }
    state
        .live_view
        .release_lease(lease_id)
        .await
        .map_err(live_view_api_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn release_live_viewer(
    State(state): State<AppState>,
    axum::extract::Path((session_id, lease_id)): axum::extract::Path<(Uuid, Uuid)>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    live_viewer_authorization(&state, session_id, &headers).await?;
    let is_viewer: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM live_view_leases WHERE session_id=$1 AND lease_id=$2 AND role='viewer')",
    )
    .bind(session_id)
    .bind(lease_id)
    .fetch_one(&state.db)
    .await
    .map_err(|_| unavailable())?;
    if !is_viewer {
        return Err(forbidden());
    }
    state
        .live_view
        .release_lease(lease_id)
        .await
        .map_err(live_view_api_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn authorized_review_session(
    state: &AppState,
    session_id: Uuid,
    headers: &HeaderMap,
    required_scope: &str,
) -> Result<(String, Uuid, i64, i64, i64), ApiError> {
    let claims = request_claims(state, headers).await?;
    let grants = state.oidc.proctoring_entitlements(&claims)?;
    let session = sqlx::query_as::<_, (Uuid, String, String, i64, i64)>(
        "SELECT s.collection_id,s.status,s.storage_status,GREATEST(COALESCE((SELECT duration_ms FROM session_manifests m WHERE m.session_id=s.id),0),COALESCE((SELECT max(e.ended_at_ms) FROM evidence_objects e WHERE e.session_id=s.id),0)),extract(epoch from s.retention_deadline)::bigint FROM sessions s WHERE s.id=$1",
    )
    .bind(session_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|_| unavailable())?
    .ok_or_else(session_not_found)?;
    let allowed = review_access_allowed(&grants, session_id, session.0, required_scope);
    // A revoked recording must close an active player, not trigger the
    // temporary "not ready" behavior used for unstarted sessions.
    if !allowed || session.1 == "revoked" {
        return Err(forbidden());
    }
    if !review_session_status_allowed(&session.1) {
        return Err(conflict());
    }
    if session.4 <= OffsetDateTime::now_utc().unix_timestamp() {
        return Err(forbidden());
    }
    Ok((
        claims.sub,
        session.0,
        session.3,
        claims.exp as i64,
        session.4,
    ))
}

fn review_session_status_allowed(status: &str) -> bool {
    matches!(status, "recording" | "uploading" | "completed")
}

#[derive(Deserialize)]
struct PlaybackQuery {
    after_object_id: Option<Uuid>,
    limit: Option<i64>,
}

async fn playback_page(
    State(state): State<AppState>,
    axum::extract::Path(session_id): axum::extract::Path<Uuid>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<PlaybackQuery>,
) -> Result<Json<PlaybackPage>, ApiError> {
    let (actor, _, _, token_expiry, retention_deadline) =
        authorized_review_session(&state, session_id, &headers, "review:annotation:read").await?;
    media_page(
        &state,
        session_id,
        query,
        &actor,
        token_expiry,
        retention_deadline,
        MediaScope::Review,
    )
    .await
    .map(|(page, _)| Json(page))
}

enum MediaScope {
    Review,
    Audio,
    Recovery(Uuid),
    Window(i64, i64, Option<String>),
}

async fn media_page(
    state: &AppState,
    session_id: Uuid,
    query: PlaybackQuery,
    actor: &str,
    token_expiry: i64,
    retention_deadline: i64,
    scope: MediaScope,
) -> Result<(PlaybackPage, std::collections::HashMap<Uuid, i64>), ApiError> {
    let after = query.after_object_id.unwrap_or(Uuid::nil());
    let (start, end, source) = match &scope {
        MediaScope::Window(start, end, source) => (Some(*start), Some(*end), source.as_deref()),
        _ => (None, None, None),
    };
    let limit = query
        .limit
        .unwrap_or(100)
        .clamp(1, if start.is_some() { 500 } else { 100 });
    let (audio, object, action) = match scope {
        MediaScope::Window(..) => (false, None, "review.window_issued"),
        MediaScope::Review => (false, None, "review.playback_urls_issued"),
        MediaScope::Audio => (true, None, "analysis.audio_urls_issued"),
        MediaScope::Recovery(object) => (false, Some(object), "analysis.recovery_url_issued"),
    };
    let rows = sqlx::query_as::<
        _,
        (
            Uuid,
            String,
            i64,
            i64,
            i64,
            i64,
            String,
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<i64>,
        ),
    >(
        "SELECT e.object_id,e.source_id,e.segment_index,e.started_at_ms,e.ended_at_ms,e.stored_size_bytes,e.content_type,e.sha256,e.media_validation_status,e.object_key,e.storage_etag,m.state,m.completed_etag,e.media_profile,e.initialization_bytes FROM evidence_objects e LEFT JOIN evidence_multipart_uploads m ON m.session_id=e.session_id AND m.object_id=e.object_id WHERE e.session_id=$1 AND e.state='verified' AND e.object_id>$2
        AND (NOT $4 OR (e.content_type LIKE 'audio/%' AND (e.source_id LIKE 'microphone:%' OR e.source_id LIKE 'audio:%' OR e.source_id LIKE 'systemAudio:%')))
        AND ($5::uuid IS NULL OR (e.object_id=$5 AND e.media_validation_status='valid' AND e.content_type='video/mp4'))
        AND ($6::bigint IS NULL OR (e.media_profile='fmp4-v1' AND e.started_at_ms >= $6-30000 AND e.started_at_ms<$7 AND e.ended_at_ms>$6 AND ($8::text IS NULL OR e.source_id=$8)))
        ORDER BY e.object_id LIMIT $3",
    )
    .bind(session_id)
    .bind(after)
    .bind(limit + 1)
    .bind(audio).bind(object).bind(start).bind(end).bind(source)
    .fetch_all(&state.db)
    .await
    .map_err(|_| unavailable())?;
    let has_more = rows.len() as i64 > limit;
    // Review windows cannot paginate. Avoid signing hundreds of URLs that
    // the caller will discard before retrying with a smaller time range.
    if start.is_some() && has_more {
        return Err(review::too_dense());
    }
    let rows: Vec<_> = rows.into_iter().take(limit as usize).collect();
    let next_object_id = if has_more {
        rows.last().map(|row| row.0)
    } else {
        None
    };
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let mut items = Vec::with_capacity(rows.len());
    let mut init = std::collections::HashMap::new();
    for (
        object_id,
        source_id,
        segment_index,
        started_at_ms,
        ended_at_ms,
        size_bytes,
        content_type,
        sha256,
        media_validation_status,
        object_key,
        storage_etag,
        multipart_state,
        multipart_etag,
        media_profile,
        initialization_bytes,
    ) in rows
    {
        let multipart = match (multipart_state.as_deref(), multipart_etag.as_deref()) {
            (None, None) => None,
            (Some(state), etag) => Some((state, etag)),
            (None, Some(etag)) => Some(("invalid", Some(etag))),
        };
        let integrity_verification = integrity_verification_for_verified_object(
            &sha256,
            storage_etag.as_deref(),
            multipart,
        )?;
        let (url, expires_at) = if media_validation_status == "valid" {
            let (expires_at, ttl) =
                playback_url_expiry(now, token_expiry, retention_deadline).ok_or_else(forbidden)?;
            let signed = state
                .storage
                .client
                .get_object()
                .bucket(&state.storage.bucket)
                .key(object_key)
                .presigned(
                    PresigningConfig::expires_in(Duration::from_secs(ttl))
                        .map_err(|_| unavailable())?,
                )
                .await
                .map_err(|_| unavailable())?;
            (Some(signed.uri().to_string()), Some(expires_at))
        } else {
            // Preserve the object and its validation state in the review
            // timeline, but never expose bytes before the validator approves
            // them or after it marks them invalid/unavailable.
            (None, None)
        };
        if start.is_some()
            && let Some(bytes) = initialization_bytes
        {
            init.insert(object_id, bytes);
        }
        items.push(PlaybackItem {
            object_id,
            source_id,
            segment_index,
            started_at_ms,
            ended_at_ms,
            size_bytes,
            content_type,
            media_profile,
            sha256,
            integrity_verification,
            media_validation_status,
            url,
            expires_at,
        });
    }
    let object_ids: Vec<Uuid> = items.iter().map(|item| item.object_id).collect();
    record_audit(
        &state.db,
        session_id,
        &actor,
        action,
        serde_json::json!({ "object_ids": object_ids }),
    )
    .await?;
    Ok((
        PlaybackPage {
            items,
            next_object_id,
        },
        init,
    ))
}

#[derive(Deserialize)]
struct CoverageQuery {
    after_index: Option<i64>,
    limit: Option<i64>,
}

async fn coverage_page(
    State(state): State<AppState>,
    axum::extract::Path(session_id): axum::extract::Path<Uuid>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<CoverageQuery>,
) -> Result<Json<CoveragePage>, ApiError> {
    let (actor, _, _, _, _) =
        authorized_review_session(&state, session_id, &headers, "review:read").await?;
    let after = query.after_index.unwrap_or(0);
    if after < 0 {
        return Err(invalid_request());
    }
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    let coverage = live_review_coverage(&state.db, session_id).await?;
    let start = usize::try_from(after).map_err(|_| invalid_request())?;
    let end = start.saturating_add(limit as usize).min(coverage.len());
    let items = coverage.get(start..end).unwrap_or_default().to_vec();
    let next_index = (end < coverage.len()).then_some(end as i64);
    record_audit(
        &state.db,
        session_id,
        &actor,
        "review.coverage_read",
        serde_json::json!({ "after_index": after, "count": items.len() }),
    )
    .await?;
    Ok(Json(CoveragePage { items, next_index }))
}

async fn live_review_coverage(
    db: &PgPool,
    session_id: Uuid,
) -> Result<Vec<CoverageRange>, ApiError> {
    let objects = sqlx::query_as::<_, (String, i64, i64, String, String)>(
        "SELECT source_id,started_at_ms,ended_at_ms,state,media_validation_status FROM evidence_objects WHERE session_id=$1 ORDER BY source_id,started_at_ms,ended_at_ms LIMIT 100001",
    )
    .bind(session_id)
    .fetch_all(db)
    .await
    .map_err(|_| unavailable())?;
    if objects.len() > 100_000 {
        return Err(conflict());
    }
    let events = sqlx::query_as::<_, (String, serde_json::Value)>(
        "SELECT event_type,payload FROM session_events WHERE session_id=$1 AND event_type IN ('capture.coverage_gap','capture.source_failure','capture.source_unavailable','capture.source_state','capture.interrupted') ORDER BY sequence LIMIT 100001",
    )
    .bind(session_id)
    .fetch_all(db)
    .await
    .map_err(|_| unavailable())?;
    if events.len() > 100_000 {
        return Err(conflict());
    }

    let mut ranges = Vec::with_capacity(objects.len() + events.len());
    for (source_id, started_at_ms, ended_at_ms, evidence_state, validation_state) in objects {
        let Some(state) = review_coverage_state(&evidence_state, &validation_state) else {
            continue;
        };
        ranges.push(CoverageRange {
            source_id,
            started_at_ms,
            ended_at_ms,
            state,
        });
    }
    for (kind, payload) in events {
        if let Ok(Some(range)) = coverage_range_from_event(&kind, &payload) {
            ranges.push(range);
        }
    }
    ranges.sort_by_key(|range| {
        (
            range.source_id.clone(),
            range.started_at_ms,
            range.ended_at_ms,
            coverage_state_order(&range.state),
        )
    });
    Ok(ranges)
}

fn review_coverage_state(evidence_state: &str, validation_state: &str) -> Option<CoverageState> {
    match (evidence_state, validation_state) {
        ("verified", "valid") => Some(CoverageState::Captured),
        ("verified", "invalid" | "unavailable") => Some(CoverageState::Unavailable),
        ("verified", _) | ("uploading", _) => Some(CoverageState::Pending),
        _ => None,
    }
}

async fn record_audit(
    db: &PgPool,
    session_id: Uuid,
    actor: &str,
    action: &str,
    details: serde_json::Value,
) -> Result<(), ApiError> {
    // Match the session -> audit cursor lock order of analysis/outbox writers.
    // Otherwise the BEFORE INSERT trigger can claim the cursor first and
    // then wait on the session FK while the writer waits for that cursor.
    sqlx::query("INSERT INTO audit_events(session_id,collection_id,actor_subject,action,details) SELECT id,collection_id,$2,$3,$4 FROM sessions WHERE id=$1 FOR KEY SHARE")
        .bind(session_id)
        .bind(actor)
        .bind(action)
        .bind(details)
        .execute(db)
        .await
        .map_err(|_| unavailable())?;
    Ok(())
}

async fn get_retention_status(
    State(state): State<AppState>,
    axum::extract::Path(session_id): axum::extract::Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<RetentionStatus>, ApiError> {
    let claims = request_claims(&state, &headers).await?;
    let entitlements = state.oidc.proctoring_entitlements(&claims)?;
    let session = sqlx::query_as::<_, (Uuid, i64, Option<i64>, i64)>(
        "SELECT s.collection_id,extract(epoch from s.retention_deadline)::bigint,extract(epoch from s.retained_deleted_at)::bigint,(SELECT count(*) FROM evidence_objects e WHERE e.session_id=s.id AND e.state<>'deleted') FROM sessions s WHERE s.id=$1",
    )
    .bind(session_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|_| unavailable())?
    .ok_or_else(session_not_found)?;
    let allowed = entitlements.iter().any(|grant| {
        grant.collection_id == session.0
            && (grant.session_id == Some(session_id) || grant.session_id.is_none())
            && grant.scopes.iter().any(|scope| scope == "retention:read")
    });
    if !allowed {
        return Err(forbidden());
    }
    Ok(Json(RetentionStatus {
        session_id,
        retention_deadline: session.1,
        retained_deleted_at: session.2,
        objects_remaining: session.3,
    }))
}

#[derive(Deserialize)]
struct AuditQuery {
    session_id: Uuid,
    after: Option<i64>,
    limit: Option<i64>,
}

async fn audit_events(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<AuditQuery>,
) -> Result<Json<AuditPage>, ApiError> {
    let after = query.after.unwrap_or(0);
    if after < 0 {
        return Err(invalid_request());
    }
    let claims = request_claims(&state, &headers).await?;
    let entitlements = state.oidc.proctoring_entitlements(&claims)?;
    let collection_id: Uuid = sqlx::query_scalar("SELECT collection_id FROM sessions WHERE id=$1")
        .bind(query.session_id)
        .fetch_optional(&state.db)
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(session_not_found)?;
    let allowed = entitlements.iter().any(|grant| {
        grant.collection_id == collection_id
            && (grant.session_id == Some(query.session_id) || grant.session_id.is_none())
            && grant.scopes.iter().any(|scope| scope == "audit:read")
    });
    if !allowed {
        return Err(forbidden());
    }
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    let rows = sqlx::query_as::<_, (i64, Uuid, String, String, serde_json::Value, i64)>(
        "SELECT cursor,session_id,actor_subject,action,details,extract(epoch from created_at)::bigint FROM audit_events WHERE session_id=$1 AND cursor>$2 ORDER BY cursor LIMIT $3",
    )
    .bind(query.session_id)
    .bind(after)
    .bind(limit + 1)
    .fetch_all(&state.db)
    .await
    .map_err(|_| unavailable())?;
    let items: Vec<AuditEvent> = rows
        .into_iter()
        .take(limit as usize)
        .map(
            |(cursor, session_id, actor_subject, action, details, created_at)| AuditEvent {
                cursor,
                session_id,
                actor_subject,
                action,
                details: proctoring_contracts::ocr::filter_envelope(details),
                created_at,
            },
        )
        .collect();
    let next_cursor = items.last().map(|item| item.cursor).unwrap_or(after);
    Ok(Json(AuditPage { items, next_cursor }))
}

async fn retention_worker(state: AppState) {
    let mut interval = tokio::time::interval(Duration::from_secs(60));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        if let Err(error) = retention_tick(&state).await {
            tracing::error!(%error, "retention scan failed; it will retry on the next interval");
        }
    }
}

async fn live_view_worker(service: LiveViewService) {
    let mut interval = tokio::time::interval(Duration::from_secs(5));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        if let Err(error) = service.terminate_inactive_publishers(100).await {
            tracing::warn!(%error, "live-view lease reconciliation failed; it will retry");
        }
    }
}

async fn retention_tick(state: &AppState) -> Result<(), sqlx::Error> {
    let claimed: Vec<Uuid> = sqlx::query_scalar(
        "WITH due AS (SELECT id FROM sessions WHERE retained_deleted_at IS NULL AND retention_deadline<=now() AND (retention_purge_lock_at IS NULL OR retention_purge_lock_at<now()-interval '10 minutes') ORDER BY retention_deadline LIMIT 8 FOR UPDATE SKIP LOCKED) UPDATE sessions s SET retention_purge_lock_at=now() FROM due WHERE s.id=due.id RETURNING s.id",
    )
    .fetch_all(&state.db)
    .await?;
    for session_id in claimed {
        if let Err(error) = purge_session_evidence(state, session_id).await {
            tracing::warn!(%session_id, %error, "retention purge incomplete; it will retry");
            if let Err(release_error) = sqlx::query(
                "UPDATE sessions SET retention_purge_lock_at=NULL WHERE id=$1 AND retained_deleted_at IS NULL",
            )
            .bind(session_id)
            .execute(&state.db)
            .await
            {
                tracing::error!(%session_id, error=%release_error, "failed to release retention claim");
            }
        }
    }
    Ok(())
}

async fn purge_session_evidence(state: &AppState, session_id: Uuid) -> Result<(), String> {
    let multipart_state = multipart::MultipartState::new(
        state.db.clone(),
        state.storage.client.clone(),
        state.storage.bucket.clone(),
        state.credential_key.clone(),
        state.storage_slots.clone(),
        state.upload_relay,
    );
    multipart::abort_incomplete_for_session(&multipart_state, session_id).await?;
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT object_key FROM evidence_objects WHERE session_id=$1 AND state<>'deleted'
         UNION SELECT object_key FROM evidence_multipart_attempt_keys WHERE session_id=$1
         ORDER BY object_key",
    )
    .bind(session_id)
    .fetch_all(&state.db)
    .await
    .map_err(|_| "could not load retained evidence objects")?;
    for key in keys {
        let _storage_slot = acquire_storage_slot(state)
            .await
            .map_err(|_| "object-store concurrency limit timed out")?;
        state
            .storage
            .client
            .delete_object()
            .bucket(&state.storage.bucket)
            .key(&key)
            .send()
            .await
            .map_err(|_| "object-store deletion failed")?;
    }
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|_| "could not begin retention transaction")?;
    sqlx::query("DELETE FROM analysis_recovery_windows WHERE session_id=$1")
        .bind(session_id)
        .execute(&mut *tx)
        .await
        .map_err(|_| "could not purge recovery observations")?;
    sqlx::query("UPDATE evidence_objects SET state='deleted',retention_deleted_at=COALESCE(retention_deleted_at,now()),updated_at=now() WHERE session_id=$1 AND state<>'deleted'")
        .bind(session_id)
        .execute(&mut *tx)
        .await
        .map_err(|_| "could not record deleted evidence state")?;
    let revision: Option<i64> = sqlx::query_scalar(
        "UPDATE sessions SET retained_deleted_at=COALESCE(retained_deleted_at,now()),retention_purge_lock_at=NULL,revision=revision+1,updated_at=now() WHERE id=$1 AND retained_deleted_at IS NULL RETURNING revision",
    )
    .bind(session_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| "could not record completed retention purge")?;
    if let Some(revision) = revision {
        sqlx::query("INSERT INTO outbox(aggregate_id,revision,event_type,payload) VALUES($1,$2,'session.retention_purged',jsonb_build_object('session_id',$1::text,'actor','system:retention'))")
            .bind(session_id)
            .bind(revision)
            .execute(&mut *tx)
            .await
            .map_err(|_| "could not append retention change event")?;
    }
    tx.commit()
        .await
        .map_err(|_| "could not commit retention state")?;
    tracing::info!(%session_id, "session evidence purged at retention deadline");
    Ok(())
}

fn playback_url_expiry(
    now: i64,
    parent_expiry: i64,
    retention_deadline: i64,
) -> Option<(i64, u64)> {
    let expires_at = (now + PLAYBACK_URL_TTL_SECS as i64)
        .min(parent_expiry)
        .min(retention_deadline);
    (expires_at > now).then_some((expires_at, (expires_at - now) as u64))
}

async fn create_review_annotation(
    State(state): State<AppState>,
    axum::extract::Path(session_id): axum::extract::Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<ReviewAnnotationCreate>,
) -> Result<(StatusCode, Json<ReviewAnnotation>), ApiError> {
    if !annotation_interval_is_valid(body.at_ms, body.ended_at_ms, i64::MAX)
        || body.text.trim().is_empty()
        || body.text.chars().count() > 2000
    {
        return Err(invalid_request());
    }
    let (actor, authorized_collection, timeline_end_ms, _, _) =
        authorized_review_session(&state, session_id, &headers, "review:annotate").await?;
    if !annotation_interval_is_valid(body.at_ms, body.ended_at_ms, timeline_end_ms) {
        return Err(invalid_request());
    }
    let mut tx = state.db.begin().await.map_err(|_| unavailable())?;
    let session = sqlx::query_as::<_, (Uuid, String, String, String, i64, i64)>(
        "SELECT collection_id,status,storage_status,review_status,review_revision,revision FROM sessions WHERE id=$1 FOR UPDATE",
    )
    .bind(session_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| unavailable())?
    .ok_or_else(session_not_found)?;
    if session.0 != authorized_collection
        || session.1 != "completed"
        || session.2 != "complete"
        || session.3 == "complete"
    {
        return Err(conflict());
    }
    let prior = sqlx::query_as::<_, (String, i64, i64, Option<i64>, String, i64)>(
        "SELECT actor_subject,sequence,at_ms,ended_at_ms,text,extract(epoch from created_at)::bigint FROM review_annotations WHERE session_id=$1 AND annotation_id=$2",
    )
    .bind(session_id)
    .bind(body.annotation_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    if let Some((
        prior_actor,
        prior_sequence,
        prior_at_ms,
        prior_ended_at_ms,
        prior_text,
        created_at,
    )) = prior
    {
        if prior_actor != actor
            || prior_at_ms != body.at_ms
            || prior_ended_at_ms != body.ended_at_ms
            || prior_text != body.text
        {
            return Err(conflict());
        }
        tx.commit().await.map_err(|_| unavailable())?;
        return Ok((
            StatusCode::OK,
            Json(ReviewAnnotation {
                annotation_id: body.annotation_id,
                session_id,
                sequence: prior_sequence,
                at_ms: prior_at_ms,
                ended_at_ms: prior_ended_at_ms,
                text: prior_text,
                created_at,
            }),
        ));
    }
    let sequence = session.4 + 1;
    let created_at: i64 = sqlx::query_scalar(
        "INSERT INTO review_annotations(session_id,annotation_id,sequence,actor_subject,at_ms,ended_at_ms,text) VALUES($1,$2,$3,$4,$5,$6,$7) RETURNING extract(epoch from created_at)::bigint",
    )
    .bind(session_id)
    .bind(body.annotation_id)
    .bind(sequence)
    .bind(&actor)
    .bind(body.at_ms)
    .bind(body.ended_at_ms)
    .bind(&body.text)
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| conflict())?;
    let revision = session.5 + 1;
    sqlx::query("UPDATE sessions SET review_revision=$2,review_status=CASE WHEN review_status='pending' THEN 'in_review' ELSE review_status END,revision=$3,updated_at=now() WHERE id=$1")
        .bind(session_id).bind(sequence).bind(revision).execute(&mut *tx).await.map_err(|_| unavailable())?;
    let payload = review_annotation_change_payload(
        session_id,
        body.annotation_id,
        sequence,
        body.at_ms,
        body.ended_at_ms,
        &actor,
    );
    sqlx::query("INSERT INTO outbox(aggregate_id,revision,event_type,payload) VALUES($1,$2,'review.annotation.created',$3)")
        .bind(session_id).bind(revision).bind(payload).execute(&mut *tx).await.map_err(|_| unavailable())?;
    tx.commit().await.map_err(|_| unavailable())?;
    Ok((
        StatusCode::CREATED,
        Json(ReviewAnnotation {
            annotation_id: body.annotation_id,
            session_id,
            sequence,
            at_ms: body.at_ms,
            ended_at_ms: body.ended_at_ms,
            text: body.text,
            created_at,
        }),
    ))
}

fn annotation_interval_is_valid(start_ms: i64, end_ms: Option<i64>, timeline_end_ms: i64) -> bool {
    start_ms >= 0
        && start_ms <= timeline_end_ms
        && end_ms.is_none_or(|end_ms| end_ms >= start_ms && end_ms <= timeline_end_ms)
}

fn review_annotation_change_payload(
    session_id: Uuid,
    annotation_id: Uuid,
    sequence: i64,
    at_ms: i64,
    ended_at_ms: Option<i64>,
    actor: &str,
) -> serde_json::Value {
    serde_json::json!({
        "session_id": session_id,
        "annotation_id": annotation_id,
        "annotation_sequence": sequence,
        "at_ms": at_ms,
        "ended_at_ms": ended_at_ms,
        "actor": actor,
    })
}

#[derive(Deserialize)]
struct ReviewAnnotationQuery {
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    after_sequence: Option<i64>,
    limit: Option<i64>,
}

async fn list_review_annotations(
    State(state): State<AppState>,
    axum::extract::Path(session_id): axum::extract::Path<Uuid>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<ReviewAnnotationQuery>,
) -> Result<Json<ReviewAnnotationPage>, ApiError> {
    let (actor, _, _, _, _) =
        authorized_review_session(&state, session_id, &headers, "review:annotation:read").await?;
    if !review::valid_bounds(query.start_ms, query.end_ms) {
        return Err(invalid_request());
    }
    let after_sequence = query.after_sequence.unwrap_or(0);
    if after_sequence < 0 {
        return Err(invalid_request());
    }
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    let rows = sqlx::query_as::<_, (Uuid, Uuid, i64, i64, Option<i64>, String, i64)>(
        "SELECT annotation_id,session_id,sequence,at_ms,ended_at_ms,text,extract(epoch from created_at)::bigint FROM review_annotations WHERE session_id=$1 AND sequence>$2 AND ($4::bigint IS NULL OR (at_ms<$5 AND (at_ms>=$4 OR ended_at_ms>$4))) ORDER BY sequence LIMIT $3",
    )
    .bind(session_id)
    .bind(after_sequence)
    .bind(limit + 1).bind(query.start_ms).bind(query.end_ms)
    .fetch_all(&state.db)
    .await
    .map_err(|_| unavailable())?;
    let has_more = rows.len() as i64 > limit;
    let items: Vec<ReviewAnnotation> = rows
        .into_iter()
        .take(limit as usize)
        .map(
            |(annotation_id, session_id, sequence, at_ms, ended_at_ms, text, created_at)| {
                ReviewAnnotation {
                    annotation_id,
                    session_id,
                    sequence,
                    at_ms,
                    ended_at_ms,
                    text,
                    created_at,
                }
            },
        )
        .collect();
    record_audit(
        &state.db,
        session_id,
        &actor,
        "review.annotations_read",
        serde_json::json!({ "after_sequence": after_sequence, "count": items.len() }),
    )
    .await?;
    Ok(Json(ReviewAnnotationPage {
        next_sequence: if has_more {
            items.last().map(|item| item.sequence)
        } else {
            None
        },
        items,
    }))
}

#[derive(Deserialize)]
struct ChangeQuery {
    collection_id: Uuid,
    after: Option<i64>,
    limit: Option<i64>,
}
async fn changes(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ChangeQuery>,
) -> Result<Json<ChangePage>, ApiError> {
    let claims = request_claims(&state, &headers).await?;
    authorize_change_collection(&state, &claims, query.collection_id)?;
    let (after, limit) = change_page_params(query.after, query.limit, 500)?;
    Ok(Json(
        fetch_changes(&state.db, query.collection_id, after, limit).await?,
    ))
}

fn change_page_params(
    after: Option<i64>,
    limit: Option<i64>,
    max_limit: i64,
) -> Result<(i64, i64), ApiError> {
    let after = after.unwrap_or(0);
    let limit = limit.unwrap_or(100);
    if after < 0 || !(1..=max_limit).contains(&limit) {
        return Err(ApiError {
            code: "invalid_request",
            message: "Change cursor or page limit is outside the allowed range",
        });
    }
    Ok((after, limit))
}

fn authorize_change_collection(
    state: &AppState,
    claims: &HostClaims,
    collection_id: Uuid,
) -> Result<(), ApiError> {
    let grants = state.oidc.proctoring_entitlements(claims)?;
    if grants.iter().any(|grant| {
        grant.collection_id == collection_id
            && grant.scopes.iter().any(|scope| scope == "projection:read")
    }) {
        Ok(())
    } else {
        Err(forbidden())
    }
}

async fn fetch_changes(
    db: &PgPool,
    collection_id: Uuid,
    after: i64,
    limit: i64,
) -> Result<ChangePage, ApiError> {
    let after = after.max(0);
    let limit = limit.clamp(1, 500);
    let scan_limit = limit;
    let high_water = sqlx::query_scalar::<_, Option<i64>>("SELECT max(cursor) FROM (SELECT cursor FROM outbox WHERE collection_id=$1 AND cursor>$2 ORDER BY cursor LIMIT $3) scanned")
        .bind(collection_id).bind(after).bind(scan_limit).fetch_one(db).await.map_err(|_| unavailable())?.unwrap_or(after);
    let rows = sqlx::query_as::<_, (i64, Uuid, i64, String, serde_json::Value, f64)>("SELECT cursor,aggregate_id,revision,event_type,payload,EXTRACT(EPOCH FROM (now()-created_at))::float8 FROM outbox WHERE collection_id=$1 AND cursor>$2 AND cursor<=$3 ORDER BY cursor LIMIT $4")
        .bind(collection_id).bind(after).bind(high_water).bind(scan_limit).fetch_all(db).await.map_err(|_| unavailable())?;
    let mut oldest_page_age = 0.0f64;
    let items: Vec<ChangeEvent> = rows
        .into_iter()
        .map(
            |(cursor, session_id, revision, event_type, payload, age_seconds)| {
                oldest_page_age = oldest_page_age.max(age_seconds);
                ChangeEvent {
                    cursor,
                    session_id,
                    revision,
                    event_type,
                    payload: proctoring_contracts::ocr::filter_envelope(payload),
                }
            },
        )
        .collect();
    if !items.is_empty() {
        metrics::observe_outbox_delivery_age(oldest_page_age);
    }
    Ok(ChangePage {
        collection_id,
        items,
        next_cursor: high_water,
    })
}

#[derive(Deserialize)]
struct ChangeWebSocketQuery {
    collection_id: Uuid,
    after: Option<i64>,
    limit: Option<i64>,
}

async fn changes_websocket(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ChangeWebSocketQuery>,
    websocket: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let claims = request_claims(&state, &headers).await?;
    authorize_change_collection(&state, &claims, query.collection_id)?;
    let permit = state
        .change_ws_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError {
            code: "too_many_requests",
            message: "Change notification capacity is full; use cursor polling and retry shortly",
        })?;
    let (after, limit) = change_page_params(query.after, query.limit, 100)?;
    let token_expiry = claims.exp as i64;
    Ok(websocket
        .on_upgrade(move |socket| {
            serve_change_notifications(
                socket,
                state,
                query.collection_id,
                after,
                limit,
                token_expiry,
                permit,
            )
        })
        .into_response())
}

async fn serve_change_notifications(
    socket: WebSocket,
    state: AppState,
    collection_id: Uuid,
    mut after: i64,
    limit: i64,
    token_expiry: i64,
    _permit: OwnedSemaphorePermit,
) {
    let (mut sender, mut receiver) = socket.split();
    let mut poll = tokio::time::interval(Duration::from_secs(1));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut heartbeat = tokio::time::interval(Duration::from_secs(30));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = poll.tick() => {
                if OffsetDateTime::now_utc().unix_timestamp() >= token_expiry { break; }
                match fetch_changes(&state.db, collection_id, after, limit).await {
                    Ok(page) if !page.items.is_empty() => {
                        after = page.next_cursor;
                        let Ok(json) = serde_json::to_string(&page) else { break; };
                        if !send_change_ws_message(&mut sender, Message::Text(json.into())).await { break; }
                    }
                    Ok(_) => {}
                    Err(_) => {
                        let _ = sender.send(Message::Close(None)).await;
                        break;
                    }
                }
            }
            incoming = receiver.next() => {
                match incoming {
                    Some(Ok(Message::Ping(payload))) => {
                        if !send_change_ws_message(&mut sender, Message::Pong(payload)).await { break; }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {}
                }
            }
            _ = heartbeat.tick() => {
                if !send_change_ws_message(&mut sender, Message::Ping(Vec::new().into())).await { break; }
            }
        }
    }
}

async fn send_change_ws_message(
    sender: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    message: Message,
) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_secs(2), sender.send(message)).await,
        Ok(Ok(()))
    )
}
fn constant_time_equal(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter()
        .zip(b)
        .fold(0u8, |difference, (left, right)| difference | (left ^ right))
        == 0
}
fn unauthorized() -> ApiError {
    ApiError {
        code: "unauthorized",
        message: "Valid host access token required",
    }
}
fn forbidden() -> ApiError {
    ApiError {
        code: "forbidden",
        message: "Entitlement does not grant this operation",
    }
}
fn unavailable() -> ApiError {
    ApiError {
        code: "unavailable",
        message: "Admission service unavailable",
    }
}
async fn acquire_storage_slot(
    state: &AppState,
) -> Result<tokio::sync::OwnedSemaphorePermit, ApiError> {
    tokio::time::timeout(
        Duration::from_secs(2),
        state.storage_slots.clone().acquire_owned(),
    )
    .await
    .map_err(|_| unavailable())?
    .map_err(|_| unavailable())
}
fn conflict() -> ApiError {
    ApiError {
        code: "conflict",
        message: "Request conflicts with existing session or evidence state",
    }
}
fn invalid_request() -> ApiError {
    ApiError {
        code: "invalid_request",
        message: "Request is invalid or exceeds limits",
    }
}
fn not_found() -> ApiError {
    ApiError {
        code: "not_found",
        message: "Evidence object was not registered",
    }
}
fn session_not_found() -> ApiError {
    ApiError {
        code: "not_found",
        message: "Session was not found",
    }
}
fn integrity_error() -> ApiError {
    ApiError {
        code: "integrity_error",
        message: "Stored evidence does not match its declared size or checksum",
    }
}

fn integrity_verification_for_verified_object(
    sha256: &str,
    storage_etag: Option<&str>,
    multipart: Option<(&str, Option<&str>)>,
) -> Result<EvidenceIntegrityVerification, ApiError> {
    match multipart {
        None | Some(("aborted", None)) => Ok(
            EvidenceIntegrityVerification::direct_provider_sha256(sha256.to_owned()),
        ),
        Some(("completed", Some(etag)))
            if !etag.trim().is_empty() && storage_etag == Some(etag) =>
        {
            Ok(EvidenceIntegrityVerification::multipart_part_md5_etag(
                etag.to_owned(),
            ))
        }
        Some(_) => Err(integrity_error()),
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(env::var("RUST_LOG").unwrap_or_else(|_| "info".into()))
        .init();
    let args = env::args().skip(1).collect::<Vec<_>>();
    if args.as_slice() == ["migrate"] {
        let database_url = match env::var("DATABASE_URL") {
            Ok(value) => value,
            Err(_) => {
                eprintln!("proctoring-server migrate requires DATABASE_URL");
                std::process::exit(1);
            }
        };
        if let Err(error) = migrate_database(&database_url).await {
            tracing::error!(%error, "database migration failed");
            std::process::exit(1);
        }
        tracing::info!("database migrations applied successfully");
        return;
    }
    if !args.is_empty() {
        eprintln!("usage: proctoring-server [migrate]");
        std::process::exit(2);
    }
    let database_url = env::var("DATABASE_URL").expect("DATABASE_URL is required");
    let pepper =
        env::var("SESSION_CREDENTIAL_PEPPER").expect("SESSION_CREDENTIAL_PEPPER is required");
    assert!(
        pepper.len() >= 32,
        "SESSION_CREDENTIAL_PEPPER must be at least 32 bytes"
    );
    let _metrics_enabled = metrics::enabled();
    let database_max_connections = configured_bounded_usize("DATABASE_MAX_CONNECTIONS", 20, 500);
    let upload_relay = multipart::UploadRelaySettings::from_environment();
    if upload_relay.enabled {
        assert!(
            database_max_connections >= (upload_relay.max_concurrent as usize * 2 + 2),
            "DATABASE_MAX_CONNECTIONS must be at least twice UPLOAD_RELAY_MAX_CONCURRENT plus two when the relay is enabled"
        );
    }
    let max_connections = database_max_connections
        .try_into()
        .expect("DATABASE_MAX_CONNECTIONS exceeds u32");
    let db = runtime_database_pool(&database_url, max_connections)
        .await
        .expect("connect PostgreSQL");
    if !migrations_skipped() {
        sqlx::migrate!().run(&db).await.expect("apply migrations");
    }
    metrics::start_database_sampler(db.clone());
    let live_view = LiveViewService::new(
        db.clone(),
        env::var("LIVEKIT_URL").expect("LIVEKIT_URL required"),
        env::var("LIVEKIT_API_KEY").expect("LIVEKIT_API_KEY required"),
        env::var("LIVEKIT_API_SECRET").expect("LIVEKIT_API_SECRET required"),
    )
    .expect("valid LiveKit configuration");
    let oidc = OidcVerifier {
        issuer: env::var("OIDC_ISSUER").expect("OIDC_ISSUER required"),
        audience: env::var("OIDC_AUDIENCE").expect("OIDC_AUDIENCE required"),
        jwks_url: env::var("OIDC_JWKS_URL").expect("OIDC_JWKS_URL required"),
        proctoring_claim_path: configured_proctoring_claim_path(),
        allowed_algorithms: configured_algorithms(),
        client: reqwest::Client::builder()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap(),
        keys: Arc::new(RwLock::new(None)),
        keys_refresh: Arc::new(Mutex::new(())),
    };
    if !matches!(
        tokio::time::timeout(Duration::from_secs(3), oidc.current_jwks()).await,
        Ok(Ok(_))
    ) {
        tracing::warn!("initial OIDC JWKS preload failed; verification will refresh on demand");
    }
    let s3_endpoint =
        env::var("S3_ENDPOINT").expect("S3_ENDPOINT is required (R2 S3-compatible endpoint)");
    let s3_region = env::var("S3_REGION").unwrap_or_else(|_| "auto".into());
    let s3_access_key = env::var("S3_ACCESS_KEY_ID").expect("S3_ACCESS_KEY_ID is required");
    let s3_secret_key = env::var("S3_SECRET_ACCESS_KEY").expect("S3_SECRET_ACCESS_KEY is required");
    let s3_bucket = env::var("S3_BUCKET").expect("S3_BUCKET is required");
    let s3_config = aws_sdk_s3::config::Builder::new()
        .region(Region::new(s3_region))
        .endpoint_url(s3_endpoint)
        .force_path_style(true)
        .timeout_config(
            aws_sdk_s3::config::timeout::TimeoutConfig::builder()
                .operation_timeout(Duration::from_secs(20))
                .operation_attempt_timeout(Duration::from_secs(8))
                .build(),
        )
        .credentials_provider(Credentials::new(
            s3_access_key,
            s3_secret_key,
            None,
            None,
            "proctoring-server",
        ))
        .behavior_version_latest()
        .build();
    let storage = Arc::new(ObjectStorage {
        client: S3Client::from_conf(s3_config),
        bucket: s3_bucket,
    });
    let state = AppState {
        db,
        machine_oidc: machine_verifier(&oidc),
        oidc: Arc::new(oidc),
        credential_key: Arc::new(pepper.into_bytes()),
        analysis_worker_secret: Arc::new({
            let secret =
                env::var("ANALYSIS_WORKER_SECRET").expect("ANALYSIS_WORKER_SECRET is required");
            assert!(
                secret.len() >= 32,
                "ANALYSIS_WORKER_SECRET must be at least 32 bytes"
            );
            secret.into_bytes()
        }),
        storage,
        storage_slots: Arc::new(Semaphore::new(24)),
        upload_relay,
        live_view: live_view.clone(),
        change_ws_slots: Arc::new(Semaphore::new(configured_bounded_usize(
            "CHANGE_WS_MAX_CONNECTIONS",
            64,
            4096,
        ))),
    };
    media_validation::spawn(
        state.db.clone(),
        state.storage.clone(),
        state.storage_slots.clone(),
    );
    let multipart_api = multipart::router(multipart::MultipartState::new(
        state.db.clone(),
        state.storage.client.clone(),
        state.storage.bucket.clone(),
        state.credential_key.clone(),
        state.storage_slots.clone(),
        state.upload_relay,
    ));
    let analysis_api = analysis::router(AnalysisState::new(
        state.db.clone(),
        Arc::new(OidcAnalysisAuthorizer {
            oidc: state.oidc.clone(),
            db: state.db.clone(),
            credential_key: state.credential_key.clone(),
        }),
    ));
    let analysis_jobs_api = analysis_jobs::router(analysis_jobs::AnalysisJobsState::new(
        state.db.clone(),
        state.analysis_worker_secret.as_ref().clone(),
        state.credential_key.clone(),
    ));
    tokio::spawn(retention_worker(state.clone()));
    tokio::spawn(live_view_worker(live_view));
    let readiness_db = state.db.clone();
    let browser_access = review::BrowserAccess::new(state.oidc.clone());
    let worker_media = Router::new()
        .route("/sessions/{session_id}/audio", get(recovery::audio))
        .route("/sessions/{session_id}/recovery", get(recovery::next))
        .route(
            "/sessions/{session_id}/recovery/{id}",
            post(recovery::write),
        )
        .layer(DefaultBodyLimit::max(4096))
        .with_state(state.clone());
    let api = Router::new()
        .route("/sessions/{session_id}/review/window", get(review::window))
        .route(
            "/sessions/{session_id}/review/playlist.m3u8",
            get(review::playlist),
        )
        .route(
            "/sessions/{session_id}/analysis/recovery",
            get(recovery::timeline),
        )
        .route("/sessions/admit", post(admit))
        .route("/sessions/{session_id}", get(session_status))
        .route(
            "/sessions/{session_id}/capabilities",
            get(session_capabilities),
        )
        .route("/sessions/{session_id}/events", post(submit_events))
        .route("/sessions/{session_id}/evidence", post(register_evidence))
        .route(
            "/sessions/{session_id}/evidence/{object_id}/complete",
            post(complete_evidence),
        )
        .route(
            "/sessions/{session_id}/manifest/complete",
            post(complete_manifest),
        )
        .route(
            "/sessions/{session_id}/annotations",
            get(list_review_annotations).post(create_review_annotation),
        )
        .route("/sessions/{session_id}/playback", get(playback_page))
        .route("/sessions/{session_id}/coverage", get(coverage_page))
        .route(
            "/sessions/{session_id}/retention",
            get(get_retention_status),
        )
        .route("/audit", get(audit_events))
        .route("/sessions/{session_id}/revoke", post(revoke_session))
        .route(
            "/sessions/{session_id}/live-view/leases",
            post(acquire_live_viewer),
        )
        .route(
            "/sessions/{session_id}/live-view/leases/{lease_id}/renew",
            post(renew_live_viewer),
        )
        .route(
            "/sessions/{session_id}/live-view/leases/{lease_id}",
            axum::routing::delete(release_live_viewer),
        )
        .route(
            "/sessions/{session_id}/live-view/publisher",
            get(live_publisher_requested).post(acquire_live_publisher),
        )
        .route(
            "/sessions/{session_id}/live-view/consents",
            post(consent_live_media_source),
        )
        .route(
            "/sessions/{session_id}/live-view/consents/{source}",
            axum::routing::delete(revoke_live_media_consent),
        )
        .route(
            "/sessions/{session_id}/live-view/publisher/{lease_id}/renew",
            post(renew_live_publisher),
        )
        .route(
            "/sessions/{session_id}/live-view/publisher/{lease_id}",
            axum::routing::delete(release_live_publisher),
        )
        .route("/changes", get(changes))
        .route("/changes/ws", get(changes_websocket))
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(
            Arc::new(Semaphore::new(configured_bounded_usize(
                "API_MAX_IN_FLIGHT",
                512,
                100_000,
            ))),
            limit_api_work,
        ))
        .with_state(state);
    let api = api.merge(multipart_api).merge(analysis_api);
    let app = Router::new()
        .route("/healthz", get(health))
        .route("/readyz", get(ready))
        .route("/metrics", get(metrics::endpoint))
        .nest("/v1", api)
        .nest(
            "/internal/v1/analysis",
            analysis_jobs_api.merge(worker_media),
        )
        .layer(Extension(readiness_db))
        .layer(middleware::from_fn_with_state(browser_access, review::cors));
    let app = app.layer(middleware::from_fn(metrics::http_middleware));
    let port = env::var("PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8080);
    let addr = std::net::SocketAddr::from(([0, 0, 0, 0], port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("bind server");
    tracing::info!(?addr, "proctoring server listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .expect("serve HTTP");
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("install SIGTERM handler");
        tokio::select! {
            result = tokio::signal::ctrl_c() => {
                if let Err(error) = result {
                    tracing::warn!(%error, "failed to listen for Ctrl-C; waiting for SIGTERM");
                    let _ = terminate.recv().await;
                }
            }
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    if let Err(error) = tokio::signal::ctrl_c().await {
        tracing::warn!(%error, "failed to listen for shutdown signal");
    }
    tracing::info!("shutdown signal received; draining active HTTP requests");
}

fn configured_bounded_usize(name: &str, default: usize, maximum: usize) -> usize {
    let value = match env::var(name) {
        Ok(value) => match value.parse::<usize>() {
            Ok(value) if value > 0 => value,
            _ => panic!("{name} must be a positive integer"),
        },
        Err(env::VarError::NotPresent) => default,
        Err(error) => panic!("cannot read {name}: {error}"),
    };
    assert!(value <= maximum, "{name} must not exceed {maximum}");
    value
}

#[cfg(test)]
#[tokio::test]
async fn concurrent_review_audit_waits_for_analysis_without_locking_the_cursor_first() {
    let Ok(url) = env::var("DATABASE_URL") else {
        eprintln!("DATABASE_URL is unset; skipping PostgreSQL audit lock test");
        return;
    };
    let db = PgPool::connect(&url).await.unwrap();
    sqlx::migrate!().run(&db).await.unwrap();
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO sessions(id,subject,entitlement_id,collection_id,status,scopes,
        capture_policy_version,recording_deadline,upload_deadline,retention_deadline,credential_hash)
        VALUES($1,'audit-race',$1::uuid::text,$2,'completed',ARRAY['record'],1,now()+interval '1 hour',
        now()+interval '2 hours',now()+interval '3 hours','fixture')")
        .bind(id).bind(Uuid::new_v4()).execute(&db).await.unwrap();
    record_audit(&db, id, "fixture", "first", serde_json::json!({}))
        .await
        .unwrap();
    let mut writer = db.begin().await.unwrap();
    let pid: i32 =
        sqlx::query_scalar("SELECT pg_backend_pid() FROM sessions WHERE id=$1 FOR UPDATE")
            .bind(id)
            .fetch_one(&mut *writer)
            .await
            .unwrap();
    let pool = db.clone();
    let reader = tokio::spawn(async move {
        record_audit(
            &pool,
            id,
            "reviewer",
            "review.playback_urls_issued",
            serde_json::json!({}),
        )
        .await
    });
    // Wait for the actual lock edge. Sleeping for an assumed query duration
    // can miss the inversion entirely on busy CI machines.
    tokio::time::timeout(Duration::from_secs(5),async {
        loop {
            let waiting:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid)) AND query LIKE 'INSERT INTO audit_events%')")
                .bind(pid).fetch_one(&db).await.unwrap();
            if waiting { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("review reader did not wait on the session");
    sqlx::query("INSERT INTO outbox(aggregate_id,revision,event_type,payload) VALUES($1,1,'analysis.updated','{}')")
        .bind(id).execute(&mut *writer).await.unwrap();
    writer.commit().await.unwrap();
    reader
        .await
        .unwrap()
        .expect("playback audit failed during concurrent analysis");
    let rows = sqlx::query_as::<_, (i64, String)>(
        "SELECT cursor,action FROM audit_events WHERE session_id=$1 ORDER BY cursor",
    )
    .bind(id)
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![
            (1, "first".into()),
            (2, "analysis.updated".into()),
            (3, "review.playback_urls_issued".into())
        ]
    );
    for stmt in [
        "DELETE FROM audit_events WHERE session_id=$1",
        "DELETE FROM audit_session_cursors WHERE session_id=$1",
        "DELETE FROM outbox WHERE aggregate_id=$1",
        "DELETE FROM sessions WHERE id=$1",
    ] {
        sqlx::query(stmt).bind(id).execute(&db).await.unwrap();
    }
}

#[cfg(test)]
#[tokio::test]
async fn ocr_queue_upgrade_round_trips_without_text_or_duplicate_events() {
    use proctoring_contracts::SessionEvent;
    use serde_json::json;
    let Ok(url) = env::var("DATABASE_URL") else {
        eprintln!("DATABASE_URL is unset; skipping PostgreSQL OCR replay test");
        return;
    };
    let db = PgPool::connect(&url).await.unwrap();
    sqlx::migrate!().run(&db).await.unwrap();
    let id = Uuid::new_v4();
    let collection = Uuid::new_v4();
    sqlx::query("INSERT INTO sessions(id,subject,entitlement_id,collection_id,status,scopes,
        capture_policy_version,recording_deadline,upload_deadline,retention_deadline,credential_hash)
        VALUES($1,'ocr-test',$1::uuid::text,$2,'admitted',ARRAY['record'],1,now()+interval '1 hour',
        now()+interval '2 hours',now()+interval '3 hours','fixture')")
        .bind(id).bind(collection).execute(&db).await.unwrap();
    let raw = json!({"result":{"status":"complete","sourceId":"display:1","words":[{"text":"private"}],"text":"private".repeat(10_000)}});
    let mut batch = EventBatch {
        events: vec![
            SessionEvent {
                kind: "analysis.ocr".into(),
                sequence: 1,
                occurred_at_ms: 1300,
                payload: raw.clone(),
            },
            SessionEvent {
                kind: "capture.started".into(),
                sequence: 2,
                occurred_at_ms: 1301,
                payload: json!({}),
            },
        ],
    };
    let ack = store_events(&db, id, batch.clone()).await.unwrap();
    assert_eq!(ack.acknowledged_sequence, 2);
    for sql in [
        "SELECT payload FROM session_events WHERE session_id=$1",
        "SELECT payload FROM outbox WHERE aggregate_id=$1",
        "SELECT details FROM audit_events WHERE session_id=$1",
    ] {
        let rows = sqlx::query_scalar::<_, serde_json::Value>(sql)
            .bind(id)
            .fetch_all(&db)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| !row.to_string().contains("private")));
    }
    // A pre-upgrade server stored the old shape but the client lost its ACK.
    sqlx::query("UPDATE session_events SET payload=$2 WHERE session_id=$1 AND sequence=1")
        .bind(id)
        .bind(&raw)
        .execute(&db)
        .await
        .unwrap();
    batch.events[0].payload = proctoring_contracts::ocr::summary(&raw);
    assert_eq!(
        store_events(&db, id, batch.clone())
            .await
            .unwrap()
            .acknowledged_sequence,
        2
    );
    batch.events[0].payload["wordCount"] = json!(8);
    assert_eq!(
        store_events(&db, id, batch).await.unwrap_err().code,
        "conflict"
    );
    let changes = fetch_changes(&db, collection, 0, 10).await.unwrap();
    assert_eq!(changes.items.len(), 2);
    assert_eq!(changes.items[0].payload["payload"]["wordCount"], 1);
    for stmt in [
        "DELETE FROM audit_events WHERE session_id=$1",
        "DELETE FROM audit_session_cursors WHERE session_id=$1",
        "DELETE FROM outbox WHERE aggregate_id=$1",
        "DELETE FROM session_events WHERE session_id=$1",
        "DELETE FROM sessions WHERE id=$1",
    ] {
        sqlx::query(stmt).bind(id).execute(&db).await.unwrap();
    }
}

#[cfg(test)]
mod playback_tests {
    #[tokio::test]
    async fn runtime_pool_prepares_connections_before_serving() {
        let Ok(url) = std::env::var("DATABASE_URL") else {
            eprintln!("DATABASE_URL is unset; skipping PostgreSQL pool startup test");
            return;
        };
        for limit in [1, 20] {
            let pool = super::runtime_database_pool(&url, limit).await.unwrap();
            assert_eq!(pool.size(), limit);
            let leases = futures_util::future::join_all((0..limit).map(|_| pool.acquire())).await;
            assert!(leases.iter().all(Result::is_ok));
            assert_eq!(pool.size(), limit);
            drop(leases);
            pool.close().await;
        }
    }

    use super::*;

    #[test]
    fn system_analysis_grant_is_exact_session_read_only_and_cannot_read_annotations() {
        let session_id = Uuid::new_v4();
        let collection_id = Uuid::new_v4();
        let grant = Entitlement {
            id: "system-analysis-test".into(),
            kind: "system_analysis".into(),
            host_reference: None,
            session_id: Some(session_id),
            collection_id,
            scopes: vec![
                "review:read".into(),
                "analysis:write".into(),
                "retention:read".into(),
            ],
            capture_policy_version: 1,
            process_risk_policy: None,
            live_media_policy: None,
            device_policy: Default::default(),
            recovery_policy: Default::default(),
            recording_deadline: 100,
            upload_deadline: 200,
            retention_deadline: 300,
        };
        assert!(review_access_allowed(
            std::slice::from_ref(&grant),
            session_id,
            collection_id,
            "review:read"
        ));
        assert!(!review_access_allowed(
            std::slice::from_ref(&grant),
            session_id,
            collection_id,
            "review:annotation:read"
        ));
        assert!(!review_access_allowed(
            std::slice::from_ref(&grant),
            Uuid::new_v4(),
            collection_id,
            "review:read"
        ));
        assert!(!review_access_allowed(
            std::slice::from_ref(&grant),
            session_id,
            Uuid::new_v4(),
            "review:read"
        ));
        assert!(!grant.scopes.iter().any(|scope| {
            matches!(
                scope.as_str(),
                "evidence:write" | "live:publish" | "review:annotate"
            )
        }));
    }

    #[test]
    fn same_source_recording_intervals_must_not_overlap() {
        let mut adjacent = vec![(1, 31_001), (31_001, 61_001)];
        assert!(intervals_are_non_overlapping(&mut adjacent));

        let mut overlapping = vec![(1, 31_001), (31_000, 61_000)];
        assert!(!intervals_are_non_overlapping(&mut overlapping));
    }

    #[test]
    fn manifest_reconciles_exact_union_per_source_and_preserves_gaps() {
        use CoverageState::{Captured, Gap, Unavailable};
        let mut stored = BTreeMap::from([
            ("display".to_owned(), vec![(6, 8), (1, 3), (3, 5)]),
            ("camera".to_owned(), vec![(1, 8)]),
        ]);
        let range = |id: &str, started_at_ms, ended_at_ms, state| CoverageRange {
            source_id: id.into(),
            started_at_ms,
            ended_at_ms,
            state,
        };
        let mut coverage = vec![
            range("camera", 4, 8, Captured),
            range("display", 1, 5, Captured),
            range("display", 5, 6, Gap),
            range("camera", 1, 5, Captured),
            range("display", 6, 8, Captured),
            range("microphone", 1, 8, Unavailable),
        ];
        assert!(matches_recorded_intervals(stored.clone(), &coverage));
        for extra in [
            range("other", 1, 8, Captured),
            range("display", 5, 6, Captured),
            range("display", 5, 7, Gap),
            range("camera", 2, 4, Unavailable),
        ] {
            coverage.push(extra);
            assert!(!matches_recorded_intervals(stored.clone(), &coverage));
            coverage.pop();
        }
        coverage[0].ended_at_ms = 7;
        assert!(!matches_recorded_intervals(stored.clone(), &coverage));
        coverage[0].ended_at_ms = 8;
        stored.get_mut("display").unwrap().push((2, 4));
        assert!(!matches_recorded_intervals(stored, &coverage));
    }

    #[test]
    fn manifest_at_object_limit_handles_reverse_order_and_one_ms_holes() {
        let spans: Vec<_> = (0..100_000)
            .rev()
            .map(|i| (1 + 30_000 * i, 30_001 + 30_000 * i))
            .collect();
        let mut coverage: Vec<_> = spans
            .iter()
            .map(|&(start, end)| CoverageRange {
                source_id: "display".into(),
                started_at_ms: start,
                ended_at_ms: end,
                state: CoverageState::Captured,
            })
            .collect();
        let stored = BTreeMap::from([("display".into(), spans)]);
        assert!(matches_recorded_intervals(stored.clone(), &coverage));
        coverage[50_000].ended_at_ms -= 1;
        assert!(!matches_recorded_intervals(stored, &coverage));
    }

    #[test]
    fn manifest_non_captured_coverage_must_match_durable_events() {
        let event = serde_json::json!({
            "sourceId": "display:0",
            "startedAtMs": 5_000,
            "endedAtMs": 8_000,
            "coverageState": "gap"
        });
        let range = coverage_range_from_event("capture.source_state", &event)
            .unwrap()
            .unwrap();
        assert_eq!(range.source_id, "display:0");
        assert_eq!(range.state, CoverageState::Gap);
        assert!(same_coverage_ranges(
            vec![range.clone()],
            vec![range.clone()]
        ));
        assert!(!same_coverage_ranges(vec![], vec![range.clone()]));
        let failure = coverage_range_from_event(
            "capture.source_failure",
            &serde_json::json!({
                "sourceId": "camera:primary",
                "startedAtMs": 9_000,
                "endedAtMs": 10_000,
                "state": "unavailable"
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(failure.state, CoverageState::Unavailable);
        let disappearance_payload = serde_json::json!({
            "sourceId": "display:synthetic-3",
            "startedAtMs": 6_125,
            "endedAtMs": 6_126,
            "state": "unavailable",
            "reason": "deterministic virtual source disappearance"
        });
        let disappearance =
            coverage_range_from_event("capture.source_unavailable", &disappearance_payload)
                .unwrap()
                .unwrap();
        assert_eq!(disappearance.state, CoverageState::Unavailable);
        assert_eq!(disappearance.started_at_ms, 6_125);
        assert_eq!(disappearance.ended_at_ms, 6_126);
        let submitted_disappearance = CoverageRange {
            source_id: "display:synthetic-3".into(),
            started_at_ms: 6_125,
            ended_at_ms: 6_126,
            state: CoverageState::Unavailable,
        };
        assert!(same_coverage_ranges(
            vec![submitted_disappearance],
            vec![disappearance]
        ));

        let gap_payload = serde_json::json!({
            "sourceId": "display:synthetic-3",
            "startedAtMs": 6_000,
            "endedAtMs": 6_251,
            "state": "gap",
            "reason": "deterministic virtual sleep interruption"
        });
        let gap = coverage_range_from_event("capture.coverage_gap", &gap_payload)
            .unwrap()
            .unwrap();
        assert_eq!(gap.state, CoverageState::Gap);
        assert_eq!(gap.started_at_ms, 6_000);
        assert_eq!(gap.ended_at_ms, 6_251);
        let submitted_gap = CoverageRange {
            source_id: "display:synthetic-3".into(),
            started_at_ms: 6_000,
            ended_at_ms: 6_251,
            state: CoverageState::Gap,
        };
        assert!(same_coverage_ranges(vec![submitted_gap], vec![gap]));

        let interrupted = serde_json::json!({
            "reason": "application_restart",
            "sourceIds": ["display:0"],
            "intervalKnown": false
        });
        assert_eq!(
            coverage_range_from_event("capture.interrupted", &interrupted),
            Ok(None)
        );
        assert!(
            coverage_range_from_event(
                "capture.source_unavailable",
                &serde_json::json!({"sourceId":"display:0","startedAtMs":8,"endedAtMs":4})
            )
            .is_err()
        );
    }

    #[test]
    fn deadline_validation_preserves_extended_postgres_years_and_rejects_overflow() {
        let last = time::Date::from_calendar_date(262_142, time::Month::December, 31)
            .unwrap()
            .with_hms(23, 59, 59)
            .unwrap()
            .assume_utc()
            .unix_timestamp();
        assert!(deadline_in_range(last));
        assert!(!deadline_in_range(last + 1));
        assert!(!deadline_in_range(i64::MAX));
        assert!(!deadline_in_range(i64::MIN));
    }

    #[test]
    fn upload_url_expiry_stays_before_parent_deadline() {
        let now = OffsetDateTime::from_unix_timestamp(1_796_126_400).unwrap()
            + time::SignedDuration::milliseconds(900);
        let nearly_expired = now + time::SignedDuration::milliseconds(1_900);
        assert_eq!(safe_upload_url_lifetime(nearly_expired, now, 900), None);

        let short_grant = now + time::SignedDuration::milliseconds(2_900);
        let (ttl, expiry) = safe_upload_url_lifetime(short_grant, now, 900).unwrap();
        assert_eq!(ttl, 1);
        assert_eq!(expiry, now.unix_timestamp() + 1);
        assert!(expiry < short_grant.unix_timestamp());

        let long_grant = now + time::SignedDuration::hours(2);
        assert_eq!(
            safe_upload_url_lifetime(long_grant, now, 900).unwrap().0,
            900
        );
        assert_eq!(safe_upload_url_lifetime(now, now, 900), None);
    }

    #[test]
    fn review_annotation_intervals_are_ordered_and_within_timeline() {
        assert!(annotation_interval_is_valid(0, None, 10_000));
        assert!(annotation_interval_is_valid(500, Some(500), 10_000));
        assert!(annotation_interval_is_valid(500, Some(1_000), 10_000));
        assert!(annotation_interval_is_valid(10_000, Some(10_000), 10_000));
        assert!(!annotation_interval_is_valid(-1, None, 10_000));
        assert!(!annotation_interval_is_valid(10_001, None, 10_000));
        assert!(!annotation_interval_is_valid(500, Some(499), 10_000));
        assert!(!annotation_interval_is_valid(500, Some(10_001), 10_000));
    }

    #[test]
    fn review_annotation_outbox_preserves_point_and_interval_endpoints() {
        let session_id = Uuid::new_v4();
        let annotation_id = Uuid::new_v4();
        let interval = review_annotation_change_payload(
            session_id,
            annotation_id,
            7,
            12_000,
            Some(18_000),
            "reviewer-subject",
        );
        assert_eq!(interval["session_id"], session_id.to_string());
        assert_eq!(interval["annotation_id"], annotation_id.to_string());
        assert_eq!(interval["annotation_sequence"], 7);
        assert_eq!(interval["at_ms"], 12_000);
        assert_eq!(interval["ended_at_ms"], 18_000);

        let point = review_annotation_change_payload(
            session_id,
            annotation_id,
            8,
            20_000,
            None,
            "reviewer-subject",
        );
        assert!(point["ended_at_ms"].is_null());
    }
    use jsonwebtoken::{EncodingKey, Header, encode};

    #[test]
    fn direct_upload_requires_the_registered_sha256_from_storage() {
        let expected = "AQID";
        assert!(direct_upload_integrity_matches(
            42,
            42,
            Some(expected),
            expected
        ));
        assert!(!direct_upload_integrity_matches(
            41,
            42,
            Some(expected),
            expected
        ));
        assert!(!direct_upload_integrity_matches(42, 42, None, expected));
        assert!(!direct_upload_integrity_matches(
            42,
            42,
            Some("BAUG"),
            expected
        ));
    }

    #[test]
    fn fmp4_registration_is_limited_to_its_30_second_capture_window() {
        let registration = |duration_ms, media_profile| EvidenceRegistration {
            object_id: Uuid::new_v4(),
            source_id: "camera:primary".into(),
            segment_index: 0,
            started_at_ms: 1_000,
            ended_at_ms: 1_000 + duration_ms,
            size_bytes: 1,
            content_type: "video/mp4".into(),
            media_profile,
            sha256: "ab".repeat(32),
            content_md5: STANDARD.encode([0_u8; 16]),
        };

        assert!(
            validate_evidence(&registration(
                proctoring_contracts::fmp4::MAX_OBJECT_DURATION_MS,
                Some(proctoring_contracts::fmp4::PROFILE.into()),
            ))
            .is_ok()
        );
        assert!(
            validate_evidence(&registration(
                proctoring_contracts::fmp4::MAX_OBJECT_DURATION_MS + 1,
                Some(proctoring_contracts::fmp4::PROFILE.into()),
            ))
            .is_err()
        );
        // Older clients omit the profile and retain their existing MP4 path.
        assert!(validate_evidence(&registration(300_000, None)).is_ok());
    }

    #[test]
    fn integrity_resolution_rejects_incomplete_or_inconsistent_multipart_metadata() {
        let sha256 = "ab".repeat(32);
        let direct = integrity_verification_for_verified_object(&sha256, None, None).unwrap();
        assert!(matches!(
            direct.whole_object_sha256,
            proctoring_contracts::IntegrityVerificationStatus::ProviderVerified
        ));

        for metadata in [
            Some(("completed", None)),
            Some(("completed", Some(""))),
            Some(("active", Some("etag-2"))),
            Some(("aborted", Some("etag-2"))),
        ] {
            assert!(
                integrity_verification_for_verified_object(
                    &sha256,
                    metadata.and_then(|(_, etag)| etag),
                    metadata
                )
                .is_err()
            );
        }
        let direct_after_multipart_abort = integrity_verification_for_verified_object(
            &sha256,
            Some("direct-provider-etag"),
            Some(("aborted", None)),
        )
        .unwrap();
        assert!(matches!(
            direct_after_multipart_abort.whole_object_sha256,
            proctoring_contracts::IntegrityVerificationStatus::ProviderVerified
        ));
        assert!(
            integrity_verification_for_verified_object(
                &sha256,
                Some("different-etag"),
                Some(("completed", Some("provider-etag-2")))
            )
            .is_err()
        );
    }

    #[test]
    fn integrity_resolution_requires_matching_completed_provider_etag() {
        let sha256 = "cd".repeat(32);
        let resolved = integrity_verification_for_verified_object(
            &sha256,
            Some("provider-etag-3"),
            Some(("completed", Some("provider-etag-3"))),
        )
        .unwrap();
        assert!(matches!(
            resolved.whole_object_sha256,
            proctoring_contracts::IntegrityVerificationStatus::ClientDeclared
        ));
        assert_eq!(resolved.storage_checksum.value, "provider-etag-3");
    }

    fn verifier(path: &[&str]) -> OidcVerifier {
        OidcVerifier {
            issuer: "https://issuer.example".into(),
            audience: "proctoring".into(),
            jwks_url: "https://issuer.example/jwks".into(),
            proctoring_claim_path: path.iter().map(|part| (*part).to_owned()).collect(),
            allowed_algorithms: vec![Algorithm::RS256],
            client: reqwest::Client::new(),
            keys: Arc::new(RwLock::new(None)),
            keys_refresh: Arc::new(Mutex::new(())),
        }
    }

    fn signed_claims(
        issuer: &str,
        audience: &str,
        exp: i64,
        nbf: Option<i64>,
    ) -> serde_json::Value {
        serde_json::json!({
            "iss": issuer,
            "sub": "participant-subject",
            "aud": audience,
            "exp": exp,
            "nbf": nbf,
            "ext": {
                "proctoring": {
                    "schema_version": 1,
                    "entitlements": [{
                        "id": "participant-1",
                        "kind": "participant",
                        "session_id": null,
                        "collection_id": "94bf5865-a762-42e4-bebb-5a8adf48fc67",
                        "scopes": ["session:create", "session:write"],
                        "capture_policy_version": 1,
                        "recording_deadline": 1790000000_i64,
                        "upload_deadline": 1790604800_i64,
                        "retention_deadline": 1795000000_i64
                    }]
                }
            }
        })
    }

    fn sign_test_claims(claims: &serde_json::Value) -> String {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some("oidc-test-key".into());
        encode(
            &header,
            claims,
            &EncodingKey::from_rsa_pem(include_bytes!("testdata/oidc-test-private.pem"))
                .expect("test-only RSA key is valid"),
        )
        .expect("test JWT signs")
    }

    fn test_oidc_verifier(jwks_url: String) -> OidcVerifier {
        OidcVerifier {
            issuer: "https://issuer.example".into(),
            audience: "proctoring".into(),
            jwks_url,
            proctoring_claim_path: vec!["ext".into(), "proctoring".into()],
            allowed_algorithms: vec![Algorithm::RS256],
            client: reqwest::Client::new(),
            keys: Arc::new(RwLock::new(None)),
            keys_refresh: Arc::new(Mutex::new(())),
        }
    }

    #[tokio::test]
    async fn oidc_verifier_accepts_only_signed_current_tokens_for_configured_identity() {
        const JWK_N: &str = "jkebpqyiZwkxeNqEhjlL5ene5CYQF2kuMqqTwTg-3v2aSUW3VKAqlBMwhds1zJV3cDJAr8jRtB-EBXBxMSmnXeBSiAZD44MNGTxNqsqK1ta6B8mlT0pYp9Rx3Cc30rS9jB1P-CMykQUS_ajEO5vmcKxxVlhwQlvOQIZyu1stYprQRJfkg19Z8yHcjt4-tl-0MIL2Ohjp98aUV0SbqRvL4ViV-yXvfkuNUV4LG5EoS_6RmxULnfQb_ssIVPodPM98G3CmRxzTgasITUPZo_sMHE392uglxQ_az-4wrGUlMPZ3uszRwj5ftYOpKWCm9WCcCA3J_rjw9rj5rMV_H8Tybw";
        let jwks = serde_json::json!({
            "keys": [{
                "kid": "oidc-test-key",
                "kty": "RSA",
                "n": JWK_N,
                "e": "AQAB",
                "alg": "RS256",
                "use": "sig"
            }]
        });
        let jwks_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handler_jwks_requests = jwks_requests.clone();
        let app = Router::new().route(
            "/jwks",
            get(move || {
                let jwks = jwks.clone();
                let jwks_requests = handler_jwks_requests.clone();
                async move {
                    jwks_requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    Json(jwks)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let jwks_server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let verifier = test_oidc_verifier(format!("http://{address}/jwks"));
        let now = OffsetDateTime::now_utc().unix_timestamp();

        let valid = sign_test_claims(&signed_claims(
            "https://issuer.example",
            "proctoring",
            now + 300,
            None,
        ));
        let validations =
            futures_util::future::join_all((0..50).map(|_| verifier.validate(&valid))).await;
        assert!(validations.into_iter().all(|result| result.is_ok()));
        assert_eq!(
            jwks_requests.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "concurrent cache misses should share one JWKS refresh"
        );
        let claims = verifier.validate(&valid).await.unwrap();
        assert_eq!(claims.sub, "participant-subject");
        assert_eq!(verifier.proctoring_entitlements(&claims).unwrap().len(), 1);

        let mut unknown_entitlement_field =
            signed_claims("https://issuer.example", "proctoring", now + 300, None);
        unknown_entitlement_field["ext"]["proctoring"]["entitlements"][0]["unexpected"] =
            serde_json::json!(true);
        let unknown_field_token = sign_test_claims(&unknown_entitlement_field);
        let unknown_field_claims = verifier.validate(&unknown_field_token).await.unwrap();
        assert_eq!(
            verifier
                .proctoring_entitlements(&unknown_field_claims)
                .unwrap_err()
                .code,
            "forbidden"
        );

        let wrong_issuer = sign_test_claims(&signed_claims(
            "https://attacker.example",
            "proctoring",
            now + 300,
            None,
        ));
        assert_eq!(
            verifier.validate(&wrong_issuer).await.unwrap_err().code,
            "unauthorized"
        );

        let wrong_audience = sign_test_claims(&signed_claims(
            "https://issuer.example",
            "another-service",
            now + 300,
            None,
        ));
        assert_eq!(
            verifier.validate(&wrong_audience).await.unwrap_err().code,
            "unauthorized"
        );

        let mut blank_subject_claims =
            signed_claims("https://issuer.example", "proctoring", now + 300, None);
        blank_subject_claims["sub"] = serde_json::json!("  \t");
        let blank_subject = sign_test_claims(&blank_subject_claims);
        assert_eq!(
            verifier.validate(&blank_subject).await.unwrap_err().code,
            "unauthorized"
        );

        let expired = sign_test_claims(&signed_claims(
            "https://issuer.example",
            "proctoring",
            now - 5,
            None,
        ));
        assert_eq!(
            verifier.validate(&expired).await.unwrap_err().code,
            "unauthorized"
        );

        let not_yet_valid = sign_test_claims(&signed_claims(
            "https://issuer.example",
            "proctoring",
            now + 300,
            Some(now + 600),
        ));
        assert_eq!(
            verifier.validate(&not_yet_valid).await.unwrap_err().code,
            "unauthorized"
        );

        let mut forged_parts: Vec<String> = valid.split('.').map(str::to_owned).collect();
        let first = forged_parts[2].chars().next().unwrap();
        forged_parts[2].replace_range(0..1, &if first == 'A' { 'B' } else { 'A' }.to_string());
        let forged = forged_parts.join(".");
        assert_eq!(
            verifier.validate(&forged).await.unwrap_err().code,
            "unauthorized"
        );

        let mut hs_header = Header::new(Algorithm::HS256);
        hs_header.kid = Some("oidc-test-key".into());
        let disallowed_algorithm = encode(
            &hs_header,
            &signed_claims("https://issuer.example", "proctoring", now + 300, None),
            &EncodingKey::from_secret(b"not-an-rsa-key"),
        )
        .unwrap();
        assert_eq!(
            verifier
                .validate(&disallowed_algorithm)
                .await
                .unwrap_err()
                .code,
            "unauthorized"
        );
        jwks_server.abort();
    }

    fn host_claims(claim_path: &[&str]) -> HostClaims {
        let claim = serde_json::json!({
            "schema_version": 1,
            "entitlements": [{
                "id": "participant-1",
                "kind": "participant",
                "host_reference": "contest-stage-opaque-reference",
                "session_id": null,
                "collection_id": "94bf5865-a762-42e4-bebb-5a8adf48fc67",
                "scopes": ["session:create", "session:write"],
                "capture_policy_version": 1,
                "recording_deadline": 1790000000_i64,
                "upload_deadline": 1790604800_i64,
                "retention_deadline": 1795000000_i64
            }]
        });
        let mut root = serde_json::Map::new();
        let mut cursor = &mut root;
        for segment in &claim_path[..claim_path.len() - 1] {
            cursor.insert(
                segment.to_string(),
                serde_json::Value::Object(Default::default()),
            );
            cursor = cursor
                .get_mut(*segment)
                .and_then(serde_json::Value::as_object_mut)
                .unwrap();
        }
        cursor.insert(claim_path.last().unwrap().to_string(), claim);
        HostClaims {
            iss: "https://issuer.example".into(),
            sub: "participant-subject".into(),
            aud: Audiences::One("proctoring".into()),
            exp: 1_800_000_000,
            nbf: None,
            additional: root,
        }
    }

    #[test]
    fn playback_url_is_capped_by_short_ttl_and_both_parents() {
        let now = 1_000;
        assert_eq!(playback_url_expiry(now, 9_000, 9_000), Some((1_300, 300)));
        assert_eq!(playback_url_expiry(now, 1_120, 9_000), Some((1_120, 120)));
        assert_eq!(playback_url_expiry(now, 9_000, 1_080), Some((1_080, 80)));
    }

    #[test]
    fn playback_url_is_not_issued_after_either_parent_expires() {
        let now = 1_000;
        assert_eq!(playback_url_expiry(now, now, 9_000), None);
        assert_eq!(playback_url_expiry(now, 9_000, now - 1), None);
    }

    #[test]
    fn reviewers_can_read_active_sessions_but_not_unadmitted_or_revoked_sessions() {
        for status in ["recording", "uploading", "completed"] {
            assert!(review_session_status_allowed(status));
        }
        for status in ["admitted", "revoked", "purged", "unknown"] {
            assert!(!review_session_status_allowed(status));
        }
    }

    #[test]
    fn evolving_review_coverage_distinguishes_pending_playable_and_unavailable_media() {
        assert_eq!(
            review_coverage_state("uploading", "pending"),
            Some(CoverageState::Pending)
        );
        assert_eq!(
            review_coverage_state("verified", "pending"),
            Some(CoverageState::Pending)
        );
        assert_eq!(
            review_coverage_state("verified", "valid"),
            Some(CoverageState::Captured)
        );
        assert_eq!(
            review_coverage_state("verified", "invalid"),
            Some(CoverageState::Unavailable)
        );
        assert_eq!(review_coverage_state("registered", "pending"), None);
    }

    #[test]
    fn entitlement_location_is_configurable_and_versioned() {
        let default_entitlements = verifier(&["ext", "proctoring"])
            .proctoring_entitlements(&host_claims(&["ext", "proctoring"]))
            .unwrap();
        assert_eq!(default_entitlements[0].id, "participant-1");
        assert_eq!(
            default_entitlements[0].host_reference.as_deref(),
            Some("contest-stage-opaque-reference")
        );
        assert_eq!(
            verifier(&["https://beloai.example/claims", "proctoring"])
                .proctoring_entitlements(&host_claims(&[
                    "https://beloai.example/claims",
                    "proctoring"
                ]))
                .unwrap()[0]
                .kind,
            "participant"
        );
    }

    #[test]
    fn host_token_expiry_is_exclusive_and_rejects_unrepresentable_dates() {
        assert!(!host_token_expiry_is_current(1_000, 1_000));
        assert!(host_token_expiry_is_current(1_001, 1_000));
        assert!(!host_token_expiry_is_current(usize::MAX, 1_000));
    }

    #[test]
    fn reviewer_entitlements_reject_participant_and_unrecognized_scopes() {
        let claim_path = ["ext", "proctoring"];
        let verifier = verifier(&claim_path);
        let mut claims = host_claims(&claim_path);
        let entitlement = &mut claims.additional["ext"]["proctoring"]["entitlements"][0];
        entitlement["kind"] = serde_json::json!("reviewer");
        entitlement["scopes"] = serde_json::json!(["review:read", "live:view"]);
        assert!(verifier.proctoring_entitlements(&claims).is_ok());

        for elevated_scope in [
            "session:create",
            "session:write",
            "evidence:write",
            "session:revoke",
            "custom:unknown",
        ] {
            let mut claims = host_claims(&claim_path);
            let entitlement = &mut claims.additional["ext"]["proctoring"]["entitlements"][0];
            entitlement["kind"] = serde_json::json!("reviewer");
            entitlement["scopes"] = serde_json::json!(["review:read", elevated_scope]);
            assert_eq!(
                verifier.proctoring_entitlements(&claims).unwrap_err().code,
                "forbidden",
                "reviewer entitlement must reject {elevated_scope}"
            );
        }
    }

    #[test]
    fn revocation_grants_are_bound_to_the_target_session_and_collection() {
        let session_id = Uuid::from_u128(1);
        let collection_id = Uuid::from_u128(2);
        let other_session_id = Uuid::from_u128(3);
        let other_collection_id = Uuid::from_u128(4);
        let mut grant = verifier(&["ext", "proctoring"])
            .proctoring_entitlements(&host_claims(&["ext", "proctoring"]))
            .unwrap()
            .remove(0);
        grant.kind = "operator".into();
        grant.collection_id = collection_id;
        grant.session_id = Some(session_id);
        grant.scopes = vec!["session:revoke".into()];

        assert!(entitlement_grants_session(
            &grant,
            session_id,
            collection_id,
            "session:revoke"
        ));
        assert!(!entitlement_grants_session(
            &grant,
            other_session_id,
            collection_id,
            "session:revoke"
        ));
        assert!(!entitlement_grants_session(
            &grant,
            session_id,
            other_collection_id,
            "session:revoke"
        ));

        grant.session_id = None;
        assert!(entitlement_grants_session(
            &grant,
            other_session_id,
            collection_id,
            "session:revoke"
        ));
        assert!(!entitlement_grants_session(
            &grant,
            other_session_id,
            other_collection_id,
            "session:revoke"
        ));
        grant.scopes.clear();
        assert!(!entitlement_grants_session(
            &grant,
            session_id,
            collection_id,
            "session:revoke"
        ));

        grant.kind = "reviewer".into();
        grant.session_id = Some(session_id);
        grant.scopes = vec!["review:read".into()];
        assert!(entitlement_grants_session(
            &grant,
            session_id,
            collection_id,
            "review:read"
        ));
        assert!(!entitlement_grants_session(
            &grant,
            session_id,
            other_collection_id,
            "review:read"
        ));
        assert!(!entitlement_grants_session(
            &grant,
            other_session_id,
            collection_id,
            "review:read"
        ));
    }

    #[test]
    fn proctoring_claim_rejects_ambiguous_or_unbounded_entitlement_lists() {
        let claim_path = ["ext", "proctoring"];
        let verifier = verifier(&claim_path);
        let mut claims = host_claims(&claim_path);
        let entitlement = claims.additional["ext"]["proctoring"]["entitlements"][0].clone();
        claims.additional["ext"]["proctoring"]["entitlements"] =
            serde_json::json!([entitlement.clone(), entitlement.clone()]);
        assert_eq!(
            verifier.proctoring_entitlements(&claims).unwrap_err().code,
            "forbidden"
        );

        claims.additional["ext"]["proctoring"]["entitlements"] = serde_json::json!([]);
        assert_eq!(
            verifier.proctoring_entitlements(&claims).unwrap_err().code,
            "forbidden"
        );

        claims.additional["ext"]["proctoring"]["entitlements"] =
            serde_json::Value::Array(vec![entitlement; 257]);
        assert_eq!(
            verifier.proctoring_entitlements(&claims).unwrap_err().code,
            "forbidden"
        );
    }

    #[test]
    fn change_feed_rejects_invalid_cursors_and_out_of_range_page_limits() {
        assert_eq!(change_page_params(None, None, 500).unwrap(), (0, 100));
        assert_eq!(
            change_page_params(Some(7), Some(500), 500).unwrap(),
            (7, 500)
        );
        assert_eq!(
            change_page_params(Some(0), Some(100), 100).unwrap(),
            (0, 100)
        );
        assert_eq!(
            change_page_params(Some(-1), None, 500).unwrap_err().code,
            "invalid_request"
        );
        assert_eq!(
            change_page_params(None, Some(0), 500).unwrap_err().code,
            "invalid_request"
        );
        assert_eq!(
            change_page_params(None, Some(501), 500).unwrap_err().code,
            "invalid_request"
        );
        assert_eq!(
            change_page_params(None, Some(101), 100).unwrap_err().code,
            "invalid_request"
        );
    }

    #[test]
    fn admission_rejects_invalid_participant_scope_deadlines_and_db_overflow() {
        let verifier = verifier(&["ext", "proctoring"]);
        let entitlements = verifier
            .proctoring_entitlements(&host_claims(&["ext", "proctoring"]))
            .unwrap();
        let original = &entitlements[0];
        assert!(participant_entitlement_is_admissible(
            original,
            1_700_000_000
        ));
        assert!(!participant_entitlement_is_admissible(
            original,
            original.recording_deadline
        ));

        let mut changed = Entitlement { ..original.clone() };
        changed.upload_deadline += 1;
        assert!(!participant_entitlement_is_admissible(
            &changed,
            1_700_000_000
        ));

        changed = original.clone();
        changed.recording_deadline = i64::MAX - 100;
        changed.upload_deadline = i64::MAX;
        changed.retention_deadline = i64::MAX;
        assert!(!participant_entitlement_is_admissible(
            &changed,
            1_700_000_000
        ));

        // The upload grace arithmetic itself can be valid while the Unix
        // timestamps remain outside Chrono/PostgreSQL's representable range.
        changed = original.clone();
        changed.recording_deadline = i64::MAX - 7 * 24 * 60 * 60;
        changed.upload_deadline = i64::MAX;
        changed.retention_deadline = i64::MAX;
        assert!(!participant_entitlement_has_valid_shape(&changed));

        changed = original.clone();
        changed.recording_deadline = i64::MIN;
        changed.upload_deadline = i64::MIN + 7 * 24 * 60 * 60;
        changed.retention_deadline = changed.upload_deadline;
        assert!(!participant_entitlement_has_valid_shape(&changed));

        changed = Entitlement { ..original.clone() };
        changed.kind = "reviewer".into();
        assert!(!participant_entitlement_is_admissible(
            &changed,
            1_700_000_000
        ));

        changed = original.clone();
        changed.scopes.retain(|scope| scope != "session:write");
        assert!(!participant_entitlement_is_admissible(
            &changed,
            1_700_000_000
        ));

        changed = original.clone();
        changed.upload_deadline = changed.recording_deadline - 1;
        assert!(!participant_entitlement_is_admissible(
            &changed,
            1_700_000_000
        ));

        changed = original.clone();
        changed.retention_deadline = changed.upload_deadline - 1;
        assert!(!participant_entitlement_is_admissible(
            &changed,
            1_700_000_000
        ));

        changed = original.clone();
        changed.capture_policy_version = i32::MAX as u32 + 1;
        assert!(!participant_entitlement_is_admissible(
            &changed,
            1_700_000_000
        ));

        changed = original.clone();
        changed.scopes.push("   ".into());
        assert!(!participant_entitlement_is_admissible(
            &changed,
            1_700_000_000
        ));

        changed = original.clone();
        changed.scopes.push("x".repeat(129));
        assert!(!participant_entitlement_is_admissible(
            &changed,
            1_700_000_000
        ));

        for elevated_scope in ["session:revoke", "review:read", "custom:unknown"] {
            changed = original.clone();
            changed.scopes.push(elevated_scope.into());
            assert!(
                !participant_entitlement_is_admissible(&changed, 1_700_000_000),
                "participant entitlements must reject {elevated_scope}"
            );
        }

        changed = original.clone();
        changed.scopes.push("session:write".into());
        assert!(!participant_entitlement_is_admissible(
            &changed,
            1_700_000_000
        ));

        changed = original.clone();
        changed
            .scopes
            .extend((0..63).map(|index| format!("custom:{index}")));
        assert!(!participant_entitlement_is_admissible(
            &changed,
            1_700_000_000
        ));
    }

    #[test]
    fn process_risk_policy_requires_scope_and_valid_bounded_basename_rules() {
        let mut entitlement = verifier(&["ext", "proctoring"])
            .proctoring_entitlements(&host_claims(&["ext", "proctoring"]))
            .unwrap()
            .remove(0);
        entitlement.process_risk_policy = Some(ProcessRiskPolicySpec {
            version: "host-policy-2026-01".into(),
            snapshot_interval_secs: 60,
            rules: vec![proctoring_contracts::ProcessRiskRule {
                id: "rule-1".into(),
                executable_names: vec!["example-tool.exe".into()],
            }],
        });
        assert!(!participant_entitlement_is_admissible(
            &entitlement,
            1_700_000_000
        ));

        entitlement.scopes.push("analysis:process-risk".into());
        assert!(participant_entitlement_is_admissible(
            &entitlement,
            1_700_000_000
        ));
        entitlement.process_risk_policy.as_mut().unwrap().rules[0].executable_names[0] =
            "C:\\private\\example-tool.exe".into();
        assert!(!participant_entitlement_is_admissible(
            &entitlement,
            1_700_000_000
        ));

        entitlement.process_risk_policy.as_mut().unwrap().rules[0].executable_names[0] =
            "example-tool.exe".into();
        entitlement
            .process_risk_policy
            .as_mut()
            .unwrap()
            .snapshot_interval_secs = 2;
        assert!(!participant_entitlement_is_admissible(
            &entitlement,
            1_700_000_000
        ));

        entitlement
            .process_risk_policy
            .as_mut()
            .unwrap()
            .snapshot_interval_secs = 60;
        entitlement.process_risk_policy.as_mut().unwrap().rules[0].executable_names = (0..18)
            .map(|index| format!("tool-{index}-{}.exe", "x".repeat(108)))
            .collect();
        assert!(
            entitlement
                .process_risk_policy
                .as_ref()
                .unwrap()
                .serialized_size_bytes()
                .unwrap()
                > MAX_PROCESS_RISK_POLICY_JSON_BYTES
        );
        assert!(!participant_entitlement_is_admissible(
            &entitlement,
            1_700_000_000
        ));
    }

    #[test]
    fn mandatory_admission_requires_explicit_client_support() {
        use proctoring_contracts::{LIVE_POLICY_SUPPORT_HEADER, LIVE_POLICY_SUPPORT_VERSION};
        let mut headers = HeaderMap::new();
        assert!(require_live_policy_support(false, &headers).is_ok());
        let Err(error) = require_live_policy_support(true, &headers) else {
            panic!("mandatory admission accepted a legacy client");
        };
        assert_eq!(error.code, "client_update_required");
        assert_eq!(error.into_response().status(), StatusCode::UPGRADE_REQUIRED);
        headers.insert(LIVE_POLICY_SUPPORT_HEADER, "0".parse().unwrap());
        assert!(require_live_policy_support(true, &headers).is_err());
        headers.insert(
            LIVE_POLICY_SUPPORT_HEADER,
            LIVE_POLICY_SUPPORT_VERSION.parse().unwrap(),
        );
        assert!(require_live_policy_support(true, &headers).is_ok());
    }

    #[test]
    fn live_media_policy_is_host_issued_bounded_and_screen_share_compatible() {
        let mut entitlement = verifier(&["ext", "proctoring"])
            .proctoring_entitlements(&host_claims(&["ext", "proctoring"]))
            .unwrap()
            .remove(0);
        assert!(participant_entitlement_has_valid_shape(&entitlement));
        assert_eq!(entitlement.live_media_policy, None);

        entitlement.live_media_policy = Some(LiveMediaPolicy {
            required: false,
            version: 7,
            allowed_sources: vec![LiveMediaSource::ScreenShare, LiveMediaSource::Microphone],
        });
        assert!(!participant_entitlement_has_valid_shape(&entitlement));
        entitlement.scopes.push("live:publish".into());
        assert!(participant_entitlement_has_valid_shape(&entitlement));

        entitlement
            .live_media_policy
            .as_mut()
            .unwrap()
            .allowed_sources = vec![LiveMediaSource::Microphone];
        assert!(!participant_entitlement_has_valid_shape(&entitlement));
        entitlement
            .live_media_policy
            .as_mut()
            .unwrap()
            .allowed_sources = vec![
            LiveMediaSource::ScreenShare,
            LiveMediaSource::Microphone,
            LiveMediaSource::Microphone,
        ];
        assert!(!participant_entitlement_has_valid_shape(&entitlement));
    }

    #[test]
    fn admission_retry_requires_the_original_entitlement_binding() {
        let entitlements = verifier(&["ext", "proctoring"])
            .proctoring_entitlements(&host_claims(&["ext", "proctoring"]))
            .unwrap();
        let entitlement = &entitlements[0];
        let mut persisted = PersistedAdmissionBinding {
            entitlement_id: entitlement.id.clone(),
            capture_policy_version: entitlement.capture_policy_version as i32,
            recording_deadline: OffsetDateTime::from_unix_timestamp(entitlement.recording_deadline)
                .unwrap(),
            upload_deadline: OffsetDateTime::from_unix_timestamp(entitlement.upload_deadline)
                .unwrap(),
            retention_deadline: OffsetDateTime::from_unix_timestamp(entitlement.retention_deadline)
                .unwrap(),
            subject: "participant-subject".into(),
            host_reference: entitlement.host_reference.clone(),
            collection_id: entitlement.collection_id,
            scopes: entitlement.scopes.clone(),
            process_risk_policy: None,
            live_media_policy: LiveMediaPolicy::default(),
            device_policy: Default::default(),
            recovery_policy: Default::default(),
        };
        assert!(admission_binding_matches(entitlement, &persisted));
        persisted.recovery_policy.screen_ocr = true;
        assert!(!admission_binding_matches(&entitlement, &persisted));
        persisted.recovery_policy = Default::default();
        persisted.device_policy.require_camera = false;
        assert!(!admission_binding_matches(entitlement, &persisted));
        persisted.device_policy = Default::default();
        persisted.live_media_policy = LiveMediaPolicy {
            required: false,
            version: 1,
            allowed_sources: vec![LiveMediaSource::ScreenShare],
        };
        assert!(admission_binding_matches(entitlement, &persisted));
        persisted.live_media_policy = LiveMediaPolicy::default();

        let mut policy_entitlement = entitlement.clone();
        policy_entitlement
            .scopes
            .push("analysis:process-risk".into());
        policy_entitlement.process_risk_policy = Some(ProcessRiskPolicySpec {
            version: "policy-2026-01".into(),
            snapshot_interval_secs: 60,
            rules: vec![proctoring_contracts::ProcessRiskRule {
                id: "rule-1".into(),
                executable_names: vec!["example-tool.exe".into()],
            }],
        });
        let mut policy_persisted = PersistedAdmissionBinding {
            entitlement_id: policy_entitlement.id.clone(),
            capture_policy_version: policy_entitlement.capture_policy_version as i32,
            recording_deadline: persisted.recording_deadline,
            upload_deadline: persisted.upload_deadline,
            retention_deadline: persisted.retention_deadline,
            subject: persisted.subject.clone(),
            host_reference: policy_entitlement.host_reference.clone(),
            collection_id: policy_entitlement.collection_id,
            scopes: policy_entitlement.scopes.clone(),
            process_risk_policy: policy_entitlement
                .process_risk_policy
                .as_ref()
                .map(serde_json::to_value)
                .transpose()
                .unwrap(),
            device_policy: policy_entitlement.device_policy,
            recovery_policy: policy_entitlement.recovery_policy,
            live_media_policy: policy_entitlement
                .live_media_policy
                .clone()
                .unwrap_or_default(),
        };
        assert!(admission_binding_matches(
            &policy_entitlement,
            &policy_persisted
        ));
        policy_entitlement.live_media_policy = Some(LiveMediaPolicy {
            required: false,
            version: 2,
            allowed_sources: vec![LiveMediaSource::ScreenShare, LiveMediaSource::Microphone],
        });
        assert!(!admission_binding_matches(
            &policy_entitlement,
            &policy_persisted
        ));
        policy_entitlement.live_media_policy = None;
        policy_entitlement
            .process_risk_policy
            .as_mut()
            .unwrap()
            .version = "policy-2026-02".into();
        assert!(!admission_binding_matches(
            &policy_entitlement,
            &policy_persisted
        ));
        policy_persisted.process_risk_policy = policy_entitlement
            .process_risk_policy
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .unwrap();
        assert!(admission_binding_matches(
            &policy_entitlement,
            &policy_persisted
        ));

        let mut changed = Entitlement {
            scopes: vec!["session:write".into(), "session:create".into()],
            ..entitlement.clone()
        };
        assert!(admission_binding_matches(&changed, &persisted));

        changed.collection_id = Uuid::new_v4();
        assert!(!admission_binding_matches(&changed, &persisted));
        changed.collection_id = entitlement.collection_id;
        changed.upload_deadline += 1;
        assert!(!admission_binding_matches(&changed, &persisted));
        changed.upload_deadline = entitlement.upload_deadline;
        changed.scopes.push("session:revoke".into());
        assert!(!admission_binding_matches(&changed, &persisted));
    }
}
