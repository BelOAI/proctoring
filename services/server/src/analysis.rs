//! Bounded, versioned persistence for machine-generated transcripts and
//! detector results. Human annotations use their separate review model.

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use proctoring_contracts::{
    AnalysisProvenance, AutomatedFinding, AutomatedFindingCreate, AutomatedFindingPage,
    FindingSeverity, FindingStatus, ReviewTechnicalEvent, ReviewTechnicalEventPage, TranscriptPage,
    TranscriptSegment, TranscriptSegmentCreate, TranscriptStatus,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use std::{future::Future, pin::Pin, sync::Arc};
use time::OffsetDateTime;
use uuid::Uuid;

const PAGE_LIMIT: i64 = 500;
const TRANSCRIPT_MAX_BYTES: usize = 48 * 1024;
const FINDING_DETAILS_MAX_BYTES: usize = 32 * 1024;
const ANALYSIS_BODY_MAX_BYTES: usize = 128 * 1024;

#[derive(Clone, Debug)]
pub struct AnalysisGrant {
    pub kind: String,
    pub session_id: Option<Uuid>,
    pub collection_id: Uuid,
    pub scopes: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct AnalysisPrincipal {
    pub subject: String,
    pub token_expires_at: i64,
    pub grants: Vec<AnalysisGrant>,
}

#[derive(Clone, Copy, Debug)]
pub enum AnalysisAuthError {
    Unauthorized,
    Unavailable,
}

pub type AnalysisAuthFuture<'a> =
    Pin<Box<dyn Future<Output = Result<AnalysisPrincipal, AnalysisAuthError>> + Send + 'a>>;

/// The host supplies its already configured OIDC/JWKS verifier through this
/// adapter. The module rechecks entitlement scope and exact collection/session
/// binding against PostgreSQL before every read or write.
pub trait AnalysisAuthorizer: Send + Sync + 'static {
    fn authorize<'a>(&'a self, headers: &'a HeaderMap) -> AnalysisAuthFuture<'a>;
}

#[derive(Clone)]
pub struct AnalysisState {
    db: PgPool,
    authorizer: Arc<dyn AnalysisAuthorizer>,
}

impl AnalysisState {
    pub fn new(db: PgPool, authorizer: Arc<dyn AnalysisAuthorizer>) -> Self {
        Self { db, authorizer }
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
            _ => StatusCode::SERVICE_UNAVAILABLE,
        };
        let mut response = (status, Json(self)).into_response();
        if status == StatusCode::SERVICE_UNAVAILABLE {
            response
                .headers_mut()
                .insert("retry-after", axum::http::HeaderValue::from_static("1"));
        }
        response
    }
}

pub fn router(state: AnalysisState) -> Router {
    Router::new()
        .route(
            "/sessions/{session_id}/analysis/transcripts",
            get(list_transcripts).post(write_transcript),
        )
        .route(
            "/sessions/{session_id}/analysis/findings",
            get(list_findings).post(write_finding),
        )
        .route(
            "/sessions/{session_id}/analysis/events",
            get(list_technical_events),
        )
        .layer(DefaultBodyLimit::max(ANALYSIS_BODY_MAX_BYTES))
        .with_state(state)
}

const REVIEW_EVENT_KINDS: &[&str] = &[
    "capture.started",
    "capture.stopped",
    "capture.interrupted",
    "capture.deadline_reached",
    "capture.source_started",
    "capture.source_state",
    "capture.source_failure",
    "capture.source_unavailable",
    "capture.coverage_gap",
    "analysis.input_activity",
    "analysis.process_risk",
    "analysis.audio_level",
    "analysis.capacity",
    "analysis.ocr_overload",
    "analysis.ocr",
    "analysis.gaze",
    "analysis.face_presence",
];

async fn list_technical_events(
    State(state): State<AnalysisState>,
    Path(session_id): Path<Uuid>,
    headers: HeaderMap,
    Query(query): Query<PageQuery>,
) -> Result<Json<ReviewTechnicalEventPage>, ApiError> {
    let context = review_context(&state, session_id, &headers, "review:read").await?;
    let (after, limit) = page_bounds(&query)?;
    // A seek can land in the middle of a period of reduced analysis. Include
    // the last applicable transition once, in normal sequence/cursor order.
    // A capture boundary or a return to full capacity cancels that carry-in.
    let rows = sqlx::query_as::<_, (i64, String, i64, Value)>(
        "SELECT sequence,event_type,review_start_ms,payload FROM session_events
         WHERE session_id=$1 AND sequence>$2 AND event_type=ANY($3)
           AND ($5::bigint IS NULL OR (review_start_ms<$6 AND (
                review_start_ms>=$5 OR review_end_ms>$5 OR sequence=(
                    SELECT CASE WHEN event_type='analysis.capacity'
                              AND payload->>'permittedThrough' IN ('paused','lightweight','camera')
                                THEN sequence END
                    FROM session_events WHERE session_id=$1 AND review_start_ms<=$5
                      AND event_type IN ('analysis.capacity','capture.started','capture.stopped',
                                         'capture.interrupted','capture.deadline_reached')
                    ORDER BY review_start_ms DESC,sequence DESC LIMIT 1
                )
           ))) ORDER BY sequence LIMIT $4",
    )
    .bind(session_id)
    .bind(after)
    .bind(REVIEW_EVENT_KINDS)
    .bind(limit + 1)
    .bind(query.start_ms)
    .bind(query.end_ms)
    .fetch_all(&state.db)
    .await
    .map_err(|_| unavailable())?;
    record_analysis_read(
        &state.db,
        session_id,
        &context.actor,
        "review.technical_events_read",
        after,
        rows.len().min(limit as usize),
    )
    .await?;
    let has_more = rows.len() as i64 > limit;
    let items = rows
        .into_iter()
        .take(limit as usize)
        .map(|(sequence, kind, occurred_at_ms, payload)| {
            project_technical_event(sequence, kind, occurred_at_ms, payload)
        })
        .collect::<Vec<_>>();
    let next_sequence = if has_more {
        items.last().map(|item| item.sequence)
    } else {
        None
    };
    Ok(Json(ReviewTechnicalEventPage {
        items,
        next_sequence,
    }))
}

fn project_technical_event(
    sequence: i64,
    kind: String,
    occurred_at_ms: i64,
    payload: Value,
) -> ReviewTechnicalEvent {
    let result = payload.get("result").unwrap_or(&payload);
    let source_id = safe_label(
        payload
            .get("sourceId")
            .or_else(|| payload.get("source_id"))
            .or_else(|| result.get("sourceId"))
            .or_else(|| result.get("source_id")),
    );
    let state = safe_state(
        payload
            .get("state")
            .or_else(|| payload.get("status"))
            .or_else(|| payload.get("coverageState"))
            .or_else(|| payload.get("coverage_state"))
            .or_else(|| result.get("state"))
            .or_else(|| result.get("status")),
    );
    let summary = match kind.as_str() {
        "capture.started" => "Capture started",
        "capture.stopped" => "Capture stopped",
        "capture.interrupted" => "Capture interrupted",
        "capture.deadline_reached" => "Capture deadline reached",
        "capture.source_started" => "Capture source started",
        "capture.source_state" => "Capture source state changed",
        "capture.source_failure" => "Capture source failed",
        "capture.source_unavailable" => "Capture source unavailable",
        "capture.coverage_gap" => "Capture coverage gap",
        "analysis.input_activity" => "Input activity sampled",
        "analysis.process_risk" => "Process risk rule matched",
        "analysis.audio_level" => "Audio level sampled",
        "analysis.capacity" => "On-device analysis capacity changed",
        "analysis.ocr_overload" => "OCR analysis overloaded",
        "analysis.ocr" => "OCR analysis result",
        "analysis.gaze" => "Gaze analysis result",
        "analysis.face_presence" => "Face presence analysis result",
        _ => "Technical event unavailable",
    }
    .to_owned();
    let mut details = serde_json::Map::new();
    if kind == "analysis.capacity" {
        if let Some(level @ ("paused" | "lightweight" | "camera" | "screen")) =
            payload["permittedThrough"].as_str()
        {
            details.insert("permitted_through".into(), Value::from(level));
        }
    } else if kind == "analysis.input_activity" {
        let counts = payload.get("counts").unwrap_or(&payload);
        for field in [
            "keyPresses",
            "pointerMoves",
            "pointerClicks",
            "scrollEvents",
            "droppedEvents",
        ] {
            if let Some(value) = counts
                .get(field)
                .and_then(Value::as_u64)
                .filter(|n| *n <= 1_000_000)
            {
                details.insert(field.to_owned(), Value::from(value));
            }
        }
    } else if kind == "analysis.process_risk" {
        if let Some(matches) = payload.get("matches").and_then(Value::as_array) {
            let safe: Vec<Value> = matches
                .iter()
                .take(64)
                .filter_map(|entry| {
                    let rule_id = safe_label(entry.get("ruleId").or_else(|| entry.get("rule_id")))?;
                    let executable = safe_label(
                        entry
                            .get("executableName")
                            .or_else(|| entry.get("executable_name")),
                    )?;
                    Some(serde_json::json!({"rule_id":rule_id,"executable_name":executable}))
                })
                .collect();
            details.insert("matches".into(), Value::Array(safe));
        }
    } else if kind == "analysis.ocr" {
        let summary = proctoring_contracts::ocr::summary(&payload);
        if let Some(ids) = summary.get("ruleIds") {
            details.insert("rule_ids".into(), ids.clone());
        }
        if let Some(hash) = summary.get("modelSha256") {
            details.insert("model_sha256".into(), hash.clone());
        }
        if let Some(count) = payload
            .get("wordCount")
            .or_else(|| payload.get("word_count"))
            .and_then(Value::as_u64)
            .or_else(|| {
                result
                    .get("words")
                    .and_then(Value::as_array)
                    .map(|words| words.len() as u64)
            })
            .filter(|n| *n <= 1_000_000)
        {
            details.insert("word_count".into(), Value::from(count));
        }
    } else if kind == "analysis.gaze" || kind == "analysis.face_presence" {
        if let Some(confidence) = payload
            .get("confidence")
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && (0.0..=1.0).contains(n))
        {
            details.insert("confidence".into(), Value::from(confidence));
        }
        if kind == "analysis.face_presence" {
            if let Some(count) = payload
                .get("faceCount")
                .or_else(|| payload.get("face_count"))
                .and_then(Value::as_u64)
                .filter(|n| *n <= 16)
            {
                details.insert("face_count".into(), Value::from(count));
            }
        }
    }
    ReviewTechnicalEvent {
        sequence,
        kind,
        occurred_at_ms,
        source_id,
        state,
        summary,
        details: Value::Object(details),
    }
}

fn safe_label(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?.trim();
    if text.is_empty() || text.len() > 128 || text.chars().any(char::is_control) {
        return None;
    }
    Some(text.to_owned())
}

fn safe_state(value: Option<&Value>) -> Option<String> {
    let state = value?.as_str()?;
    let normalized = state.to_ascii_lowercase();
    [
        "available",
        "partial",
        "unavailable",
        "failed",
        "complete",
        "detected",
        "not_detected",
        "gap",
        "captured",
        "recording",
        "interrupted",
        "started",
        "stopped",
    ]
    .contains(&normalized.as_str())
    .then_some(normalized)
}

#[derive(Clone)]
struct ReviewContext {
    actor: String,
    collection_id: Uuid,
    timeline_end_ms: i64,
    retention_deadline: OffsetDateTime,
}

async fn review_context(
    state: &AnalysisState,
    session_id: Uuid,
    headers: &HeaderMap,
    required_scope: &str,
) -> Result<ReviewContext, ApiError> {
    let principal = state
        .authorizer
        .authorize(headers)
        .await
        .map_err(|error| match error {
            AnalysisAuthError::Unauthorized => unauthorized(),
            AnalysisAuthError::Unavailable => unavailable(),
        })?;
    if principal.subject.trim().is_empty()
        || principal.token_expires_at <= OffsetDateTime::now_utc().unix_timestamp()
    {
        return Err(unauthorized());
    }
    let row = sqlx::query_as::<_, (Uuid, String, String, i64, OffsetDateTime)>(
        "SELECT s.collection_id,s.status,s.storage_status,COALESCE((SELECT duration_ms FROM session_manifests m WHERE m.session_id=s.id),0),s.retention_deadline FROM sessions s WHERE s.id=$1",
    )
    .bind(session_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|_| unavailable())?
    .ok_or_else(not_found)?;
    let expected_kinds: &[&str] = match required_scope {
        "analysis:write" => &["analysis", "analyzer", "system_analysis"],
        "review:read" => &["reviewer", "system_analysis"],
        _ => &["reviewer"],
    };
    let effective_scope = required_scope;
    let permitted = principal.grants.iter().any(|grant| {
        expected_kinds.contains(&grant.kind.as_str())
            && grant.collection_id == row.0
            && (grant.session_id == Some(session_id) || grant.session_id.is_none())
            && grant.scopes.iter().any(|scope| scope == effective_scope)
    });
    if !permitted || row.1 == "revoked" {
        return Err(forbidden());
    }
    let active_review =
        required_scope == "review:read" && matches!(row.1.as_str(), "recording" | "uploading");
    if !active_review && (row.1 != "completed" || row.2 != "complete" || row.3 <= 0) {
        return Err(conflict());
    }
    if row.4 <= OffsetDateTime::now_utc() {
        return Err(forbidden());
    }
    Ok(ReviewContext {
        actor: principal.subject,
        collection_id: row.0,
        timeline_end_ms: row.3,
        retention_deadline: row.4,
    })
}

#[derive(Deserialize)]
struct PageQuery {
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    after_sequence: Option<i64>,
    limit: Option<i64>,
}

fn page_bounds(query: &PageQuery) -> Result<(i64, i64), ApiError> {
    let after = query.after_sequence.unwrap_or(0);
    let limit = query.limit.unwrap_or(100);
    if !crate::review::valid_bounds(query.start_ms, query.end_ms)
        || after < 0
        || !(1..=PAGE_LIMIT).contains(&limit)
    {
        return Err(invalid_request());
    }
    Ok((after, limit))
}

async fn list_transcripts(
    State(state): State<AnalysisState>,
    Path(session_id): Path<Uuid>,
    headers: HeaderMap,
    Query(query): Query<PageQuery>,
) -> Result<Json<TranscriptPage>, ApiError> {
    let context = review_context(&state, session_id, &headers, "review:read").await?;
    let (after, limit) = page_bounds(&query)?;
    let rows = sqlx::query_as::<_, (Uuid, Uuid, i64, String, i64, i64, String, Option<String>, String, Value, i64)>(
        "SELECT transcript_id,session_id,sequence,source_id,started_at_ms,ended_at_ms,text,language,status,provenance,extract(epoch from created_at)::bigint FROM transcript_segments WHERE session_id=$1 AND sequence>$2 AND ($4::bigint IS NULL OR (started_at_ms<$5 AND (started_at_ms>=$4 OR ended_at_ms>$4))) ORDER BY sequence LIMIT $3",
    )
    .bind(session_id)
    .bind(after)
    .bind(limit + 1).bind(query.start_ms).bind(query.end_ms)
    .fetch_all(&state.db)
    .await
    .map_err(|_| unavailable())?;
    record_analysis_read(
        &state.db,
        session_id,
        &context.actor,
        "analysis.transcripts_read",
        after,
        rows.len().min(limit as usize),
    )
    .await?;
    let has_more = rows.len() as i64 > limit;
    let mut items = Vec::with_capacity(rows.len().min(limit as usize));
    for row in rows.into_iter().take(limit as usize) {
        items.push(TranscriptSegment {
            transcript_id: row.0,
            session_id: row.1,
            sequence: row.2,
            source_id: row.3,
            started_at_ms: row.4,
            ended_at_ms: row.5,
            text: row.6,
            language: row.7,
            status: serde_json::from_value(Value::String(row.8)).map_err(|_| unavailable())?,
            provenance: serde_json::from_value(row.9).map_err(|_| unavailable())?,
            created_at: row.10,
        });
    }
    let next_sequence = if has_more {
        items.last().map(|item| item.sequence)
    } else {
        None
    };
    Ok(Json(TranscriptPage {
        items,
        next_sequence,
    }))
}

async fn list_findings(
    State(state): State<AnalysisState>,
    Path(session_id): Path<Uuid>,
    headers: HeaderMap,
    Query(query): Query<PageQuery>,
) -> Result<Json<AutomatedFindingPage>, ApiError> {
    let context = review_context(&state, session_id, &headers, "review:read").await?;
    let (after, limit) = page_bounds(&query)?;
    let rows = sqlx::query_as::<_, (Uuid, Uuid, i64, String, i64, i64, Option<String>, Option<String>, String, Value, String, Value, i64)>(
        "SELECT finding_id,session_id,sequence,source_id,started_at_ms,ended_at_ms,finding_type,severity,summary,details,status,provenance,extract(epoch from created_at)::bigint FROM automated_findings WHERE session_id=$1 AND sequence>$2 AND ($4::bigint IS NULL OR (started_at_ms<$5 AND (started_at_ms>=$4 OR ended_at_ms>$4))) ORDER BY sequence LIMIT $3",
    )
    .bind(session_id)
    .bind(after)
    .bind(limit + 1).bind(query.start_ms).bind(query.end_ms)
    .fetch_all(&state.db)
    .await
    .map_err(|_| unavailable())?;
    record_analysis_read(
        &state.db,
        session_id,
        &context.actor,
        "analysis.findings_read",
        after,
        rows.len().min(limit as usize),
    )
    .await?;
    let has_more = rows.len() as i64 > limit;
    let mut items = Vec::with_capacity(rows.len().min(limit as usize));
    for row in rows.into_iter().take(limit as usize) {
        items.push(AutomatedFinding {
            finding_id: row.0,
            session_id: row.1,
            sequence: row.2,
            source_id: row.3,
            started_at_ms: row.4,
            ended_at_ms: row.5,
            finding_type: row.6,
            severity: row
                .7
                .map(|value| serde_json::from_value(Value::String(value)))
                .transpose()
                .map_err(|_| unavailable())?,
            summary: row.8,
            details: row.9,
            status: serde_json::from_value(Value::String(row.10)).map_err(|_| unavailable())?,
            provenance: serde_json::from_value(row.11).map_err(|_| unavailable())?,
            created_at: row.12,
        });
    }
    let next_sequence = if has_more {
        items.last().map(|item| item.sequence)
    } else {
        None
    };
    Ok(Json(AutomatedFindingPage {
        items,
        next_sequence,
    }))
}

async fn write_transcript(
    State(state): State<AnalysisState>,
    Path(session_id): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<TranscriptSegmentCreate>,
) -> Result<(StatusCode, Json<TranscriptSegment>), ApiError> {
    validate_source_and_time(&body.source_id, body.started_at_ms, body.ended_at_ms)?;
    validate_provenance(&body.provenance)?;
    if body.text.len() > TRANSCRIPT_MAX_BYTES
        || body
            .language
            .as_ref()
            .is_some_and(|value| value.is_empty() || value.len() > 32)
        || (body.status == TranscriptStatus::Complete && body.text.trim().is_empty())
        || (matches!(
            body.status,
            TranscriptStatus::Unavailable | TranscriptStatus::Failed
        ) && !body.text.trim().is_empty())
    {
        return Err(invalid_request());
    }
    let context = review_context(&state, session_id, &headers, "analysis:write").await?;
    validate_analysis_interval(
        &state.db,
        session_id,
        &context,
        &body.source_id,
        body.started_at_ms,
        body.ended_at_ms,
        body.status == TranscriptStatus::Complete,
    )
    .await?;
    let provenance = serde_json::to_value(&body.provenance).map_err(|_| invalid_request())?;
    let mut tx = state.db.begin().await.map_err(|_| unavailable())?;
    ensure_writable_session(&mut tx, session_id, &context).await?;
    let existing = sqlx::query_as::<_, (i64, String, i64, i64, String, Option<String>, String, Value, String, i64)>(
        "SELECT sequence,source_id,started_at_ms,ended_at_ms,text,language,status,provenance,writer_subject,extract(epoch from created_at)::bigint FROM transcript_segments WHERE session_id=$1 AND transcript_id=$2",
    )
    .bind(session_id)
    .bind(body.transcript_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| unavailable())?;
    if let Some(row) = existing {
        if row.1 != body.source_id
            || row.2 != body.started_at_ms
            || row.3 != body.ended_at_ms
            || row.4 != body.text
            || row.5 != body.language
            || row.6 != status_text(&body.status)
            || row.7 != provenance
            || row.8 != context.actor
        {
            return Err(conflict());
        }
        tx.commit().await.map_err(|_| unavailable())?;
        return Ok((
            StatusCode::OK,
            Json(TranscriptSegment {
                transcript_id: body.transcript_id,
                session_id,
                sequence: row.0,
                source_id: row.1,
                started_at_ms: row.2,
                ended_at_ms: row.3,
                text: row.4,
                language: row.5,
                status: body.status,
                provenance: body.provenance,
                created_at: row.9,
            }),
        ));
    }
    let sequence = next_sequence(&mut tx, session_id, true).await?;
    let created_at = sqlx::query_scalar::<_, i64>(
        "INSERT INTO transcript_segments(session_id,transcript_id,sequence,writer_subject,source_id,started_at_ms,ended_at_ms,text,language,status,provenance) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) RETURNING extract(epoch from created_at)::bigint",
    )
    .bind(session_id).bind(body.transcript_id).bind(sequence).bind(&context.actor)
    .bind(&body.source_id).bind(body.started_at_ms).bind(body.ended_at_ms).bind(&body.text)
    .bind(&body.language).bind(status_text(&body.status)).bind(&provenance)
    .fetch_one(&mut *tx).await.map_err(|_| conflict())?;
    write_outbox(
        &mut tx,
        session_id,
        "analysis.transcript_created",
        body.transcript_id,
        sequence,
        &body.source_id,
        body.started_at_ms,
        body.ended_at_ms,
        status_text(&body.status),
    )
    .await?;
    tx.commit().await.map_err(|_| unavailable())?;
    Ok((
        StatusCode::CREATED,
        Json(TranscriptSegment {
            transcript_id: body.transcript_id,
            session_id,
            sequence,
            source_id: body.source_id,
            started_at_ms: body.started_at_ms,
            ended_at_ms: body.ended_at_ms,
            text: body.text,
            language: body.language,
            status: body.status,
            provenance: body.provenance,
            created_at,
        }),
    ))
}

async fn write_finding(
    State(state): State<AnalysisState>,
    Path(session_id): Path<Uuid>,
    headers: HeaderMap,
    Json(body): Json<AutomatedFindingCreate>,
) -> Result<(StatusCode, Json<AutomatedFinding>), ApiError> {
    validate_source_and_time(&body.source_id, body.started_at_ms, body.ended_at_ms)?;
    validate_provenance(&body.provenance)?;
    let details = serde_json::to_vec(&body.details).map_err(|_| invalid_request())?;
    if body.summary.trim().is_empty()
        || body.summary.len() > 2_000
        || details.len() > FINDING_DETAILS_MAX_BYTES
    {
        return Err(invalid_request());
    }
    if body.status == FindingStatus::Detected {
        if body
            .finding_type
            .as_ref()
            .is_none_or(|value| value.is_empty() || value.len() > 96)
            || body.severity.is_none()
        {
            return Err(invalid_request());
        }
    } else if body.finding_type.is_some() || body.severity.is_some() {
        return Err(invalid_request());
    }
    let context = review_context(&state, session_id, &headers, "analysis:write").await?;
    validate_analysis_interval(
        &state.db,
        session_id,
        &context,
        &body.source_id,
        body.started_at_ms,
        body.ended_at_ms,
        false,
    )
    .await?;
    let provenance = serde_json::to_value(&body.provenance).map_err(|_| invalid_request())?;
    let details: Value = serde_json::from_slice(&details).map_err(|_| invalid_request())?;
    let mut tx = state.db.begin().await.map_err(|_| unavailable())?;
    ensure_writable_session(&mut tx, session_id, &context).await?;
    let existing = sqlx::query_as::<_, (i64, String, i64, i64, Option<String>, Option<String>, String, Value, String, Value, String, i64)>(
        "SELECT sequence,source_id,started_at_ms,ended_at_ms,finding_type,severity,summary,details,status,provenance,writer_subject,extract(epoch from created_at)::bigint FROM automated_findings WHERE session_id=$1 AND finding_id=$2",
    )
    .bind(session_id).bind(body.finding_id).fetch_optional(&mut *tx).await.map_err(|_| unavailable())?;
    if let Some(row) = existing {
        if row.1 != body.source_id
            || row.2 != body.started_at_ms
            || row.3 != body.ended_at_ms
            || row.4 != body.finding_type
            || row.5
                != body
                    .severity
                    .as_ref()
                    .map(|value| severity_text(value).to_owned())
            || row.6 != body.summary
            || row.7 != details
            || row.8 != finding_status_text(&body.status)
            || row.9 != provenance
            || row.10 != context.actor
        {
            return Err(conflict());
        }
        tx.commit().await.map_err(|_| unavailable())?;
        return Ok((
            StatusCode::OK,
            Json(AutomatedFinding {
                finding_id: body.finding_id,
                session_id,
                sequence: row.0,
                source_id: row.1,
                started_at_ms: row.2,
                ended_at_ms: row.3,
                finding_type: row.4,
                severity: body.severity,
                summary: row.6,
                details: row.7,
                status: body.status,
                provenance: body.provenance,
                created_at: row.11,
            }),
        ));
    }
    let sequence = next_sequence(&mut tx, session_id, false).await?;
    let created_at = sqlx::query_scalar::<_, i64>(
        "INSERT INTO automated_findings(session_id,finding_id,sequence,writer_subject,source_id,started_at_ms,ended_at_ms,finding_type,severity,summary,details,status,provenance) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13) RETURNING extract(epoch from created_at)::bigint",
    )
    .bind(session_id).bind(body.finding_id).bind(sequence).bind(&context.actor)
    .bind(&body.source_id).bind(body.started_at_ms).bind(body.ended_at_ms).bind(&body.finding_type)
    .bind(body.severity.as_ref().map(severity_text)).bind(&body.summary).bind(&details)
    .bind(finding_status_text(&body.status)).bind(&provenance)
    .fetch_one(&mut *tx).await.map_err(|_| conflict())?;
    write_outbox(
        &mut tx,
        session_id,
        "analysis.finding_created",
        body.finding_id,
        sequence,
        &body.source_id,
        body.started_at_ms,
        body.ended_at_ms,
        finding_status_text(&body.status),
    )
    .await?;
    tx.commit().await.map_err(|_| unavailable())?;
    Ok((
        StatusCode::CREATED,
        Json(AutomatedFinding {
            finding_id: body.finding_id,
            session_id,
            sequence,
            source_id: body.source_id,
            started_at_ms: body.started_at_ms,
            ended_at_ms: body.ended_at_ms,
            finding_type: body.finding_type,
            severity: body.severity,
            summary: body.summary,
            details,
            status: body.status,
            provenance: body.provenance,
            created_at,
        }),
    ))
}

async fn validate_analysis_interval(
    db: &PgPool,
    session_id: Uuid,
    context: &ReviewContext,
    source_id: &str,
    started_at_ms: i64,
    ended_at_ms: i64,
    require_captured_coverage: bool,
) -> Result<(), ApiError> {
    if started_at_ms > context.timeline_end_ms
        || ended_at_ms > context.timeline_end_ms
        || context.retention_deadline <= OffsetDateTime::now_utc()
    {
        return Err(invalid_request());
    }
    let coverage = sqlx::query_as::<_, (i64, i64, String)>(
        "SELECT (c.item->>'started_at_ms')::bigint,(c.item->>'ended_at_ms')::bigint,c.item->>'state' FROM session_manifests m CROSS JOIN LATERAL jsonb_array_elements(m.coverage) AS c(item) WHERE m.session_id=$1 AND c.item->>'source_id'=$2 AND (c.item->>'ended_at_ms')::bigint >= $3 AND (c.item->>'started_at_ms')::bigint <= $4 ORDER BY (c.item->>'started_at_ms')::bigint",
    )
    .bind(session_id)
    .bind(source_id)
    .bind(started_at_ms)
    .bind(ended_at_ms)
    .fetch_all(db)
    .await
    .map_err(|_| unavailable())?;
    if coverage.is_empty() {
        return Err(invalid_request());
    }
    if require_captured_coverage {
        let mut covered_until = started_at_ms;
        for (range_start, range_end, state) in coverage {
            if range_start > covered_until || state != "captured" {
                return Err(invalid_request());
            }
            covered_until = covered_until.max(range_end);
            if covered_until >= ended_at_ms {
                break;
            }
        }
        if covered_until < ended_at_ms {
            return Err(invalid_request());
        }
    }
    Ok(())
}

async fn ensure_writable_session(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    session_id: Uuid,
    context: &ReviewContext,
) -> Result<(), ApiError> {
    let row = sqlx::query_as::<_, (Uuid, String, String, OffsetDateTime)>(
        "SELECT collection_id,status,storage_status,retention_deadline FROM sessions WHERE id=$1 FOR UPDATE",
    )
    .bind(session_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(|_| unavailable())?
    .ok_or_else(not_found)?;
    if row.0 != context.collection_id || row.1 != "completed" || row.2 != "complete" {
        return Err(conflict());
    }
    if row.3 <= OffsetDateTime::now_utc() || row.3 != context.retention_deadline {
        return Err(forbidden());
    }
    Ok(())
}

async fn next_sequence(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    session_id: Uuid,
    transcript: bool,
) -> Result<i64, ApiError> {
    sqlx::query(
        "INSERT INTO session_analysis_counters(session_id) VALUES($1) ON CONFLICT DO NOTHING",
    )
    .bind(session_id)
    .execute(&mut **tx)
    .await
    .map_err(|_| unavailable())?;
    let sequence = if transcript {
        sqlx::query_scalar::<_, i64>(
            "UPDATE session_analysis_counters SET transcript_sequence=transcript_sequence+1 WHERE session_id=$1 RETURNING transcript_sequence",
        )
        .bind(session_id)
        .fetch_one(&mut **tx)
        .await
    } else {
        sqlx::query_scalar::<_, i64>(
            "UPDATE session_analysis_counters SET finding_sequence=finding_sequence+1 WHERE session_id=$1 RETURNING finding_sequence",
        )
        .bind(session_id)
        .fetch_one(&mut **tx)
        .await
    };
    sequence.map_err(|_| unavailable())
}

async fn write_outbox(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    session_id: Uuid,
    event_type: &str,
    result_id: Uuid,
    sequence: i64,
    source_id: &str,
    started_at_ms: i64,
    ended_at_ms: i64,
    status: &str,
) -> Result<(), ApiError> {
    let revision: i64 = sqlx::query_scalar(
        "UPDATE sessions SET revision=revision+1,updated_at=now() WHERE id=$1 RETURNING revision",
    )
    .bind(session_id)
    .fetch_one(&mut **tx)
    .await
    .map_err(|_| unavailable())?;
    sqlx::query("INSERT INTO outbox(aggregate_id,revision,event_type,payload) VALUES($1,$2,$3,jsonb_build_object('session_id',$1::text,'result_id',$4::text,'sequence',$5::bigint,'source_id',$6::text,'started_at_ms',$7::bigint,'ended_at_ms',$8::bigint,'status',$9::text))")
        .bind(session_id).bind(revision).bind(event_type).bind(result_id).bind(sequence)
        .bind(source_id).bind(started_at_ms).bind(ended_at_ms).bind(status)
        .execute(&mut **tx).await.map_err(|_| unavailable())?;
    Ok(())
}

async fn record_analysis_read(
    db: &PgPool,
    session_id: Uuid,
    actor: &str,
    action: &str,
    after: i64,
    count: usize,
) -> Result<(), ApiError> {
    super::record_audit(
        db,
        session_id,
        actor,
        action,
        serde_json::json!({"after_sequence": after, "count": count}),
    )
    .await
    .map_err(|_| unavailable())
}

fn validate_source_and_time(source_id: &str, started: i64, ended: i64) -> Result<(), ApiError> {
    if source_id.trim().is_empty() || source_id.len() > 128 || started < 0 || ended < started {
        return Err(invalid_request());
    }
    Ok(())
}

fn validate_provenance(value: &AnalysisProvenance) -> Result<(), ApiError> {
    let bounded = |text: &str| !text.trim().is_empty() && text.len() <= 128;
    if !bounded(&value.component_id)
        || !bounded(&value.component_version)
        || value.model_id.as_ref().is_some_and(|v| !bounded(v))
        || value.model_version.as_ref().is_some_and(|v| !bounded(v))
        || value
            .model_sha256
            .as_ref()
            .is_some_and(|v| !valid_sha256(v))
        || value
            .config_sha256
            .as_ref()
            .is_some_and(|v| !valid_sha256(v))
        || (value.model_id.is_some() != value.model_version.is_some())
        || (value.model_id.is_some() != value.model_sha256.is_some())
    {
        return Err(invalid_request());
    }
    Ok(())
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn status_text(value: &TranscriptStatus) -> &'static str {
    match value {
        TranscriptStatus::Complete => "complete",
        TranscriptStatus::Partial => "partial",
        TranscriptStatus::Unavailable => "unavailable",
        TranscriptStatus::Failed => "failed",
    }
}
fn finding_status_text(value: &FindingStatus) -> &'static str {
    match value {
        FindingStatus::Detected => "detected",
        FindingStatus::NotDetected => "not_detected",
        FindingStatus::Unavailable => "unavailable",
        FindingStatus::Failed => "failed",
    }
}
fn severity_text(value: &FindingSeverity) -> &'static str {
    match value {
        FindingSeverity::Info => "info",
        FindingSeverity::Low => "low",
        FindingSeverity::Medium => "medium",
        FindingSeverity::High => "high",
        FindingSeverity::Critical => "critical",
    }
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
        message: "Host entitlement does not grant this analysis operation",
    }
}
fn not_found() -> ApiError {
    ApiError {
        code: "not_found",
        message: "Session was not found",
    }
}
fn invalid_request() -> ApiError {
    ApiError {
        code: "invalid_request",
        message: "Analysis result is invalid or exceeds configured limits",
    }
}
fn conflict() -> ApiError {
    ApiError {
        code: "conflict",
        message: "Analysis result conflicts with session state or an earlier idempotency key",
    }
}
fn unavailable() -> ApiError {
    ApiError {
        code: "unavailable",
        message: "Analysis service unavailable",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_pages_and_provenance() {
        assert_eq!(
            page_bounds(&PageQuery {
                start_ms: None,
                end_ms: None,
                after_sequence: Some(10),
                limit: Some(500)
            })
            .unwrap(),
            (10, 500)
        );
        assert!(
            page_bounds(&PageQuery {
                start_ms: None,
                end_ms: None,
                after_sequence: Some(-1),
                limit: None
            })
            .is_err()
        );
        assert!(
            page_bounds(&PageQuery {
                start_ms: None,
                end_ms: None,
                after_sequence: None,
                limit: Some(501)
            })
            .is_err()
        );
        let valid = AnalysisProvenance {
            component_id: "speech.transcriber".into(),
            component_version: "1.2.0".into(),
            model_id: Some("model-a".into()),
            model_version: Some("3".into()),
            model_sha256: Some("a".repeat(64)),
            config_sha256: None,
        };
        assert!(validate_provenance(&valid).is_ok());
        let mut invalid = valid;
        invalid.model_sha256 = None;
        assert!(validate_provenance(&invalid).is_err());
    }

    #[test]
    fn unavailable_transcript_has_explicit_empty_text_contract() {
        assert_eq!(status_text(&TranscriptStatus::Unavailable), "unavailable");
        assert_eq!(
            finding_status_text(&FindingStatus::NotDetected),
            "not_detected"
        );
    }

    #[test]
    fn technical_events_project_only_allowlisted_safe_fields() {
        let ocr = project_technical_event(
            4,
            "analysis.ocr".into(),
            1234,
            serde_json::json!({
                "text": "secret exam response", "words": ["secret"], "wordCount": 3, "sourceId": "display-1"
            }),
        );
        assert_eq!(ocr.summary, "OCR analysis result");
        assert_eq!(ocr.source_id.as_deref(), Some("display-1"));
        assert_eq!(ocr.details, serde_json::json!({"word_count": 3}));
        assert!(!serde_json::to_string(&ocr).unwrap().contains("secret"));

        let process = project_technical_event(
            5,
            "analysis.process_risk".into(),
            1235,
            serde_json::json!({
                "matches": [{"ruleId":"browser","executableName":"exam-browser"}],
                "unmatched": ["private-path"], "reason": "untrusted raw reason"
            }),
        );
        assert_eq!(
            process.details,
            serde_json::json!({"matches":[{"rule_id":"browser","executable_name":"exam-browser"}]})
        );
        let encoded = serde_json::to_string(&process).unwrap();
        assert!(!encoded.contains("private-path"));
        assert!(!encoded.contains("untrusted raw reason"));
        assert!(REVIEW_EVENT_KINDS.contains(&"capture.coverage_gap"));
        assert!(!REVIEW_EVENT_KINDS.contains(&"evidence.segment_finalized"));
    }
}
