//! PostgreSQL-backed, at-least-once queue for post-session analysis.

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::sync::Arc;
use time::OffsetDateTime;
use uuid::Uuid;

const LEASE_SECONDS: i64 = 120;
const TASK_CREDENTIAL_SECONDS: i64 = 900;
const MAX_ATTEMPTS: i32 = 5;

#[derive(Clone)]
pub struct AnalysisJobsState {
    db: PgPool,
    worker_secret: Arc<Vec<u8>>,
    credential_key: Arc<Vec<u8>>,
}

impl AnalysisJobsState {
    pub fn new(db: PgPool, worker_secret: Vec<u8>, credential_key: Arc<Vec<u8>>) -> Self {
        Self {
            db,
            worker_secret: Arc::new(worker_secret),
            credential_key,
        }
    }
}

#[derive(Debug, Serialize)]
struct JobError {
    code: &'static str,
    message: &'static str,
}

impl IntoResponse for JobError {
    fn into_response(self) -> Response {
        let status = match self.code {
            "unauthorized" => StatusCode::UNAUTHORIZED,
            "not_found" => StatusCode::NOT_FOUND,
            "conflict" => StatusCode::CONFLICT,
            "invalid_request" => StatusCode::BAD_REQUEST,
            _ => StatusCode::SERVICE_UNAVAILABLE,
        };
        (status, Json(self)).into_response()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerRequest {
    #[serde(default)]
    recovery_v1: bool,
    worker_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JobRequest {
    worker_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FailRequest {
    worker_id: Uuid,
    error_code: String,
}

#[derive(Serialize)]
pub struct ClaimedJob {
    pub id: Uuid,
    pub session_id: Uuid,
    pub collection_id: Uuid,
    pub profile_version: i32,
    pub retention_deadline: i64,
    pub lease_expires_at: i64,
    pub task_credential: String,
}

#[derive(Serialize)]
struct ClaimResponse {
    job: Option<ClaimedJob>,
}

#[derive(Serialize)]
struct HeartbeatResponse {
    lease_expires_at: i64,
    task_credential: String,
}

#[derive(Serialize)]
struct TransitionResponse {
    state: &'static str,
    attempt_count: i32,
}

pub fn router(state: AnalysisJobsState) -> Router {
    Router::new()
        .route("/jobs/claim", post(claim))
        .route("/jobs/{job_id}/heartbeat", post(heartbeat))
        .route("/jobs/{job_id}/complete", post(complete))
        .route("/jobs/{job_id}/fail", post(fail))
        .layer(DefaultBodyLimit::max(4096))
        .with_state(state)
}

fn authorize_worker(state: &AnalysisJobsState, headers: &HeaderMap) -> Result<(), JobError> {
    let token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or(JobError {
            code: "unauthorized",
            message: "Worker authentication failed",
        })?;
    if constant_time_equal(token.as_bytes(), state.worker_secret.as_slice()) {
        Ok(())
    } else {
        Err(JobError {
            code: "unauthorized",
            message: "Worker authentication failed",
        })
    }
}

fn constant_time_equal(left: &[u8], right: &[u8]) -> bool {
    let mut difference = left.len() ^ right.len();
    for index in 0..left.len().max(right.len()) {
        difference |= usize::from(
            left.get(index).copied().unwrap_or(0) ^ right.get(index).copied().unwrap_or(0),
        );
    }
    difference == 0
}

fn token_hash(state: &AnalysisJobsState, token: &str) -> String {
    hex::encode(Sha256::digest(
        [state.credential_key.as_slice(), token.as_bytes()].concat(),
    ))
}

fn new_task_credential() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

async fn issue_task_credential(
    state: &AnalysisJobsState,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job_id: Uuid,
) -> Result<(String, i64), JobError> {
    let token = new_task_credential();
    let hash = token_hash(state, &token);
    let expires_at = sqlx::query_scalar::<_, i64>(
        "INSERT INTO analysis_task_credentials(token_hash,job_id,worker_id,expires_at)
         SELECT $1,$2,j.worker_id,LEAST(now()+($3::bigint * interval '1 second'),s.retention_deadline)
         FROM analysis_jobs j JOIN sessions s ON s.id=j.session_id
         WHERE j.id=$2 AND s.status='completed' AND s.retention_deadline>now()
         RETURNING extract(epoch from expires_at)::bigint",
    )
    .bind(hash)
    .bind(job_id)
    .bind(TASK_CREDENTIAL_SECONDS)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|_| unavailable())?
    .ok_or_else(|| JobError {
        code: "conflict",
        message: "Analysis task is no longer available",
    })?;
    Ok((token, expires_at))
}

async fn claim(
    State(state): State<AnalysisJobsState>,
    headers: HeaderMap,
    Json(body): Json<WorkerRequest>,
) -> Result<Json<ClaimResponse>, JobError> {
    authorize_worker(&state, &headers)?;
    let mut tx = state.db.begin().await.map_err(|_| unavailable())?;
    expire_retained_jobs(&mut tx).await?;
    sqlx::query(
        "DELETE FROM analysis_task_credentials c USING analysis_jobs j
         WHERE c.job_id=j.id AND j.state='leased' AND j.lease_expires_at<=now()",
    )
    .execute(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    sqlx::query(
        "UPDATE analysis_jobs SET state=CASE WHEN attempt_count >= $1 THEN 'dead_letter' ELSE 'retry' END,
           worker_id=NULL,lease_expires_at=NULL,next_attempt_at=now(),updated_at=now()
         WHERE state='leased' AND lease_expires_at<=now()",
    )
    .bind(MAX_ATTEMPTS)
    .execute(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    let candidate = sqlx::query_as::<_, (Uuid, Uuid, Uuid, i32, i64)>(
        "SELECT j.id,j.session_id,j.collection_id,j.profile_version,
                extract(epoch from s.retention_deadline)::bigint
         FROM analysis_jobs j JOIN sessions s ON s.id=j.session_id
         WHERE s.status='completed' AND s.storage_status='complete' AND j.collection_id=s.collection_id
           AND NOT EXISTS (SELECT 1 FROM evidence_objects e WHERE e.session_id=s.id AND e.state='verified' AND e.media_validation_status='pending')
           AND s.media_validation_status IN ('complete','failed')
           AND s.retention_deadline>now()
           AND ((j.state IN ('queued','retry') AND j.next_attempt_at<=now())
             OR (j.state='leased' AND j.lease_expires_at<=now()))
           AND j.attempt_count < $1 AND (j.profile_version=1 OR ($2 AND j.profile_version=2))
         ORDER BY j.created_at,j.id
         LIMIT 1 FOR UPDATE OF j SKIP LOCKED",
    )
    .bind(MAX_ATTEMPTS)
    .bind(body.recovery_v1)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    let Some((job_id, session_id, collection_id, profile_version, retention_deadline)) = candidate
    else {
        tx.commit().await.map_err(|_| unavailable())?;
        return Ok(Json(ClaimResponse { job: None }));
    };
    let attempt_count: i32 = sqlx::query_scalar(
        "UPDATE analysis_jobs SET state='leased',worker_id=$2,
             lease_expires_at=now()+($3::bigint*interval '1 second'),
             attempt_count=attempt_count+1,updated_at=now()
         WHERE id=$1 RETURNING attempt_count",
    )
    .bind(job_id)
    .bind(body.worker_id)
    .bind(LEASE_SECONDS)
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    let (task_credential, _) = issue_task_credential(&state, &mut tx, job_id).await?;
    let lease_expires_at = OffsetDateTime::now_utc().unix_timestamp() + LEASE_SECONDS;
    tx.commit().await.map_err(|_| unavailable())?;
    tracing::info!(%job_id, %session_id, attempt_count, "analysis job claimed");
    Ok(Json(ClaimResponse {
        job: Some(ClaimedJob {
            id: job_id,
            session_id,
            collection_id,
            profile_version,
            retention_deadline,
            lease_expires_at,
            task_credential,
        }),
    }))
}

/// Retention is a terminal boundary for queued analysis. Marking the job
/// dead-lettered and revoking its task credential in the same claim
/// transaction keeps expired work from accumulating indefinitely and prevents
/// a worker from renewing access after the parent evidence is gone.
async fn expire_retained_jobs(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
) -> Result<(), JobError> {
    sqlx::query(
        "DELETE FROM analysis_task_credentials c
         USING analysis_jobs j, sessions s
         WHERE c.job_id=j.id AND s.id=j.session_id
           AND s.retention_deadline<=now()
           AND j.state IN ('queued','retry','leased')",
    )
    .execute(&mut **tx)
    .await
    .map_err(|_| unavailable())?;
    sqlx::query(
        "UPDATE analysis_jobs j
         SET state='dead_letter',worker_id=NULL,lease_expires_at=NULL,
             next_attempt_at=now(),last_error_code='retention_expired',updated_at=now()
         FROM sessions s
         WHERE s.id=j.session_id AND s.retention_deadline<=now()
           AND j.state IN ('queued','retry','leased')",
    )
    .execute(&mut **tx)
    .await
    .map_err(|_| unavailable())?;
    Ok(())
}

async fn heartbeat(
    State(state): State<AnalysisJobsState>,
    axum::extract::Path(job_id): axum::extract::Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<JobRequest>,
) -> Result<Json<HeartbeatResponse>, JobError> {
    authorize_worker(&state, &headers)?;
    let mut tx = state.db.begin().await.map_err(|_| unavailable())?;
    let lease_expires_at: Option<i64> = sqlx::query_scalar(
        "UPDATE analysis_jobs SET lease_expires_at=now()+($3::bigint*interval '1 second'),updated_at=now()
         WHERE id=$1 AND worker_id=$2 AND state='leased' AND lease_expires_at>now()
         RETURNING extract(epoch from lease_expires_at)::bigint",
    )
    .bind(job_id)
    .bind(body.worker_id)
    .bind(LEASE_SECONDS)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    let Some(lease_expires_at) = lease_expires_at else {
        return Err(not_found());
    };
    sqlx::query("DELETE FROM analysis_task_credentials WHERE job_id=$1")
        .bind(job_id)
        .execute(&mut *tx)
        .await
        .map_err(|_| unavailable())?;
    let (task_credential, _) = issue_task_credential(&state, &mut tx, job_id).await?;
    tx.commit().await.map_err(|_| unavailable())?;
    Ok(Json(HeartbeatResponse {
        lease_expires_at,
        task_credential,
    }))
}

async fn complete(
    State(state): State<AnalysisJobsState>,
    axum::extract::Path(job_id): axum::extract::Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<JobRequest>,
) -> Result<Json<TransitionResponse>, JobError> {
    authorize_worker(&state, &headers)?;
    let mut tx = state.db.begin().await.map_err(|_| unavailable())?;
    let attempts =
        match transition_terminal(&mut tx, job_id, body.worker_id, "complete", None).await {
            Ok(attempts) => attempts,
            Err(error) if error.code == "not_found" => sqlx::query_scalar::<_, i32>(
                "SELECT attempt_count FROM analysis_jobs WHERE id=$1 AND state='complete'",
            )
            .bind(job_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|_| unavailable())?
            .ok_or(error)?,
            Err(error) => return Err(error),
        };
    sqlx::query("DELETE FROM analysis_task_credentials WHERE job_id=$1")
        .bind(job_id)
        .execute(&mut *tx)
        .await
        .map_err(|_| unavailable())?;
    tx.commit().await.map_err(|_| unavailable())?;
    Ok(Json(TransitionResponse {
        state: "complete",
        attempt_count: attempts,
    }))
}

async fn fail(
    State(state): State<AnalysisJobsState>,
    axum::extract::Path(job_id): axum::extract::Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<FailRequest>,
) -> Result<Json<TransitionResponse>, JobError> {
    authorize_worker(&state, &headers)?;
    if body.error_code.is_empty()
        || body.error_code.len() > 96
        || !body
            .error_code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(invalid_request());
    }
    let mut tx = state.db.begin().await.map_err(|_| unavailable())?;
    let row = sqlx::query_as::<_, (i32, String)>(
        "SELECT attempt_count,state FROM analysis_jobs WHERE id=$1 AND worker_id=$2 AND state='leased' AND lease_expires_at>now() FOR UPDATE",
    )
    .bind(job_id)
    .bind(body.worker_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| unavailable())?
    .ok_or_else(not_found)?;
    let dead = row.0 >= MAX_ATTEMPTS;
    let next_state = if dead { "dead_letter" } else { "retry" };
    let delay = (5_i64 * (1_i64 << (row.0 - 1).clamp(0, 6))).min(300);
    sqlx::query(
        "UPDATE analysis_jobs SET state=$2,worker_id=NULL,lease_expires_at=NULL,
          next_attempt_at=now()+($3::bigint*interval '1 second'),last_error_code=$4,updated_at=now()
         WHERE id=$1",
    )
    .bind(job_id)
    .bind(next_state)
    .bind(delay)
    .bind(&body.error_code)
    .execute(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    sqlx::query("DELETE FROM analysis_task_credentials WHERE job_id=$1")
        .bind(job_id)
        .execute(&mut *tx)
        .await
        .map_err(|_| unavailable())?;
    tx.commit().await.map_err(|_| unavailable())?;
    tracing::warn!(%job_id, state=next_state, code=%body.error_code, "analysis job failed");
    Ok(Json(TransitionResponse {
        state: next_state,
        attempt_count: row.0,
    }))
}

async fn transition_terminal(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    job_id: Uuid,
    worker_id: Uuid,
    state: &str,
    error_code: Option<&str>,
) -> Result<i32, JobError> {
    sqlx::query_scalar(
        "UPDATE analysis_jobs SET state=$3,worker_id=NULL,lease_expires_at=NULL,last_error_code=$4,updated_at=now()
         WHERE id=$1 AND worker_id=$2 AND state='leased' AND lease_expires_at>now()
         AND ($3 <> 'complete' OR NOT EXISTS (
            SELECT 1 FROM analysis_recovery_windows w JOIN evidence_objects e USING(session_id,object_id)
            WHERE w.session_id=analysis_jobs.session_id AND w.result IS NULL AND e.state='verified' AND e.media_validation_status='valid'))
         RETURNING attempt_count",
    )
    .bind(job_id)
    .bind(worker_id)
    .bind(state)
    .bind(error_code)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|_| unavailable())?
    .ok_or_else(not_found)
}

fn invalid_request() -> JobError {
    JobError {
        code: "invalid_request",
        message: "Invalid analysis job request",
    }
}
fn not_found() -> JobError {
    JobError {
        code: "not_found",
        message: "Analysis job is not available to this worker",
    }
}
fn unavailable() -> JobError {
    JobError {
        code: "unavailable",
        message: "Analysis job service is unavailable",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn expired_retention_dead_letters_jobs_and_revokes_task_credentials() {
        let Ok(database_url) = std::env::var("DATABASE_URL") else {
            eprintln!("DATABASE_URL is unset; skipping analysis-job PostgreSQL test");
            return;
        };
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&database_url)
            .await
            .expect("connect test database");
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .expect("apply server migrations");

        let session_id = Uuid::new_v4();
        let collection_id = Uuid::new_v4();
        let job_id = Uuid::new_v4();
        let worker_id = Uuid::new_v4();
        let mut tx = pool.begin().await.expect("start fixture transaction");
        sqlx::query(
            "INSERT INTO sessions(id,subject,entitlement_id,collection_id,status,scopes,
                capture_policy_version,recording_deadline,upload_deadline,retention_deadline,
                credential_hash,storage_status,media_validation_status)
             VALUES($1,'analysis-retention-test','test-entitlement',$2,'completed',ARRAY['record'],
                1,now()-interval '3 hours',now()-interval '2 hours',now()-interval '1 second',
                'test-hash','complete','complete')",
        )
        .bind(session_id)
        .bind(collection_id)
        .execute(&mut *tx)
        .await
        .expect("insert expired session");
        sqlx::query(
            "INSERT INTO analysis_jobs(id,session_id,collection_id,profile_version,state,
                attempt_count,worker_id,lease_expires_at)
             VALUES($1,$2,$3,1,'leased',1,$4,now()+interval '1 minute')",
        )
        .bind(job_id)
        .bind(session_id)
        .bind(collection_id)
        .bind(worker_id)
        .execute(&mut *tx)
        .await
        .expect("insert leased analysis job");
        sqlx::query(
            "INSERT INTO analysis_task_credentials(token_hash,job_id,worker_id,expires_at)
             VALUES('retention-test-token-hash',$1,$2,now()+interval '1 minute')",
        )
        .bind(job_id)
        .bind(worker_id)
        .execute(&mut *tx)
        .await
        .expect("insert scoped worker credential");

        expire_retained_jobs(&mut tx)
            .await
            .expect("expire queue work at retention deadline");
        let (state, error_code, recorded_worker, lease): (
            String,
            Option<String>,
            Option<Uuid>,
            Option<OffsetDateTime>,
        ) = sqlx::query_as(
            "SELECT state,last_error_code,worker_id,lease_expires_at
             FROM analysis_jobs WHERE id=$1",
        )
        .bind(job_id)
        .fetch_one(&mut *tx)
        .await
        .expect("read expired job state");
        assert_eq!(state, "dead_letter");
        assert_eq!(error_code.as_deref(), Some("retention_expired"));
        assert!(recorded_worker.is_none());
        assert!(lease.is_none());
        let credentials: i64 =
            sqlx::query_scalar("SELECT count(*) FROM analysis_task_credentials WHERE job_id=$1")
                .bind(job_id)
                .fetch_one(&mut *tx)
                .await
                .expect("count remaining task credentials");
        assert_eq!(credentials, 0, "retention must revoke task access");
        tx.rollback().await.expect("rollback test fixture");
    }
}
