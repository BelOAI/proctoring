use std::sync::Arc;
use std::{env, net::SocketAddr, time::Duration};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header::AUTHORIZATION},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use proctoring_contracts::LiveMediaPolicy;
use proctoring_entitlements::{
    ProcessRiskPolicySpec, TrustedParticipantPolicy, UPLOAD_GRACE_SECONDS,
    build_participant_entitlement,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{
    FromRow, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use subtle::ConstantTimeEq;
use time::OffsetDateTime;
use tokio::{net::TcpListener, sync::Semaphore};
use uuid::Uuid;

const MAX_SERVICE_TOKEN_BYTES: usize = 4096;
const MAX_REQUEST_BYTES: usize = 16 * 1024;

#[derive(Clone)]
struct AppState {
    db: PgPool,
    service_token_digest: [u8; 32],
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PrepareRequest {
    subject: String,
    tour_id: Uuid,
}

#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct ProctoringClaim {
    schema_version: u32,
    entitlements: Vec<proctoring_entitlements::ParticipantEntitlement>,
}

#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct ErrorBody {
    error: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Denial {
    Unauthorized,
    BadRequest,
    Ineligible,
    RecordingClosed,
    RetentionUnavailable,
    PlatformUnavailable,
}

impl Denial {
    fn status(self) -> StatusCode {
        match self {
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::BadRequest => StatusCode::BAD_REQUEST,
            Self::Ineligible | Self::RecordingClosed => StatusCode::FORBIDDEN,
            Self::RetentionUnavailable | Self::PlatformUnavailable => {
                StatusCode::SERVICE_UNAVAILABLE
            }
        }
    }

    fn code(self) -> &'static str {
        match self {
            Self::Unauthorized => "unauthorized",
            Self::BadRequest => "invalid_request",
            Self::Ineligible => "ineligible",
            Self::RecordingClosed => "recording_closed",
            Self::RetentionUnavailable => "retention_unavailable",
            Self::PlatformUnavailable => "platform_unavailable",
        }
    }
}

impl IntoResponse for Denial {
    fn into_response(self) -> Response {
        let mut response = (self.status(), Json(ErrorBody { error: self.code() })).into_response();
        if self == Self::Unauthorized {
            response.headers_mut().insert(
                axum::http::header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Bearer"),
            );
        }
        response
    }
}

#[derive(FromRow)]
struct EligibilityRow {
    entitlement_id: Uuid,
    subject: String,
    collection_id: Uuid,
    host_reference: String,
    eligible: bool,
    consented_at: Option<OffsetDateTime>,
    consent_revoked_at: Option<OffsetDateTime>,
    recording_opens_at: OffsetDateTime,
    recording_deadline: OffsetDateTime,
    retention_deadline: Option<OffsetDateTime>,
    scopes: Vec<String>,
    capture_policy_version: i32,
    process_risk_policy: Option<Value>,
    live_media_policy: Option<Value>,
    device_policy: Value,
    recovery_policy: Value,
}

#[derive(Debug, PartialEq, Eq)]
struct ResolvedDeadline {
    upload_deadline: i64,
    retention_deadline: i64,
}

fn validate_service_token(headers: &HeaderMap, expected_digest: &[u8; 32]) -> Result<(), Denial> {
    let Some(raw) = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    else {
        return Err(Denial::Unauthorized);
    };
    let Some(token) = raw.strip_prefix("Bearer ") else {
        return Err(Denial::Unauthorized);
    };
    if token.is_empty() || token.len() > MAX_SERVICE_TOKEN_BYTES {
        return Err(Denial::Unauthorized);
    }
    let presented_digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
    if bool::from(presented_digest.ct_eq(expected_digest)) {
        Ok(())
    } else {
        Err(Denial::Unauthorized)
    }
}

fn resolve_deadlines(
    recording_deadline: i64,
    retention_deadline: Option<i64>,
    now: i64,
) -> Result<ResolvedDeadline, Denial> {
    if recording_deadline <= now {
        return Err(Denial::RecordingClosed);
    }
    let upload_deadline = recording_deadline
        .checked_add(UPLOAD_GRACE_SECONDS)
        .ok_or(Denial::PlatformUnavailable)?;
    let retention_deadline = retention_deadline.ok_or(Denial::RetentionUnavailable)?;
    if retention_deadline < upload_deadline {
        return Err(Denial::RetentionUnavailable);
    }
    Ok(ResolvedDeadline {
        upload_deadline,
        retention_deadline,
    })
}

fn parse_optional<T: for<'de> Deserialize<'de>>(value: Option<Value>) -> Result<Option<T>, Denial> {
    value
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| Denial::PlatformUnavailable)
}

fn issue_claim(
    row: EligibilityRow,
    subject: String,
    now: OffsetDateTime,
) -> Result<ProctoringClaim, Denial> {
    if row.subject != subject {
        return Err(Denial::PlatformUnavailable);
    }
    let consent_is_current = row.consented_at.is_some_and(|consented_at| {
        row.consent_revoked_at
            .is_none_or(|revoked_at| consented_at > revoked_at)
    });
    if !row.eligible || !consent_is_current {
        return Err(Denial::Ineligible);
    }
    if now < row.recording_opens_at {
        return Err(Denial::RecordingClosed);
    }
    let deadlines = resolve_deadlines(
        row.recording_deadline.unix_timestamp(),
        row.retention_deadline
            .map(|deadline| deadline.unix_timestamp()),
        now.unix_timestamp(),
    )?;
    let process_risk_policy: Option<ProcessRiskPolicySpec> =
        parse_optional(row.process_risk_policy)?;
    let live_media_policy: Option<LiveMediaPolicy> = parse_optional(row.live_media_policy)?;
    let claim = build_participant_entitlement(
        TrustedParticipantPolicy {
            subject,
            entitlement_id: row.entitlement_id.to_string(),
            host_reference: row.host_reference,
            collection_id: row.collection_id,
            scopes: row.scopes,
            capture_policy_version: u32::try_from(row.capture_policy_version)
                .map_err(|_| Denial::PlatformUnavailable)?,
            recording_deadline: row.recording_deadline.unix_timestamp(),
            retention_deadline: deadlines.retention_deadline,
            process_risk_policy,
            live_media_policy,
            recovery_policy: serde_json::from_value(row.recovery_policy)
                .map_err(|_| Denial::PlatformUnavailable)?,
            device_policy: serde_json::from_value(row.device_policy)
                .map_err(|_| Denial::PlatformUnavailable)?,
        },
        now.unix_timestamp(),
    )
    .map_err(|error| match error {
        proctoring_entitlements::EntitlementBuildError::RecordingDeadlineElapsed => {
            Denial::RecordingClosed
        }
        proctoring_entitlements::EntitlementBuildError::RetentionBeforeUploadDeadline => {
            Denial::RetentionUnavailable
        }
        _ => Denial::PlatformUnavailable,
    })?;
    let entitlements = claim.claim.entitlements;
    debug_assert_eq!(
        entitlements
            .first()
            .map(|entitlement| entitlement.upload_deadline),
        Some(deadlines.upload_deadline)
    );
    Ok(ProctoringClaim {
        schema_version: claim.claim.schema_version,
        entitlements,
    })
}

async fn prepare(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: Result<Json<PrepareRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<ProctoringClaim>, Denial> {
    validate_service_token(&headers, &state.service_token_digest)?;
    let Json(request) = request.map_err(|_| Denial::BadRequest)?;
    if request.subject.trim().is_empty() || request.subject.len() > 256 {
        return Err(Denial::BadRequest);
    }
    let row = sqlx::query_as::<_, EligibilityRow>(
        "SELECT entitlement_id,subject,collection_id,host_reference,eligible,consented_at,consent_revoked_at,recording_opens_at,recording_deadline,retention_deadline,scopes,capture_policy_version,process_risk_policy,live_media_policy,device_policy,recovery_policy FROM platform_proctoring_eligibility WHERE subject=$1 AND tour_id=$2",
    )
    .bind(&request.subject)
    .bind(request.tour_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|_| Denial::PlatformUnavailable)?
    .ok_or(Denial::Ineligible)?;

    issue_claim(row, request.subject, OffsetDateTime::now_utc()).map(Json)
}

async fn healthz() -> &'static str {
    "ok"
}

async fn readyz(State(state): State<AppState>) -> Result<&'static str, Denial> {
    sqlx::query("SELECT 1")
        .execute(&state.db)
        .await
        .map_err(|_| Denial::PlatformUnavailable)?;
    Ok("ready")
}

fn app(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route(
            "/internal/proctoring/v1/entitlements/prepare",
            post(prepare),
        )
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .layer(middleware::from_fn_with_state(
            Arc::new(Semaphore::new(64)),
            limit_api_work,
        ))
        .with_state(state)
}

async fn limit_api_work(
    State(slots): State<Arc<Semaphore>>,
    request: Request,
    next: Next,
) -> Response {
    let Ok(_permit) = slots.clone().try_acquire_owned() else {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(ErrorBody {
                error: "too_many_requests",
            }),
        )
            .into_response();
    };
    next.run(request).await
}

fn required_env(key: &str) -> Result<String, String> {
    env::var(key).map_err(|_| format!("{key} is required"))
}

fn migrations_skipped() -> Result<bool, String> {
    match env::var("SKIP_MIGRATIONS") {
        Ok(value) if value.eq_ignore_ascii_case("true") => Ok(true),
        Ok(value) if value.is_empty() || value.eq_ignore_ascii_case("false") => Ok(false),
        Ok(_) => Err("SKIP_MIGRATIONS must be true or false".to_owned()),
        Err(env::VarError::NotPresent) => Ok(false),
        Err(error) => Err(format!("could not read SKIP_MIGRATIONS: {error}")),
    }
}

async fn apply_migrations(database_url: &str) -> Result<(), Box<dyn std::error::Error>> {
    let db = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(5))
        .connect_with(database_url.parse::<PgConnectOptions>()?)
        .await?;
    sqlx::migrate!("./migrations").run(&db).await?;
    let version: i64 =
        sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations WHERE success")
            .fetch_one(&db)
            .await?;
    tracing::info!(
        schema_version = version,
        "entitlement database migration verified"
    );
    db.close().await;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let args = env::args().skip(1).collect::<Vec<_>>();
    if args.as_slice() == ["migrate"] {
        apply_migrations(&required_env("DATABASE_URL")?).await?;
        tracing::info!("platform entitlement database migrations applied");
        return Ok(());
    }
    if !args.is_empty() {
        return Err("usage: proctoring-platform-entitlements [migrate]".into());
    }
    let database_url = required_env("DATABASE_URL")?;
    let service_token = required_env("HYDRA_CONSENT_SERVICE_TOKEN")?;
    if service_token.len() < 32 || service_token.len() > MAX_SERVICE_TOKEN_BYTES {
        return Err("HYDRA_CONSENT_SERVICE_TOKEN must be between 32 and 4096 bytes".into());
    }
    let bind: SocketAddr = env::var("BIND_ADDRESS")
        .unwrap_or_else(|_| "0.0.0.0:8080".to_owned())
        .parse()?;
    let connect_options = database_url.parse::<PgConnectOptions>()?;
    let db = PgPoolOptions::new()
        .max_connections(10)
        .acquire_timeout(Duration::from_secs(2))
        .after_connect(|connection, _metadata| {
            Box::pin(async move {
                sqlx::query("SET statement_timeout = '2000ms'")
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect_with(connect_options)
        .await?;
    if !migrations_skipped()? {
        sqlx::migrate!("./migrations").run(&db).await?;
    }
    let digest = Sha256::digest(service_token.as_bytes()).into();
    let state = AppState {
        db,
        service_token_digest: digest,
    };
    let listener = TcpListener::bind(bind).await?;
    tracing::info!(%bind, "platform entitlement API listening");
    axum::serve(listener, app(state)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bearer(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {value}")).unwrap(),
        );
        headers
    }

    fn policy_row(now: OffsetDateTime) -> EligibilityRow {
        EligibilityRow {
            entitlement_id: Uuid::new_v4(),
            subject: "subject".to_owned(),
            collection_id: Uuid::new_v4(),
            host_reference: "host-recording-ref".to_owned(),
            eligible: true,
            consented_at: Some(now),
            consent_revoked_at: None,
            recording_opens_at: now - time::SignedDuration::minutes(5),
            recording_deadline: now + time::SignedDuration::hours(2),
            retention_deadline: Some(now + time::SignedDuration::days(9)),
            scopes: vec![
                "session:create".to_owned(),
                "session:write".to_owned(),
                "evidence:write".to_owned(),
            ],
            capture_policy_version: 1,
            process_risk_policy: None,
            live_media_policy: None,
            device_policy: serde_json::json!({}),
            recovery_policy: serde_json::json!({}),
        }
    }

    #[test]
    fn service_token_is_required_and_verified_without_plaintext_comparison() {
        let expected: [u8; 32] = Sha256::digest(b"0123456789abcdef0123456789abcdef").into();
        assert!(
            validate_service_token(&bearer("0123456789abcdef0123456789abcdef"), &expected).is_ok()
        );
        assert_eq!(
            validate_service_token(&bearer("wrong-token"), &expected),
            Err(Denial::Unauthorized)
        );
        assert_eq!(
            validate_service_token(&HeaderMap::new(), &expected),
            Err(Denial::Unauthorized)
        );
    }

    #[test]
    fn upload_deadline_is_exactly_seven_days_after_recording_deadline() {
        let recording_deadline = 1_900_000_000;
        let deadlines = resolve_deadlines(
            recording_deadline,
            Some(recording_deadline + UPLOAD_GRACE_SECONDS),
            recording_deadline - 60,
        )
        .unwrap();
        assert_eq!(deadlines.upload_deadline, recording_deadline + 604_800);
        assert_eq!(deadlines.retention_deadline, recording_deadline + 604_800);
    }

    #[test]
    fn closed_recording_and_missing_or_short_retention_fail_closed() {
        let now = 1_900_000_000;
        assert_eq!(
            resolve_deadlines(now, Some(now + UPLOAD_GRACE_SECONDS), now),
            Err(Denial::RecordingClosed)
        );
        assert_eq!(
            resolve_deadlines(now + 100, None, now),
            Err(Denial::RetentionUnavailable)
        );
        assert_eq!(
            resolve_deadlines(now + 100, Some(now + 100 + UPLOAD_GRACE_SECONDS - 1), now),
            Err(Denial::RetentionUnavailable)
        );
    }

    #[test]
    fn overflow_does_not_wrap_an_authoritative_deadline() {
        assert_eq!(
            resolve_deadlines(i64::MAX, Some(i64::MAX), 1),
            Err(Denial::PlatformUnavailable)
        );
    }

    #[test]
    fn only_currently_consented_eligible_rows_issue_a_claim() {
        let now = OffsetDateTime::now_utc();
        let mut row = policy_row(now);
        row.eligible = false;
        assert!(matches!(
            issue_claim(row, "subject".into(), now),
            Err(Denial::Ineligible)
        ));

        let mut row = policy_row(now);
        row.consented_at = None;
        assert!(matches!(
            issue_claim(row, "subject".into(), now),
            Err(Denial::Ineligible)
        ));

        let mut row = policy_row(now);
        row.consent_revoked_at = Some(now);
        assert!(matches!(
            issue_claim(row, "subject".into(), now),
            Err(Denial::Ineligible)
        ));

        let mut row = policy_row(now);
        row.consent_revoked_at = Some(now - time::SignedDuration::seconds(1));
        assert!(issue_claim(row, "subject".into(), now).is_ok());

        let mut row = policy_row(now);
        row.recording_opens_at = now + time::SignedDuration::seconds(1);
        assert!(matches!(
            issue_claim(row, "subject".into(), now),
            Err(Denial::RecordingClosed)
        ));
    }

    #[test]
    fn issued_claim_preserves_epoch_seconds_across_offsets_and_subseconds() {
        let seconds = 1_796_126_400;
        let now = OffsetDateTime::from_unix_timestamp(seconds).unwrap()
            + time::SignedDuration::milliseconds(999);
        let local = now.to_offset(time::UtcOffset::from_hms(5, 30, 0).unwrap());
        let claim = issue_claim(policy_row(local), "subject".into(), now).unwrap();
        let wire = serde_json::to_value(claim).unwrap();
        let grant = &wire["entitlements"][0];
        assert_eq!(grant["recording_deadline"], seconds + 7200);
        assert_eq!(
            grant["upload_deadline"],
            seconds + 7200 + UPLOAD_GRACE_SECONDS
        );
        assert_eq!(grant["retention_deadline"], seconds + 9 * 86400);
    }

    #[test]
    fn issued_claim_uses_platform_references_and_server_derived_upload_deadline() {
        let now = OffsetDateTime::now_utc();
        let row = policy_row(now);
        let collection_id = row.collection_id;
        let host_reference = row.host_reference.clone();
        let recording_deadline = row.recording_deadline.unix_timestamp();
        let claim = issue_claim(row, "subject".into(), now).unwrap();
        let entitlement = &claim.entitlements[0];
        assert_eq!(claim.schema_version, 1);
        assert_eq!(entitlement.collection_id, collection_id);
        assert_eq!(
            entitlement.host_reference.as_deref(),
            Some(host_reference.as_str())
        );
        assert_eq!(entitlement.recording_deadline, recording_deadline);
        assert_eq!(
            entitlement.upload_deadline,
            recording_deadline + UPLOAD_GRACE_SECONDS
        );
        assert!(entitlement.retention_deadline >= entitlement.upload_deadline);
        assert_eq!(entitlement.session_id, None);
    }

    #[test]
    fn malformed_device_policy_denies_issuance() {
        let now = OffsetDateTime::now_utc();
        for invalid in [
            serde_json::json!(null),
            serde_json::json!({"strict":"false"}),
            serde_json::json!({"optional":true}),
        ] {
            let mut row = policy_row(now);
            row.device_policy = invalid;
            assert!(matches!(
                issue_claim(row, "subject".into(), now),
                Err(Denial::PlatformUnavailable)
            ));
        }
    }

    #[test]
    fn malformed_trusted_scopes_do_not_mint_a_claim() {
        let now = OffsetDateTime::now_utc();
        let mut row = policy_row(now);
        row.scopes.push("review:admin".into());
        assert!(matches!(
            issue_claim(row, "subject".into(), now),
            Err(Denial::PlatformUnavailable)
        ));
    }

    #[test]
    fn subject_mismatch_and_invalid_live_media_policy_fail_closed() {
        let now = OffsetDateTime::now_utc();
        let row = policy_row(now);
        assert!(matches!(
            issue_claim(row, "other-subject".into(), now),
            Err(Denial::PlatformUnavailable)
        ));

        let mut row = policy_row(now);
        row.scopes.push("live:publish".into());
        row.live_media_policy = Some(serde_json::json!({
            "version": 1,
            "allowed_sources": ["screen_share", "screen_share"]
        }));
        assert!(matches!(
            issue_claim(row, "subject".into(), now),
            Err(Denial::PlatformUnavailable)
        ));
    }

    #[tokio::test]
    async fn disposable_postgres_migration_and_policy_projection_round_trip() {
        let Ok(database_url) = env::var("PLATFORM_ENTITLEMENTS_TEST_DATABASE_URL") else {
            eprintln!(
                "PLATFORM_ENTITLEMENTS_TEST_DATABASE_URL is unset; skipping PostgreSQL acceptance test"
            );
            return;
        };
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .connect(&database_url)
            .await
            .expect("connect disposable PostgreSQL database");
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .expect("apply Platform entitlement migration");

        let mut tx = pool.begin().await.expect("begin fixture transaction");
        let now = OffsetDateTime::now_utc();
        let subject = format!("migration-acceptance-{}", Uuid::new_v4());
        let tour_id = Uuid::new_v4();
        let collection_id = Uuid::new_v4();
        let host_reference = "migration-acceptance-recording";
        let recording_deadline = now + time::SignedDuration::hours(2);
        let retention_deadline = recording_deadline + time::SignedDuration::days(7);
        sqlx::query("INSERT INTO platform_proctoring_eligibility(subject,tour_id,collection_id,host_reference,eligible,consented_at,recording_opens_at,recording_deadline,retention_deadline,scopes,capture_policy_version,device_policy,recovery_policy) VALUES($1,$2,$3,$4,TRUE,$5,$6,$7,$8,$9,1,$10,jsonb_build_object('screen_ocr',TRUE))")
            .bind(&subject)
            .bind(tour_id)
            .bind(collection_id)
            .bind(host_reference)
            .bind(now - time::SignedDuration::minutes(1))
            .bind(now - time::SignedDuration::minutes(5))
            .bind(recording_deadline)
            .bind(retention_deadline)
            .bind(vec!["session:create", "session:write", "evidence:write"])
            .bind(serde_json::json!({"require_microphone":false,"strict":false}))
            .execute(&mut *tx)
            .await
            .expect("insert normalized host eligibility");
        let row = sqlx::query_as::<_, EligibilityRow>(
            "SELECT entitlement_id,subject,collection_id,host_reference,eligible,consented_at,consent_revoked_at,recording_opens_at,recording_deadline,retention_deadline,scopes,capture_policy_version,process_risk_policy,live_media_policy,device_policy,recovery_policy FROM platform_proctoring_eligibility WHERE subject=$1 AND tour_id=$2",
        )
        .bind(&subject)
        .bind(tour_id)
        .fetch_one(&mut *tx)
        .await
        .expect("load normalized host eligibility");
        let claim = issue_claim(row, subject, now).expect("mint deadline-bound claim");
        let entitlement = &claim.entitlements[0];
        assert_eq!(entitlement.collection_id, collection_id);
        assert_eq!(entitlement.host_reference.as_deref(), Some(host_reference));
        assert!(entitlement.recovery_policy.screen_ocr);
        assert!(!entitlement.recovery_policy.face_presence);
        assert!(entitlement.device_policy.require_camera);
        assert!(!entitlement.device_policy.require_microphone);
        assert!(!entitlement.device_policy.strict);
        assert_eq!(
            serde_json::to_value(entitlement).unwrap()["device_policy"]["strict"],
            false
        );
        assert_eq!(
            entitlement.upload_deadline,
            recording_deadline.unix_timestamp() + UPLOAD_GRACE_SECONDS
        );
        assert_eq!(
            entitlement.retention_deadline,
            retention_deadline.unix_timestamp()
        );
        tx.rollback().await.expect("rollback fixture row");
        pool.close().await;
    }
}
