//! Resumable object-store multipart uploads for finalized evidence segments.
//!
//! This router is intentionally state-isolated so the server can merge it
//! under `/v1` without placing multipart state in the API module. The host
//! supplies the same PostgreSQL pool, credential pepper, S3 client and
//! bounded storage semaphore used by the single-PUT path.

use aws_sdk_s3::{
    Client as S3Client,
    presigning::PresigningConfig,
    primitives::ByteStream,
    types::{CompletedMultipartUpload, CompletedPart},
};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header::AUTHORIZATION},
    response::{IntoResponse, Response},
    routing::{post, put},
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use futures_util::StreamExt;
use md5::Md5;
use proctoring_contracts::{EvidenceIntegrityVerification, EvidenceReceipt, EvidenceState};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction};
use std::{
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use time::OffsetDateTime;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use uuid::Uuid;

const PART_SIZE_BYTES: i64 = 8 * 1024 * 1024;
const MIN_MULTIPART_BYTES: i64 = PART_SIZE_BYTES;
const MAX_EVIDENCE_BYTES: i64 = 5 * 1024 * 1024 * 1024;
const MAX_PARTS: i32 = 10_000;
const URL_TTL_SECS: u64 = 900;
const RELAY_STREAM_CHUNK_BYTES: usize = 64 * 1024;
const RELAY_LOCK_NAMESPACE: i32 = 1_952_040_001;

#[derive(Clone, Copy, Debug)]
pub struct UploadRelaySettings {
    pub enabled: bool,
    pub max_concurrent: i32,
    pub ingress_bytes_per_second: i64,
    pub egress_bytes_per_second: i64,
}

impl UploadRelaySettings {
    pub fn from_environment() -> Self {
        let enabled = match std::env::var("UPLOAD_RELAY_ENABLED") {
            Ok(value) if value == "true" => true,
            Ok(value) if value == "false" => false,
            Ok(_) => panic!("UPLOAD_RELAY_ENABLED must be true or false"),
            Err(_) => false,
        };
        if !enabled {
            return Self {
                enabled: false,
                max_concurrent: 0,
                ingress_bytes_per_second: 0,
                egress_bytes_per_second: 0,
            };
        }
        let max_concurrent = required_positive_i32("UPLOAD_RELAY_MAX_CONCURRENT");
        let ingress_bytes_per_second =
            required_positive_i64("UPLOAD_RELAY_INGRESS_BYTES_PER_SECOND");
        let egress_bytes_per_second = required_positive_i64("UPLOAD_RELAY_EGRESS_BYTES_PER_SECOND");
        assert!(
            relay_limits_valid(
                max_concurrent,
                ingress_bytes_per_second,
                egress_bytes_per_second
            ),
            "UPLOAD_RELAY_MAX_CONCURRENT must be between 1 and 8"
        );
        Self {
            enabled,
            max_concurrent,
            ingress_bytes_per_second,
            egress_bytes_per_second,
        }
    }
}

fn relay_limits_valid(
    max_concurrent: i32,
    ingress_bytes_per_second: i64,
    egress_bytes_per_second: i64,
) -> bool {
    (1..=8).contains(&max_concurrent) && ingress_bytes_per_second > 0 && egress_bytes_per_second > 0
}

fn upload_deadline_is_open(deadline: OffsetDateTime, now: OffsetDateTime) -> bool {
    deadline > now
}

fn upload_deadline_remaining(deadline: OffsetDateTime) -> Result<Duration, ApiError> {
    Duration::try_from(deadline - OffsetDateTime::now_utc()).map_err(|_| forbidden())
}

fn required_positive_i32(name: &str) -> i32 {
    let value = std::env::var(name)
        .unwrap_or_else(|_| panic!("{name} is required when UPLOAD_RELAY_ENABLED=true"))
        .parse::<i32>()
        .unwrap_or_else(|_| panic!("{name} must be a positive integer"));
    assert!(value > 0, "{name} must be a positive integer");
    value
}

fn required_positive_i64(name: &str) -> i64 {
    let value = std::env::var(name)
        .unwrap_or_else(|_| panic!("{name} is required when UPLOAD_RELAY_ENABLED=true"))
        .parse::<i64>()
        .unwrap_or_else(|_| panic!("{name} must be a positive integer"));
    assert!(value > 0, "{name} must be a positive integer");
    value
}

#[derive(Clone)]
pub struct MultipartState {
    pub db: PgPool,
    pub storage: S3Client,
    pub bucket: String,
    pub credential_key: Arc<Vec<u8>>,
    pub storage_slots: Arc<Semaphore>,
    pub upload_relay: UploadRelaySettings,
}

impl MultipartState {
    pub fn new(
        db: PgPool,
        storage: S3Client,
        bucket: String,
        credential_key: Arc<Vec<u8>>,
        storage_slots: Arc<Semaphore>,
        upload_relay: UploadRelaySettings,
    ) -> Self {
        Self {
            db,
            storage,
            bucket,
            credential_key,
            storage_slots,
            upload_relay,
        }
    }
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
            "not_found" => StatusCode::NOT_FOUND,
            "invalid_request" => StatusCode::BAD_REQUEST,
            "conflict" => StatusCode::CONFLICT,
            "integrity_error" => StatusCode::UNPROCESSABLE_ENTITY,
            _ => StatusCode::SERVICE_UNAVAILABLE,
        };
        let mut response = (status, Json(self)).into_response();
        if status == StatusCode::SERVICE_UNAVAILABLE {
            response
                .headers_mut()
                .insert("retry-after", HeaderValue::from_static("1"));
        }
        response
    }
}

pub fn router(state: MultipartState) -> Router {
    Router::new()
        .route(
            "/sessions/{session_id}/evidence/{object_id}/multipart",
            post(start_upload).get(list_parts).delete(abort_upload),
        )
        .route(
            "/sessions/{session_id}/evidence/{object_id}/multipart/parts",
            post(sign_part),
        )
        .route(
            "/sessions/{session_id}/evidence/{object_id}/relay",
            put(relay_single_object),
        )
        .route(
            "/sessions/{session_id}/evidence/{object_id}/multipart/parts/{part_number}/relay",
            put(relay_multipart_part),
        )
        .route(
            "/sessions/{session_id}/evidence/{object_id}/multipart/complete",
            post(complete_upload),
        )
        .layer(DefaultBodyLimit::max(PART_SIZE_BYTES as usize))
        .with_state(state)
}

/// Abort incomplete provider uploads before the host retention worker removes
/// the associated object keys. The operation is idempotent from the SQL side;
/// the caller should retry the session purge if provider abort fails.
pub async fn abort_incomplete_for_session(
    state: &MultipartState,
    session_id: Uuid,
) -> Result<(), &'static str> {
    let rows = sqlx::query_as::<_, (Uuid, String, String)>(
        "SELECT m.object_id,m.upload_id,m.object_key FROM evidence_multipart_uploads m WHERE m.session_id=$1 AND m.state IN ('active','checking','completing')",
    )
    .bind(session_id)
    .fetch_all(&state.db)
    .await
    .map_err(|_| "could not list incomplete multipart uploads")?;
    for (object_id, upload_id, key) in rows {
        let _slot = tokio::time::timeout(
            Duration::from_secs(2),
            state.storage_slots.clone().acquire_owned(),
        )
        .await
        .map_err(|_| "multipart abort storage slot timed out")?
        .map_err(|_| "multipart abort storage slot unavailable")?;
        if let Err(error) = state
            .storage
            .abort_multipart_upload()
            .bucket(&state.bucket)
            .key(&key)
            .upload_id(&upload_id)
            .send()
            .await
        {
            let already_missing = error
                .as_service_error()
                .and_then(|service_error| service_error.meta().code())
                == Some("NoSuchUpload");
            if !already_missing {
                return Err("object-store multipart abort failed");
            }
        }
        sqlx::query("UPDATE evidence_multipart_uploads SET state='aborted',updated_at=now() WHERE session_id=$1 AND object_id=$2 AND state IN ('active','checking','completing')")
            .bind(session_id)
            .bind(object_id)
            .execute(&state.db)
            .await
            .map_err(|_| "could not record aborted multipart upload")?;
    }
    Ok(())
}

#[derive(Clone)]
struct SessionGrant {
    upload_deadline: OffsetDateTime,
}

async fn grant_for_session(
    state: &MultipartState,
    session_id: Uuid,
    headers: &HeaderMap,
) -> Result<SessionGrant, ApiError> {
    let bearer = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or_else(unauthorized)?;
    let transfer = bearer.strip_prefix("transfer.");
    let secret = URL_SAFE_NO_PAD
        .decode(transfer.unwrap_or(bearer))
        .map_err(|_| unauthorized())?;
    let row = sqlx::query_as::<_, (String, OffsetDateTime, String, Vec<String>)>(
        "SELECT CASE WHEN $2 THEN transfer_hash ELSE credential_hash END,upload_deadline,status,scopes FROM sessions WHERE id=$1 AND (NOT $2 OR transfer_hash IS NOT NULL)",
    )
    .bind(session_id).bind(transfer.is_some())
    .fetch_optional(&state.db)
    .await
    .map_err(|_| unavailable())?
    .ok_or_else(unauthorized)?;
    let calculated = hex::encode(Sha256::digest(
        [state.credential_key.as_slice(), &secret].concat(),
    ));
    if !constant_time_equal(row.0.as_bytes(), calculated.as_bytes()) {
        return Err(unauthorized());
    }
    if !upload_deadline_is_open(row.1, OffsetDateTime::now_utc()) || row.2 == "revoked" {
        return Err(unauthorized());
    }
    if !row.3.iter().any(|scope| scope == "evidence:write") {
        return Err(forbidden());
    }
    Ok(SessionGrant {
        upload_deadline: row.1,
    })
}

async fn storage_slot(state: &MultipartState) -> Result<OwnedSemaphorePermit, ApiError> {
    tokio::time::timeout(
        Duration::from_secs(2),
        state.storage_slots.clone().acquire_owned(),
    )
    .await
    .map_err(|_| unavailable())?
    .map_err(|_| unavailable())
}

#[derive(Clone, Debug, Serialize)]
pub struct MultipartPart {
    pub part_number: i32,
    pub size_bytes: i64,
    pub etag: String,
}

#[derive(Debug, Serialize)]
pub struct MultipartStatus {
    pub object_id: Uuid,
    pub state: &'static str,
    pub part_size_bytes: i64,
    pub expected_parts: i32,
    pub parts: Vec<MultipartPart>,
}

#[derive(Debug, Serialize)]
pub struct MultipartPartUpload {
    pub object_id: Uuid,
    pub part_number: i32,
    pub size_bytes: i64,
    pub upload_url: String,
    pub expires_at: i64,
    pub required_headers: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignPartRequest {
    pub part_number: i32,
    /// Standard Base64 MD5 of exactly the bytes for this part.
    pub content_md5: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompleteMultipartRequest {
    pub sha256: String,
}

fn expected_part_count(size_bytes: i64) -> Result<i32, ApiError> {
    if !(MIN_MULTIPART_BYTES + 1..=MAX_EVIDENCE_BYTES).contains(&size_bytes) {
        return Err(invalid_request());
    }
    let count = 1 + (size_bytes - 1) / PART_SIZE_BYTES;
    i32::try_from(count).map_err(|_| invalid_request())
}

fn expected_part_size(total_size: i64, part_count: i32, part_number: i32) -> Result<i64, ApiError> {
    if part_number < 1 || part_number > part_count || part_count > MAX_PARTS {
        return Err(invalid_request());
    }
    let offset = i64::from(part_number - 1) * PART_SIZE_BYTES;
    Ok((total_size - offset).min(PART_SIZE_BYTES))
}

fn valid_md5_b64(value: &str) -> Result<[u8; 16], ApiError> {
    let decoded = STANDARD.decode(value).map_err(|_| invalid_request())?;
    decoded.try_into().map_err(|_| invalid_request())
}

fn composite_etag(parts: &[PartReservation]) -> Result<String, ApiError> {
    let mut digests = Vec::with_capacity(parts.len() * 16);
    for part in parts {
        digests.extend_from_slice(&valid_md5_b64(&part.content_md5)?);
    }
    Ok(format!(
        "{}-{}",
        hex::encode(Md5::digest(digests)),
        parts.len()
    ))
}

#[derive(Clone, Debug)]
struct EvidenceObject {
    size_bytes: i64,
    object_key: String,
    sha256: String,
    content_md5: String,
    content_type: String,
    state: String,
    upload_deadline: OffsetDateTime,
}

async fn evidence_object(
    state: &MultipartState,
    session_id: Uuid,
    object_id: Uuid,
) -> Result<EvidenceObject, ApiError> {
    sqlx::query_as::<_, (i64, String, String, String, String, String, OffsetDateTime)>(
        "SELECT e.size_bytes,e.object_key,e.sha256,e.content_md5,e.content_type,e.state,s.upload_deadline FROM evidence_objects e JOIN sessions s ON s.id=e.session_id WHERE e.session_id=$1 AND e.object_id=$2",
    )
    .bind(session_id)
    .bind(object_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|_| unavailable())?
    .map(|row| EvidenceObject {
        size_bytes: row.0,
        object_key: row.1,
        sha256: row.2,
        content_md5: row.3,
        content_type: row.4,
        state: row.5,
        upload_deadline: row.6,
    })
    .ok_or_else(not_found)
}

async fn relay_permit(state: &MultipartState) -> Result<Transaction<'static, Postgres>, ApiError> {
    let mut tx = state.db.begin().await.map_err(|_| unavailable())?;
    for slot in 0..state.upload_relay.max_concurrent {
        let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1,$2)")
            .bind(RELAY_LOCK_NAMESPACE)
            .bind(slot)
            .fetch_one(&mut *tx)
            .await
            .map_err(|_| unavailable())?;
        if acquired {
            return Ok(tx);
        }
    }
    tx.rollback().await.map_err(|_| unavailable())?;
    Err(unavailable())
}

async fn pace_relay_bytes(
    state: &MultipartState,
    direction: &str,
    bytes: usize,
) -> Result<(), ApiError> {
    let rate = match direction {
        "ingress" => state.upload_relay.ingress_bytes_per_second,
        "egress" => state.upload_relay.egress_bytes_per_second,
        _ => return Err(unavailable()),
    };
    let seconds = bytes as f64 / rate as f64;
    // Hold the direction row lock until this slice has consumed its scheduled
    // time. If the request deadline cancels pacing, the transaction rolls
    // back and cannot leave the global queue artificially blocked.
    let mut tx = state.db.begin().await.map_err(|_| unavailable())?;
    let delay: f64 = sqlx::query_scalar(
        "UPDATE upload_relay_rate_limits SET next_available_at=GREATEST(next_available_at,clock_timestamp())+($1::double precision*interval '1 second') WHERE direction=$2 RETURNING GREATEST(EXTRACT(EPOCH FROM (next_available_at-clock_timestamp())),0)::double precision",
    )
    .bind(seconds)
    .bind(direction)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| unavailable())?
    .ok_or_else(unavailable)?;
    if delay.is_finite() && delay > 0.0 {
        tokio::time::sleep(Duration::from_secs_f64(delay)).await;
    }
    tx.commit().await.map_err(|_| unavailable())?;
    Ok(())
}

async fn pace_relay_bytes_before_deadline(
    state: &MultipartState,
    direction: &str,
    bytes: usize,
    deadline: OffsetDateTime,
) -> Result<(), ApiError> {
    tokio::time::timeout(
        upload_deadline_remaining(deadline)?,
        pace_relay_bytes(state, direction, bytes),
    )
    .await
    .map_err(|_| forbidden())?
}

fn validate_relay_content_length(
    content_length: Option<&axum::http::HeaderValue>,
    expected_size: i64,
) -> Result<(), ApiError> {
    if expected_size <= 0 || expected_size > PART_SIZE_BYTES {
        return Err(integrity_error());
    }
    let declared = content_length
        .map(|value| {
            value
                .to_str()
                .map_err(|_| invalid_request())?
                .parse::<i64>()
                .map_err(|_| invalid_request())
        })
        .transpose()?;
    if declared.is_some_and(|size| size != expected_size) {
        return Err(integrity_error());
    }
    Ok(())
}

async fn read_relay_body(
    state: &MultipartState,
    body: Body,
    content_length: Option<&axum::http::HeaderValue>,
    expected_size: i64,
    upload_deadline: OffsetDateTime,
) -> Result<Bytes, ApiError> {
    validate_relay_content_length(content_length, expected_size)?;
    let mut collected = Vec::with_capacity(expected_size as usize);
    let mut chunks = body.into_data_stream();
    loop {
        let chunk =
            tokio::time::timeout(upload_deadline_remaining(upload_deadline)?, chunks.next())
                .await
                .map_err(|_| forbidden())?;
        let Some(chunk) = chunk else {
            break;
        };
        let chunk = chunk.map_err(|_| invalid_request())?;
        if collected.len().saturating_add(chunk.len()) > expected_size as usize {
            return Err(integrity_error());
        }
        for piece in chunk.chunks(RELAY_STREAM_CHUNK_BYTES) {
            pace_relay_bytes_before_deadline(state, "ingress", piece.len(), upload_deadline)
                .await?;
            collected.extend_from_slice(piece);
        }
    }
    if collected.len() != expected_size as usize {
        return Err(integrity_error());
    }
    Ok(Bytes::from(collected))
}

struct RelayBody {
    receiver: std::sync::Mutex<tokio::sync::mpsc::Receiver<Bytes>>,
}

impl http_body::Body for RelayBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        let Ok(mut receiver) = this.receiver.lock() else {
            return Poll::Ready(Some(Err(std::io::Error::other(
                "relay body receiver lock failed",
            ))));
        };
        match Pin::new(&mut *receiver).poll_recv(context) {
            Poll::Ready(Some(bytes)) => Poll::Ready(Some(Ok(http_body::Frame::data(bytes)))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.receiver
            .lock()
            .is_ok_and(|receiver| receiver.is_closed() && receiver.is_empty())
    }

    fn size_hint(&self) -> http_body::SizeHint {
        http_body::SizeHint::default()
    }
}

fn paced_relay_stream(
    state: MultipartState,
    bytes: Bytes,
    upload_deadline: OffsetDateTime,
) -> ByteStream {
    let (sender, receiver) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        for chunk in bytes.chunks(RELAY_STREAM_CHUNK_BYTES) {
            if pace_relay_bytes_before_deadline(&state, "egress", chunk.len(), upload_deadline)
                .await
                .is_err()
                || sender.send(Bytes::copy_from_slice(chunk)).await.is_err()
            {
                return;
            }
        }
    });
    ByteStream::from_body_1_x(RelayBody {
        receiver: std::sync::Mutex::new(receiver),
    })
}

fn relay_enabled(state: &MultipartState) -> Result<(), ApiError> {
    if state.upload_relay.enabled {
        Ok(())
    } else {
        Err(not_found())
    }
}

async fn relay_single_object(
    State(state): State<MultipartState>,
    Path((session_id, object_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    body: Body,
) -> Result<StatusCode, ApiError> {
    relay_enabled(&state)?;
    let grant = grant_for_session(&state, session_id, &headers).await?;
    let evidence = evidence_object(&state, session_id, object_id).await?;
    if evidence.state != "uploading"
        || evidence.size_bytes > PART_SIZE_BYTES
        || !upload_deadline_is_open(evidence.upload_deadline, OffsetDateTime::now_utc())
        || evidence.upload_deadline != grant.upload_deadline
    {
        return Err(forbidden());
    }
    let multipart_active: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM evidence_multipart_uploads WHERE session_id=$1 AND object_id=$2 AND state IN ('active','checking','completing','completed'))",
    )
    .bind(session_id)
    .bind(object_id)
    .fetch_one(&state.db)
    .await
    .map_err(|_| unavailable())?;
    if multipart_active {
        return Err(conflict());
    }
    let permit = relay_permit(&state).await?;
    let bytes = read_relay_body(
        &state,
        body,
        headers.get(axum::http::header::CONTENT_LENGTH),
        evidence.size_bytes,
        evidence.upload_deadline,
    )
    .await?;
    if STANDARD.encode(Md5::digest(&bytes)) != evidence.content_md5
        || hex::encode(Sha256::digest(&bytes)) != evidence.sha256
    {
        return Err(integrity_error());
    }
    if !upload_deadline_is_open(evidence.upload_deadline, OffsetDateTime::now_utc()) {
        return Err(forbidden());
    }
    let checksum_sha256 =
        STANDARD.encode(hex::decode(&evidence.sha256).map_err(|_| integrity_error())?);
    let _slot = storage_slot(&state).await?;
    let result = tokio::time::timeout(
        upload_deadline_remaining(evidence.upload_deadline)?,
        state
            .storage
            .put_object()
            .bucket(&state.bucket)
            .key(&evidence.object_key)
            .content_type(&evidence.content_type)
            .content_length(evidence.size_bytes)
            .content_md5(&evidence.content_md5)
            .checksum_sha256(checksum_sha256)
            .body(paced_relay_stream(
                state.clone(),
                bytes,
                evidence.upload_deadline,
            ))
            .send(),
    )
    .await;
    match result {
        Err(_) => return Err(forbidden()),
        Ok(Err(_))
            if !upload_deadline_is_open(evidence.upload_deadline, OffsetDateTime::now_utc()) =>
        {
            return Err(forbidden());
        }
        Ok(Err(_)) => return Err(unavailable()),
        Ok(Ok(_)) => {}
    }
    permit.commit().await.map_err(|_| unavailable())?;
    Ok(StatusCode::NO_CONTENT)
}

async fn relay_multipart_part(
    State(state): State<MultipartState>,
    Path((session_id, object_id, part_number)): Path<(Uuid, Uuid, i32)>,
    headers: HeaderMap,
    body: Body,
) -> Result<StatusCode, ApiError> {
    relay_enabled(&state)?;
    let grant = grant_for_session(&state, session_id, &headers).await?;
    let evidence = evidence_object(&state, session_id, object_id).await?;
    if evidence.state != "uploading"
        || !upload_deadline_is_open(evidence.upload_deadline, OffsetDateTime::now_utc())
        || evidence.upload_deadline != grant.upload_deadline
    {
        return Err(forbidden());
    }
    let expected_count = expected_part_count(evidence.size_bytes)?;
    let expected_size = expected_part_size(evidence.size_bytes, expected_count, part_number)?;
    let content_md5 = headers
        .get("content-md5")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(invalid_request)?
        .to_owned();
    valid_md5_b64(&content_md5)?;
    let (upload_id, part_size) = active_upload(&state, session_id, object_id).await?;
    if part_size != PART_SIZE_BYTES {
        return Err(conflict());
    }
    let permit = relay_permit(&state).await?;
    let bytes = read_relay_body(
        &state,
        body,
        headers.get(axum::http::header::CONTENT_LENGTH),
        expected_size,
        evidence.upload_deadline,
    )
    .await?;
    if STANDARD.encode(Md5::digest(&bytes)) != content_md5 {
        return Err(integrity_error());
    }
    if !upload_deadline_is_open(evidence.upload_deadline, OffsetDateTime::now_utc()) {
        return Err(forbidden());
    }
    // Invalid bytes must not reserve the immutable part digest and block a
    // later valid retry for this evidence object.
    let mut tx = state.db.begin().await.map_err(|_| unavailable())?;
    sqlx::query("INSERT INTO evidence_multipart_parts(session_id,object_id,part_number,size_bytes,content_md5) VALUES($1,$2,$3,$4,$5) ON CONFLICT(session_id,object_id,part_number) DO NOTHING")
        .bind(session_id)
        .bind(object_id)
        .bind(part_number)
        .bind(expected_size)
        .bind(&content_md5)
        .execute(&mut *tx)
        .await
        .map_err(|_| unavailable())?;
    let reserved: (i64, String) = sqlx::query_as(
        "SELECT size_bytes,content_md5 FROM evidence_multipart_parts WHERE session_id=$1 AND object_id=$2 AND part_number=$3",
    )
    .bind(session_id)
    .bind(object_id)
    .bind(part_number)
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    if reserved.0 != expected_size || reserved.1 != content_md5 {
        return Err(conflict());
    }
    tx.commit().await.map_err(|_| unavailable())?;
    let _slot = storage_slot(&state).await?;
    let result = tokio::time::timeout(
        upload_deadline_remaining(evidence.upload_deadline)?,
        state
            .storage
            .upload_part()
            .bucket(&state.bucket)
            .key(&evidence.object_key)
            .upload_id(&upload_id)
            .part_number(part_number)
            .content_length(expected_size)
            .content_md5(&content_md5)
            .body(paced_relay_stream(
                state.clone(),
                bytes,
                evidence.upload_deadline,
            ))
            .send(),
    )
    .await;
    match result {
        Err(_) => return Err(forbidden()),
        Ok(Err(_))
            if !upload_deadline_is_open(evidence.upload_deadline, OffsetDateTime::now_utc()) =>
        {
            return Err(forbidden());
        }
        Ok(Err(_)) => return Err(unavailable()),
        Ok(Ok(_)) => {}
    }
    permit.commit().await.map_err(|_| unavailable())?;
    Ok(StatusCode::NO_CONTENT)
}

async fn active_upload(
    state: &MultipartState,
    session_id: Uuid,
    object_id: Uuid,
) -> Result<(String, i64), ApiError> {
    let (upload_id, upload_state, part_size, _, _, _) =
        multipart_upload(state, session_id, object_id).await?;
    if upload_state != "active" {
        return Err(conflict());
    }
    Ok((upload_id, part_size))
}

async fn multipart_upload(
    state: &MultipartState,
    session_id: Uuid,
    object_id: Uuid,
) -> Result<(String, String, i64, Option<String>, String, bool), ApiError> {
    sqlx::query_as::<_, (String, String, i64, Option<String>, String, bool)>(
        "SELECT m.upload_id,m.state,m.part_size_bytes,m.completed_etag,m.object_key,m.updated_at < now() - interval '2 minutes' FROM evidence_multipart_uploads m JOIN evidence_objects e USING(session_id,object_id) WHERE m.session_id=$1 AND m.object_id=$2 AND e.state='uploading' AND e.object_key=m.object_key",
    )
    .bind(session_id)
    .bind(object_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|_| unavailable())?
    .ok_or_else(not_found)
}

async fn list_object_parts(
    state: &MultipartState,
    session_id: Uuid,
    object_id: Uuid,
) -> Result<Json<MultipartStatus>, ApiError> {
    let (upload_id, part_size) = active_upload(state, session_id, object_id).await?;
    let evidence = evidence_object(state, session_id, object_id).await?;
    let expected = expected_part_count(evidence.size_bytes)?;
    let _slot = storage_slot(state).await?;
    let result = state
        .storage
        .list_parts()
        .bucket(&state.bucket)
        .key(&evidence.object_key)
        .upload_id(&upload_id)
        .max_parts(1000)
        .send()
        .await
        .map_err(|_| unavailable())?;
    let parts = result
        .parts()
        .iter()
        .map(|part| {
            Ok(MultipartPart {
                part_number: part.part_number().ok_or_else(unavailable)?,
                size_bytes: part.size().ok_or_else(unavailable)?,
                etag: part
                    .e_tag()
                    .ok_or_else(unavailable)?
                    .trim_matches('"')
                    .to_owned(),
            })
        })
        .collect::<Result<Vec<_>, ApiError>>()?;
    Ok(Json(MultipartStatus {
        object_id,
        state: "active",
        part_size_bytes: part_size,
        expected_parts: expected,
        parts,
    }))
}

async fn start_upload(
    State(state): State<MultipartState>,
    Path((session_id, object_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
) -> Result<Json<MultipartStatus>, ApiError> {
    let _grant = grant_for_session(&state, session_id, &headers).await?;
    let mut tx = state.db.begin().await.map_err(|_| unavailable())?;
    let evidence = sqlx::query_as::<_, (i64, String, String, OffsetDateTime, String)>(
        "SELECT e.size_bytes,e.object_key,e.state,s.upload_deadline,e.content_type FROM evidence_objects e JOIN sessions s ON s.id=e.session_id WHERE e.session_id=$1 AND e.object_id=$2 FOR UPDATE OF e",
    )
    .bind(session_id)
    .bind(object_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| unavailable())?
    .ok_or_else(not_found)?;
    let expected = expected_part_count(evidence.0)?;
    let current = sqlx::query_as::<_, (String, String, i64, bool, String)>(
        "SELECT upload_id,state,part_size_bytes,updated_at < now() - interval '2 minutes',object_key FROM evidence_multipart_uploads WHERE session_id=$1 AND object_id=$2 FOR UPDATE",
    )
    .bind(session_id)
    .bind(object_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    if !upload_deadline_is_open(evidence.3, OffsetDateTime::now_utc()) {
        return Err(forbidden());
    }
    if let Some((upload_id, upload_state, part_size, stale_operation, multipart_object_key)) =
        current
    {
        if upload_state == "completed" {
            tx.commit().await.map_err(|_| unavailable())?;
            return Ok(Json(MultipartStatus {
                object_id,
                state: "completed",
                part_size_bytes: part_size,
                expected_parts: expected,
                parts: Vec::new(),
            }));
        }
        if upload_state == "completing" && !stale_operation {
            tx.commit().await.map_err(|_| unavailable())?;
            return Ok(Json(MultipartStatus {
                object_id,
                state: "completing",
                part_size_bytes: part_size,
                expected_parts: expected,
                parts: Vec::new(),
            }));
        }
        if upload_state == "active"
            || matches!(upload_state.as_str(), "checking" | "completing") && stale_operation
        {
            let claimed = sqlx::query(
                "UPDATE evidence_multipart_uploads SET state='checking',updated_at=now()
                 WHERE session_id=$1 AND object_id=$2 AND upload_id=$3
                   AND (state='active' OR (state IN ('checking','completing') AND updated_at < now() - interval '2 minutes'))",
            )
            .bind(session_id)
            .bind(object_id)
            .bind(&upload_id)
            .execute(&mut *tx)
            .await
            .map_err(|_| unavailable())?
            .rows_affected();
            if claimed != 1 {
                return Err(unavailable());
            }
            tx.commit().await.map_err(|_| unavailable())?;
            let listed = match list_parts_for_upload(&state, &multipart_object_key, &upload_id)
                .await
            {
                Ok(parts) => {
                    let restored = sqlx::query(
                        "UPDATE evidence_multipart_uploads SET state='active',updated_at=now()
                         WHERE session_id=$1 AND object_id=$2 AND upload_id=$3 AND state='checking'",
                    )
                    .bind(session_id)
                    .bind(object_id)
                    .bind(&upload_id)
                    .execute(&state.db)
                    .await
                    .map_err(|_| unavailable())?
                    .rows_affected();
                    if restored != 1 {
                        return Err(unavailable());
                    }
                    parts
                }
                Err(ListPartsFailure::MissingUpload) => {
                    match reconcile_missing_multipart_upload(
                        &state,
                        session_id,
                        object_id,
                        &upload_id,
                        &multipart_object_key,
                        evidence.0,
                        expected,
                    )
                    .await?
                    {
                        MissingUploadResolution::Completed => {
                            return Ok(Json(MultipartStatus {
                                object_id,
                                state: "completed",
                                part_size_bytes: part_size,
                                expected_parts: expected,
                                parts: Vec::new(),
                            }));
                        }
                        MissingUploadResolution::Reset => return Err(unavailable()),
                    }
                }
                Err(ListPartsFailure::Unavailable) => {
                    let restore_state = if upload_state == "completing" {
                        "completing"
                    } else {
                        "active"
                    };
                    sqlx::query(
                        "UPDATE evidence_multipart_uploads SET state=$4,updated_at=now()
                         WHERE session_id=$1 AND object_id=$2 AND upload_id=$3 AND state='checking'",
                    )
                    .bind(session_id)
                    .bind(object_id)
                    .bind(&upload_id)
                    .bind(restore_state)
                    .execute(&state.db)
                    .await
                    .map_err(|_| unavailable())?;
                    return Err(unavailable());
                }
            };
            return Ok(Json(MultipartStatus {
                object_id,
                state: "active",
                part_size_bytes: part_size,
                expected_parts: expected,
                parts: listed,
            }));
        }
        // `checking` and `completing` are short-lived operation claims. A
        // concurrent caller must wait instead of replacing the provider ID.
        if upload_state == "checking" || upload_state == "completing" {
            return Err(unavailable());
        }
    }
    if evidence.2 != "uploading" {
        return Err(forbidden());
    }
    let multipart_object_key = format!(
        "sessions/{session_id}/{object_id}/multipart/{}",
        Uuid::new_v4()
    );
    let _slot = storage_slot(&state).await?;
    let created = state
        .storage
        .create_multipart_upload()
        .bucket(&state.bucket)
        .key(&multipart_object_key)
        .content_type(&evidence.4)
        .send()
        .await
        .map_err(|_| unavailable())?;
    let upload_id = created.upload_id().ok_or_else(unavailable)?.to_owned();
    sqlx::query("INSERT INTO evidence_multipart_attempt_keys(session_id,object_id,object_key) VALUES($1,$2,$3) ON CONFLICT DO NOTHING")
        .bind(session_id).bind(object_id).bind(&evidence.1)
        .execute(&mut *tx).await.map_err(|_| unavailable())?;
    let object_key_updated = sqlx::query("UPDATE evidence_objects SET object_key=$3,updated_at=now() WHERE session_id=$1 AND object_id=$2 AND state='uploading'")
        .bind(session_id).bind(object_id).bind(&multipart_object_key).execute(&mut *tx).await.map_err(|_| unavailable())?.rows_affected();
    if object_key_updated != 1 {
        return Err(conflict());
    }
    sqlx::query("INSERT INTO evidence_multipart_uploads(session_id,object_id,upload_id,state,part_size_bytes,object_key) VALUES($1,$2,$3,'active',$4,$5) ON CONFLICT(session_id,object_id) DO UPDATE SET upload_id=EXCLUDED.upload_id,state='active',part_size_bytes=EXCLUDED.part_size_bytes,object_key=EXCLUDED.object_key,completed_etag=NULL,updated_at=now()")
        .bind(session_id)
        .bind(object_id)
        .bind(&upload_id)
        .bind(PART_SIZE_BYTES)
        .bind(&multipart_object_key)
        .execute(&mut *tx)
        .await
        .map_err(|_| unavailable())?;
    sqlx::query("INSERT INTO evidence_multipart_attempt_keys(session_id,object_id,object_key) VALUES($1,$2,$3) ON CONFLICT DO NOTHING")
        .bind(session_id).bind(object_id).bind(&multipart_object_key)
        .execute(&mut *tx).await.map_err(|_| unavailable())?;
    let revision: i64 = sqlx::query_scalar(
        "UPDATE sessions SET revision=revision+1,updated_at=now() WHERE id=$1 RETURNING revision",
    )
    .bind(session_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    sqlx::query("INSERT INTO outbox(aggregate_id,revision,event_type,payload) VALUES($1,$2,'evidence.multipart_started',jsonb_build_object('session_id',$1::text,'object_id',$3::text,'expected_parts',$4::integer,'part_size_bytes',$5::bigint))")
        .bind(session_id).bind(revision).bind(object_id).bind(expected).bind(PART_SIZE_BYTES)
        .execute(&mut *tx).await.map_err(|_| unavailable())?;
    tx.commit().await.map_err(|_| unavailable())?;
    Ok(Json(MultipartStatus {
        object_id,
        state: "active",
        part_size_bytes: PART_SIZE_BYTES,
        expected_parts: expected,
        parts: Vec::new(),
    }))
}

async fn list_parts(
    State(state): State<MultipartState>,
    Path((session_id, object_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
) -> Result<Json<MultipartStatus>, ApiError> {
    grant_for_session(&state, session_id, &headers).await?;
    list_object_parts(&state, session_id, object_id).await
}

async fn list_parts_for_upload(
    state: &MultipartState,
    key: &str,
    upload_id: &str,
) -> Result<Vec<MultipartPart>, ListPartsFailure> {
    let _slot = storage_slot(state)
        .await
        .map_err(|_| ListPartsFailure::Unavailable)?;
    let result = state
        .storage
        .list_parts()
        .bucket(&state.bucket)
        .key(key)
        .upload_id(upload_id)
        .max_parts(1000)
        .send()
        .await
        .map_err(|error| {
            if error
                .as_service_error()
                .and_then(|service_error| service_error.meta().code())
                == Some("NoSuchUpload")
            {
                ListPartsFailure::MissingUpload
            } else {
                ListPartsFailure::Unavailable
            }
        })?;
    result
        .parts()
        .iter()
        .map(|part| {
            Ok(MultipartPart {
                part_number: part.part_number().ok_or(ListPartsFailure::Unavailable)?,
                size_bytes: part.size().ok_or(ListPartsFailure::Unavailable)?,
                etag: part
                    .e_tag()
                    .ok_or(ListPartsFailure::Unavailable)?
                    .trim_matches('"')
                    .to_owned(),
            })
        })
        .collect()
}

enum ListPartsFailure {
    MissingUpload,
    Unavailable,
}

enum MissingUploadResolution {
    Completed,
    Reset,
}

async fn reconcile_missing_multipart_upload(
    state: &MultipartState,
    session_id: Uuid,
    object_id: Uuid,
    upload_id: &str,
    object_key: &str,
    total_size: i64,
    expected_parts: i32,
) -> Result<MissingUploadResolution, ApiError> {
    let reservations = sqlx::query_as::<_, (i32, i64, String)>(
        "SELECT part_number,size_bytes,content_md5 FROM evidence_multipart_parts
         WHERE session_id=$1 AND object_id=$2 ORDER BY part_number",
    )
    .bind(session_id)
    .bind(object_id)
    .fetch_all(&state.db)
    .await
    .map_err(|_| unavailable())?
    .into_iter()
    .map(|(part_number, size_bytes, content_md5)| PartReservation {
        part_number,
        size_bytes,
        content_md5,
    })
    .collect::<Vec<_>>();

    // A missing upload ID can mean that the provider completed it while the
    // completion response was lost. Preserve its reservations if HEAD proves
    // that exact immutable part set is already stored.
    if reservations.len() == expected_parts as usize {
        validate_reservations(&reservations, total_size, expected_parts)?;
        let expected_etag = composite_etag(&reservations)?;
        if verify_completed_object(
            state,
            object_key,
            total_size,
            &expected_etag,
            expected_parts,
        )
        .await?
        {
            let mut tx = state.db.begin().await.map_err(|_| unavailable())?;
            let updated = sqlx::query(
                "UPDATE evidence_multipart_uploads SET state='completed',completed_etag=$4,updated_at=now()
                 WHERE session_id=$1 AND object_id=$2 AND upload_id=$3 AND state='checking'",
            )
            .bind(session_id)
            .bind(object_id)
            .bind(upload_id)
            .bind(&expected_etag)
            .execute(&mut *tx)
            .await
            .map_err(|_| unavailable())?
            .rows_affected();
            if updated == 0 {
                let current: Option<(String, String, Option<String>)> = sqlx::query_as(
                    "SELECT upload_id,state,completed_etag FROM evidence_multipart_uploads
                     WHERE session_id=$1 AND object_id=$2 FOR UPDATE",
                )
                .bind(session_id)
                .bind(object_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|_| unavailable())?;
                if !current.is_some_and(|(current_id, current_state, etag)| {
                    current_id == upload_id
                        && current_state == "completed"
                        && etag.as_deref() == Some(expected_etag.as_str())
                }) {
                    return Err(conflict());
                }
            }
            tx.commit().await.map_err(|_| unavailable())?;
            return Ok(MissingUploadResolution::Completed);
        }
    }

    discard_missing_multipart_upload(state, session_id, object_id, upload_id).await?;
    Ok(MissingUploadResolution::Reset)
}

async fn verify_completed_object(
    state: &MultipartState,
    object_key: &str,
    total_size: i64,
    expected_etag: &str,
    expected_parts: i32,
) -> Result<bool, ApiError> {
    let _slot = storage_slot(state).await?;
    let head = match state
        .storage
        .head_object()
        .bucket(&state.bucket)
        .key(object_key)
        .send()
        .await
    {
        Ok(head) => head,
        Err(error)
            if error.as_service_error().is_some_and(|service_error| {
                matches!(service_error.meta().code(), Some("NoSuchKey" | "NotFound"))
            }) =>
        {
            return Ok(false);
        }
        Err(_) => return Err(unavailable()),
    };
    let etag = head.e_tag().unwrap_or_default().trim_matches('"');
    if head.content_length().unwrap_or(-1) != total_size
        || !etag.eq_ignore_ascii_case(expected_etag)
        || !etag.ends_with(&format!("-{expected_parts}"))
    {
        return Err(integrity_error());
    }
    Ok(true)
}

async fn discard_missing_multipart_upload(
    state: &MultipartState,
    session_id: Uuid,
    object_id: Uuid,
    expected_upload_id: &str,
) -> Result<(), ApiError> {
    let mut tx = state.db.begin().await.map_err(|_| unavailable())?;
    let current: Option<(String, String)> = sqlx::query_as(
        "SELECT upload_id,state FROM evidence_multipart_uploads
         WHERE session_id=$1 AND object_id=$2 FOR UPDATE",
    )
    .bind(session_id)
    .bind(object_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    match current {
        Some((upload_id, upload_state))
            if upload_id == expected_upload_id && upload_state == "checking" =>
        {
            // Part reservations belong to the missing provider upload and are
            // removed by the FK cascade. The immutable local evidence object
            // remains in the journal and the client retries from its bytes.
            sqlx::query(
                "DELETE FROM evidence_multipart_uploads
                 WHERE session_id=$1 AND object_id=$2 AND upload_id=$3 AND state='checking'",
            )
            .bind(session_id)
            .bind(object_id)
            .bind(expected_upload_id)
            .execute(&mut *tx)
            .await
            .map_err(|_| unavailable())?;
        }
        Some(_) => return Err(conflict()),
        None => {}
    }
    tx.commit().await.map_err(|_| unavailable())
}

async fn sign_part(
    State(state): State<MultipartState>,
    Path((session_id, object_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    Json(body): Json<SignPartRequest>,
) -> Result<Json<MultipartPartUpload>, ApiError> {
    let grant = grant_for_session(&state, session_id, &headers).await?;
    valid_md5_b64(&body.content_md5)?;
    let evidence = evidence_object(&state, session_id, object_id).await?;
    if evidence.state != "uploading"
        || !upload_deadline_is_open(evidence.upload_deadline, OffsetDateTime::now_utc())
    {
        return Err(forbidden());
    }
    let expected_count = expected_part_count(evidence.size_bytes)?;
    let expected_size = expected_part_size(evidence.size_bytes, expected_count, body.part_number)?;
    let (upload_id, part_size) = active_upload(&state, session_id, object_id).await?;
    if part_size != PART_SIZE_BYTES {
        return Err(conflict());
    }
    let mut tx = state.db.begin().await.map_err(|_| unavailable())?;
    let active: Option<(String, String)> = sqlx::query_as(
        "SELECT upload_id,state FROM evidence_multipart_uploads WHERE session_id=$1 AND object_id=$2 FOR UPDATE",
    )
    .bind(session_id)
    .bind(object_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    if active
        .as_ref()
        .is_none_or(|(id, state)| id != &upload_id || state != "active")
    {
        return Err(conflict());
    }
    sqlx::query("INSERT INTO evidence_multipart_parts(session_id,object_id,part_number,size_bytes,content_md5) VALUES($1,$2,$3,$4,$5) ON CONFLICT(session_id,object_id,part_number) DO NOTHING")
        .bind(session_id).bind(object_id).bind(body.part_number).bind(expected_size).bind(&body.content_md5)
        .execute(&mut *tx).await.map_err(|_| unavailable())?;
    let reserved: (i64, String) = sqlx::query_as("SELECT size_bytes,content_md5 FROM evidence_multipart_parts WHERE session_id=$1 AND object_id=$2 AND part_number=$3")
        .bind(session_id).bind(object_id).bind(body.part_number)
        .fetch_one(&mut *tx).await.map_err(|_| unavailable())?;
    if reserved.0 != expected_size || reserved.1 != body.content_md5 {
        return Err(conflict());
    }
    tx.commit().await.map_err(|_| unavailable())?;
    let (ttl, expires_at) = crate::safe_upload_url_lifetime(
        grant.upload_deadline,
        OffsetDateTime::now_utc(),
        URL_TTL_SECS,
    )
    .ok_or_else(forbidden)?;
    let signed = state
        .storage
        .upload_part()
        .bucket(&state.bucket)
        .key(&evidence.object_key)
        .upload_id(&upload_id)
        .part_number(body.part_number)
        .content_length(expected_size)
        .content_md5(&body.content_md5)
        .presigned(
            PresigningConfig::expires_in(Duration::from_secs(ttl)).map_err(|_| unavailable())?,
        )
        .await
        .map_err(|_| unavailable())?;
    let mut required_headers = std::collections::BTreeMap::new();
    required_headers.insert("content-md5".to_owned(), body.content_md5);
    Ok(Json(MultipartPartUpload {
        object_id,
        part_number: body.part_number,
        size_bytes: expected_size,
        upload_url: signed.uri().to_string(),
        expires_at,
        required_headers,
    }))
}

#[derive(Clone)]
struct PartReservation {
    part_number: i32,
    size_bytes: i64,
    content_md5: String,
}

async fn complete_upload(
    State(state): State<MultipartState>,
    Path((session_id, object_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
    Json(body): Json<CompleteMultipartRequest>,
) -> Result<Json<EvidenceReceipt>, ApiError> {
    let grant = grant_for_session(&state, session_id, &headers).await?;
    if body.sha256.len() != 64
        || !body
            .sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(invalid_request());
    }
    let evidence = evidence_object(&state, session_id, object_id).await?;
    if evidence.sha256 != body.sha256 {
        return Err(conflict());
    }
    if evidence.state == "verified" {
        let row = sqlx::query_as::<_, (i64, Option<OffsetDateTime>, Option<String>)>("SELECT stored_size_bytes,verified_at,storage_etag FROM evidence_objects WHERE session_id=$1 AND object_id=$2")
            .bind(session_id).bind(object_id).fetch_one(&state.db).await.map_err(|_| unavailable())?;
        let multipart = sqlx::query_as::<_, (String, Option<String>)>(
            "SELECT state,completed_etag FROM evidence_multipart_uploads WHERE session_id=$1 AND object_id=$2",
        )
        .bind(session_id)
        .bind(object_id)
        .fetch_optional(&state.db)
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(integrity_error)?;
        let multipart_etag =
            verified_multipart_etag(&multipart.0, row.2.as_deref(), multipart.1.as_deref())?;
        return Ok(Json(EvidenceReceipt {
            object_id,
            state: EvidenceState::Verified,
            size_bytes: row.0.max(0) as u64,
            integrity_verification: EvidenceIntegrityVerification::multipart_part_md5_etag(
                multipart_etag,
            ),
            sha256: evidence.sha256,
            verified_at: row.1.map(|time| time.unix_timestamp()),
            media_validation_status: "pending".into(),
            review_status: "pending".into(),
        }));
    }
    if !upload_deadline_is_open(evidence.upload_deadline, OffsetDateTime::now_utc()) {
        return Err(forbidden());
    }
    let (
        upload_id,
        mut multipart_state,
        part_size,
        completed_etag,
        multipart_object_key,
        stale_claim,
    ) = multipart_upload(&state, session_id, object_id).await?;
    if part_size != PART_SIZE_BYTES {
        return Err(conflict());
    }
    let expected_count = expected_part_count(evidence.size_bytes)?;
    let reservations = sqlx::query_as::<_, (i32, i64, String)>(
        "SELECT part_number,size_bytes,content_md5 FROM evidence_multipart_parts WHERE session_id=$1 AND object_id=$2 ORDER BY part_number",
    )
    .bind(session_id)
    .bind(object_id)
    .fetch_all(&state.db)
    .await
    .map_err(|_| unavailable())?
    .into_iter()
    .map(|(part_number, size_bytes, content_md5)| PartReservation { part_number, size_bytes, content_md5 })
    .collect::<Vec<_>>();
    validate_reservations(&reservations, evidence.size_bytes, expected_count)?;
    let expected_etag = composite_etag(&reservations)?;
    if multipart_state == "active" {
        let claimed = sqlx::query(
            "UPDATE evidence_multipart_uploads SET state='completing',updated_at=now()
             WHERE session_id=$1 AND object_id=$2 AND upload_id=$3 AND state='active'",
        )
        .bind(session_id)
        .bind(object_id)
        .execute(&state.db)
        .await
        .map_err(|_| unavailable())?
        .rows_affected();
        if claimed != 1 {
            return Err(unavailable());
        }
        multipart_state = "completing".into();
    } else if multipart_state == "completing" {
        if !stale_claim {
            return Err(unavailable());
        }
        let claimed = sqlx::query(
            "UPDATE evidence_multipart_uploads SET updated_at=now()
             WHERE session_id=$1 AND object_id=$2 AND upload_id=$3 AND state='completing'
               AND updated_at < now() - interval '2 minutes'",
        )
        .bind(session_id)
        .bind(object_id)
        .bind(&upload_id)
        .execute(&state.db)
        .await
        .map_err(|_| unavailable())?
        .rows_affected();
        if claimed != 1 {
            return Err(unavailable());
        }
    } else if multipart_state != "completed" {
        return Err(unavailable());
    }
    let (object_etag, completed) = if multipart_state == "completed" {
        if completed_etag.as_deref() != Some(expected_etag.as_str())
            || !verify_completed_object(
                &state,
                &multipart_object_key,
                evidence.size_bytes,
                &expected_etag,
                expected_count,
            )
            .await?
        {
            return Err(integrity_error());
        }
        (expected_etag.clone(), true)
    } else if multipart_state != "completing" {
        return Err(conflict());
    } else {
        match remote_parts(&state, &multipart_object_key, &upload_id).await {
            Ok(parts) => {
                validate_remote_parts(&parts, &reservations)?;
                let completed_parts = parts
                    .into_iter()
                    .map(|part| {
                        CompletedPart::builder()
                            .part_number(part.part_number)
                            .e_tag(part.etag)
                            .build()
                    })
                    .collect::<Vec<_>>();
                let upload = CompletedMultipartUpload::builder()
                    .set_parts(Some(completed_parts))
                    .build();
                let _slot = storage_slot(&state).await?;
                match state
                    .storage
                    .complete_multipart_upload()
                    .bucket(&state.bucket)
                    .key(&multipart_object_key)
                    .upload_id(&upload_id)
                    .multipart_upload(upload)
                    .send()
                    .await
                {
                    Ok(result) => (
                        result
                            .e_tag()
                            .unwrap_or(&expected_etag)
                            .trim_matches('"')
                            .to_owned(),
                        true,
                    ),
                    Err(_) => {
                        recover_completed_object(
                            &state,
                            &evidence,
                            &multipart_object_key,
                            &expected_etag,
                            expected_count,
                        )
                        .await?
                    }
                }
            }
            Err(_) => {
                recover_completed_object(
                    &state,
                    &evidence,
                    &multipart_object_key,
                    &expected_etag,
                    expected_count,
                )
                .await?
            }
        }
    };
    if !completed || object_etag != expected_etag {
        return Err(integrity_error());
    }
    let head = {
        let _slot = storage_slot(&state).await?;
        state
            .storage
            .head_object()
            .bucket(&state.bucket)
            .key(&multipart_object_key)
            .send()
            .await
            .map_err(|_| unavailable())?
    };
    if head.content_length().unwrap_or(-1) != evidence.size_bytes {
        return Err(integrity_error());
    }
    let mut tx = state.db.begin().await.map_err(|_| unavailable())?;
    let session = sqlx::query_as::<_, (String, OffsetDateTime, i64)>(
        "SELECT status,upload_deadline,revision FROM sessions WHERE id=$1 FOR UPDATE",
    )
    .bind(session_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| unavailable())?
    .ok_or_else(unauthorized)?;
    if session.0 == "revoked"
        || session.1 <= OffsetDateTime::now_utc()
        || session.1 != grant.upload_deadline
    {
        return Err(forbidden());
    }
    let verified_at: Option<OffsetDateTime> = sqlx::query_scalar(
        "UPDATE evidence_objects SET state='verified',stored_size_bytes=$3,storage_etag=$4,verified_at=now(),updated_at=now() WHERE session_id=$1 AND object_id=$2 AND state='uploading' AND object_key=$5 RETURNING verified_at",
    )
    .bind(session_id)
    .bind(object_id)
    .bind(evidence.size_bytes)
    .bind(&object_etag)
    .bind(&multipart_object_key)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    if verified_at.is_none() {
        return Err(conflict());
    }
    let revision: i64 = sqlx::query_scalar(
        "UPDATE sessions SET revision=revision+1,status=CASE WHEN status IN ('admitted','recording') THEN 'uploading' ELSE status END,updated_at=now() WHERE id=$1 RETURNING revision",
    )
    .bind(session_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    let multipart_updated = sqlx::query("UPDATE evidence_multipart_uploads SET state='completed',completed_etag=$4,updated_at=now() WHERE session_id=$1 AND object_id=$2 AND upload_id=$3 AND object_key=$5 AND state IN ('completing','completed') AND (completed_etag IS NULL OR completed_etag=$4)")
        .bind(session_id).bind(object_id).bind(&upload_id).bind(&object_etag).bind(&multipart_object_key).execute(&mut *tx).await.map_err(|_| unavailable())?.rows_affected();
    if multipart_updated != 1 {
        return Err(conflict());
    }
    sqlx::query("INSERT INTO outbox(aggregate_id,revision,event_type,payload) VALUES($1,$2,'evidence.verified',jsonb_build_object('session_id',$1::text,'object_id',$3::text,'size_bytes',$4::bigint,'sha256',$5::text,'multipart_etag',$6::text,'integrity_verification',jsonb_build_object('object_size','provider_verified','storage_checksum',jsonb_build_object('method','multipart_etag_part_md5','value',$6::text),'whole_object_sha256','client_declared')))" )
        .bind(session_id).bind(revision).bind(object_id).bind(evidence.size_bytes).bind(&evidence.sha256).bind(&object_etag)
        .execute(&mut *tx).await.map_err(|_| unavailable())?;
    tx.commit().await.map_err(|_| unavailable())?;
    Ok(Json(EvidenceReceipt {
        object_id,
        state: EvidenceState::Verified,
        size_bytes: evidence.size_bytes as u64,
        integrity_verification: EvidenceIntegrityVerification::multipart_part_md5_etag(object_etag),
        sha256: evidence.sha256,
        verified_at: verified_at.map(|time| time.unix_timestamp()),
        media_validation_status: "pending".into(),
        review_status: "pending".into(),
    }))
}

fn verified_multipart_etag<'a>(
    state: &str,
    storage_etag: Option<&'a str>,
    completed_etag: Option<&'a str>,
) -> Result<&'a str, ApiError> {
    match (state, storage_etag, completed_etag) {
        ("completed", Some(stored), Some(completed))
            if !completed.trim().is_empty() && stored == completed =>
        {
            Ok(completed)
        }
        _ => Err(integrity_error()),
    }
}

async fn abort_upload(
    State(state): State<MultipartState>,
    Path((session_id, object_id)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    grant_for_session(&state, session_id, &headers).await?;
    let existing = sqlx::query_as::<_, (String, String, String)>(
        "SELECT upload_id,state,object_key FROM evidence_multipart_uploads WHERE session_id=$1 AND object_id=$2",
    )
    .bind(session_id)
    .bind(object_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|_| unavailable())?;
    let Some((upload_id, upload_state, object_key)) = existing else {
        return Ok(StatusCode::NO_CONTENT);
    };
    if upload_state != "active" {
        return Ok(StatusCode::NO_CONTENT);
    }
    {
        let _slot = storage_slot(&state).await?;
        state
            .storage
            .abort_multipart_upload()
            .bucket(&state.bucket)
            .key(&object_key)
            .upload_id(&upload_id)
            .send()
            .await
            .map_err(|_| unavailable())?;
    }
    sqlx::query("UPDATE evidence_multipart_uploads SET state='aborted',updated_at=now() WHERE session_id=$1 AND object_id=$2 AND state='active'")
        .bind(session_id).bind(object_id).execute(&state.db).await.map_err(|_| unavailable())?;
    Ok(StatusCode::NO_CONTENT)
}

async fn remote_parts(
    state: &MultipartState,
    key: &str,
    upload_id: &str,
) -> Result<Vec<MultipartPart>, ApiError> {
    let _slot = storage_slot(state).await?;
    let result = state
        .storage
        .list_parts()
        .bucket(&state.bucket)
        .key(key)
        .upload_id(upload_id)
        .max_parts(1000)
        .send()
        .await
        .map_err(|_| unavailable())?;
    result
        .parts()
        .iter()
        .map(|part| {
            Ok(MultipartPart {
                part_number: part.part_number().ok_or_else(unavailable)?,
                size_bytes: part.size().ok_or_else(unavailable)?,
                etag: part
                    .e_tag()
                    .ok_or_else(unavailable)?
                    .trim_matches('"')
                    .to_owned(),
            })
        })
        .collect()
}

async fn recover_completed_object(
    state: &MultipartState,
    evidence: &EvidenceObject,
    object_key: &str,
    expected_etag: &str,
    expected_parts: i32,
) -> Result<(String, bool), ApiError> {
    let _slot = storage_slot(state).await?;
    let head = match state
        .storage
        .head_object()
        .bucket(&state.bucket)
        .key(object_key)
        .send()
        .await
    {
        Ok(head) => head,
        Err(error)
            if error.as_service_error().is_some_and(|service_error| {
                matches!(service_error.meta().code(), Some("NoSuchKey" | "NotFound"))
            }) =>
        {
            return Ok((String::new(), false));
        }
        Err(_) => return Err(unavailable()),
    };
    let etag = head
        .e_tag()
        .unwrap_or_default()
        .trim_matches('"')
        .to_owned();
    if head.content_length().unwrap_or(-1) != evidence.size_bytes
        || !etag.eq_ignore_ascii_case(expected_etag)
        || !etag.ends_with(&format!("-{expected_parts}"))
    {
        return Err(conflict());
    }
    Ok((etag, true))
}

fn validate_reservations(
    parts: &[PartReservation],
    total_size: i64,
    expected_count: i32,
) -> Result<(), ApiError> {
    if parts.len() != expected_count as usize {
        return Err(conflict());
    }
    let mut total = 0i64;
    for (index, part) in parts.iter().enumerate() {
        let number = index as i32 + 1;
        if part.part_number != number
            || part.size_bytes != expected_part_size(total_size, expected_count, number)?
        {
            return Err(conflict());
        }
        valid_md5_b64(&part.content_md5)?;
        total = total
            .checked_add(part.size_bytes)
            .ok_or_else(invalid_request)?;
    }
    if total != total_size {
        return Err(conflict());
    }
    Ok(())
}

fn validate_remote_parts(
    remote: &[MultipartPart],
    reserved: &[PartReservation],
) -> Result<(), ApiError> {
    if remote.len() != reserved.len() {
        return Err(conflict());
    }
    for (remote, reserved) in remote.iter().zip(reserved) {
        let expected_etag = hex::encode(valid_md5_b64(&reserved.content_md5)?);
        if remote.part_number != reserved.part_number
            || remote.size_bytes != reserved.size_bytes
            || !remote.etag.eq_ignore_ascii_case(&expected_etag)
        {
            return Err(integrity_error());
        }
    }
    Ok(())
}

fn constant_time_equal(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |diff, (a, b)| diff | (a ^ b))
        == 0
}
fn unauthorized() -> ApiError {
    ApiError {
        code: "unauthorized",
        message: "Valid session credential required",
    }
}
fn forbidden() -> ApiError {
    ApiError {
        code: "forbidden",
        message: "Session does not grant evidence upload",
    }
}
fn unavailable() -> ApiError {
    ApiError {
        code: "unavailable",
        message: "Multipart upload service unavailable",
    }
}
fn not_found() -> ApiError {
    ApiError {
        code: "not_found",
        message: "Evidence object or multipart upload was not found",
    }
}
fn conflict() -> ApiError {
    ApiError {
        code: "conflict",
        message: "Multipart state conflicts with the registered evidence manifest",
    }
}
fn invalid_request() -> ApiError {
    ApiError {
        code: "invalid_request",
        message: "Multipart request is invalid or exceeds configured limits",
    }
}
fn integrity_error() -> ApiError {
    ApiError {
        code: "integrity_error",
        message: "Multipart parts do not match the registered sizes and checksums",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn md5_b64(bytes: &[u8]) -> String {
        STANDARD.encode(Md5::digest(bytes))
    }

    #[test]
    fn multipart_part_bounds_match_registered_file_size() {
        let total = PART_SIZE_BYTES * 2 + 123;
        let count = expected_part_count(total).unwrap();
        assert_eq!(count, 3);
        assert_eq!(
            expected_part_size(total, count, 1).unwrap(),
            PART_SIZE_BYTES
        );
        assert_eq!(expected_part_size(total, count, 3).unwrap(), 123);
        assert!(expected_part_size(total, count, 4).is_err());
        assert!(expected_part_count(PART_SIZE_BYTES).is_err());
    }

    #[test]
    fn reservations_are_contiguous_and_exact_size() {
        let total = PART_SIZE_BYTES + 17;
        let reservations = vec![
            PartReservation {
                part_number: 1,
                size_bytes: PART_SIZE_BYTES,
                content_md5: md5_b64(b"part1"),
            },
            PartReservation {
                part_number: 2,
                size_bytes: 17,
                content_md5: md5_b64(b"part2"),
            },
        ];
        assert!(validate_reservations(&reservations, total, 2).is_ok());
        let mut skipped = reservations.clone();
        skipped[1].part_number = 3;
        assert!(validate_reservations(&skipped, total, 2).is_err());
    }

    #[test]
    fn multipart_etag_uses_part_md5s_not_a_plain_file_md5() {
        let parts = vec![
            PartReservation {
                part_number: 1,
                size_bytes: 8,
                content_md5: md5_b64(b"first"),
            },
            PartReservation {
                part_number: 2,
                size_bytes: 9,
                content_md5: md5_b64(b"second"),
            },
        ];
        assert_eq!(composite_etag(&parts).unwrap().split('-').last(), Some("2"));
        assert_ne!(
            composite_etag(&parts).unwrap(),
            hex::encode(Md5::digest(b"firstsecond"))
        );
    }

    #[test]
    fn relay_requires_explicit_positive_limits_and_caps_concurrency() {
        assert!(relay_limits_valid(1, 1, 1));
        assert!(relay_limits_valid(8, 1024, 2048));
        assert!(!relay_limits_valid(0, 1024, 2048));
        assert!(!relay_limits_valid(9, 1024, 2048));
        assert!(!relay_limits_valid(2, 0, 2048));
        assert!(!relay_limits_valid(2, 1024, 0));
    }

    #[test]
    fn upload_recovery_cannot_cross_the_original_deadline() {
        let deadline = OffsetDateTime::from_unix_timestamp(100).unwrap();
        assert!(upload_deadline_is_open(
            deadline,
            deadline - time::SignedDuration::nanoseconds(1)
        ));
        assert!(!upload_deadline_is_open(deadline, deadline));
        assert!(!upload_deadline_is_open(
            deadline,
            OffsetDateTime::from_unix_timestamp(101).unwrap()
        ));
    }

    #[test]
    fn relay_body_size_is_bounded_even_without_a_content_length_header() {
        let exact = HeaderValue::from_static("8");
        let wrong = HeaderValue::from_static("9");
        let invalid = HeaderValue::from_static("unknown");
        assert!(validate_relay_content_length(None, 8).is_ok());
        assert!(validate_relay_content_length(Some(&exact), 8).is_ok());
        assert!(validate_relay_content_length(Some(&wrong), 8).is_err());
        assert!(validate_relay_content_length(Some(&invalid), 8).is_err());
        assert!(validate_relay_content_length(None, PART_SIZE_BYTES + 1).is_err());
    }

    #[test]
    fn verified_multipart_retry_requires_consistent_completed_etag() {
        assert_eq!(
            verified_multipart_etag("completed", Some("etag-2"), Some("etag-2")).unwrap(),
            "etag-2"
        );
        for (state, storage, completed) in [
            ("completed", None, Some("etag-2")),
            ("completed", Some("etag-2"), None),
            ("completed", Some("etag-1"), Some("etag-2")),
            ("completed", Some(""), Some("")),
            ("active", Some("etag-2"), Some("etag-2")),
        ] {
            assert!(verified_multipart_etag(state, storage, completed).is_err());
        }
    }
}
