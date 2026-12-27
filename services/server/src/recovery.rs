//! Only materialize submitted, opted-in capacity gaps. Authorization for media
//! and result writes is checked again against the live lease and session.
use super::*;
use axum::extract::{Path, Query};
use proctoring_contracts::recovery::{Detector, Observation, RecoveryTask};

pub async fn stage(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    session: Uuid,
) -> Result<i32, ApiError> {
    let policy: sqlx::types::Json<proctoring_contracts::RecoveryPolicy> =
        sqlx::query_scalar("SELECT recovery_policy FROM sessions WHERE id=$1")
            .bind(session)
            .fetch_one(&mut **tx)
            .await
            .map_err(|_| unavailable())?;
    if policy.disabled() {
        return Ok(1);
    }
    // The manifest transaction already verified exact coverage and rejected
    // overlaps with source gaps. Unknown transitions close the preceding gap.
    sqlx::query("WITH transitions AS (
        SELECT (extract(epoch FROM occurred_at)*1000)::bigint AS t,
               payload->>'permittedThrough' AS level, sequence
        FROM session_events WHERE session_id=$1 AND event_type='analysis.capacity'
          AND payload->'version'='1'::jsonb
    ), spans AS (
        SELECT t,lead(t) OVER (ORDER BY t,sequence) AS until_ms,level FROM transitions
    ), windows AS (
        SELECT e.object_id,greatest(e.started_at_ms,t) AS lo,least(e.ended_at_ms,until_ms) AS hi,
            CASE WHEN e.source_id LIKE 'camera:%' THEN 'face_presence' ELSE 'screen_ocr' END AS detector
        FROM evidence_objects e JOIN spans ON t < e.ended_at_ms AND (until_ms IS NULL OR until_ms > e.started_at_ms)
        WHERE e.session_id=$1 AND e.state='verified' AND e.media_profile='fmp4-v1'
        AND e.content_type='video/mp4' AND e.ended_at_ms-e.started_at_ms <= 30000
        AND (($2 AND e.source_id LIKE 'camera:%' AND level IN ('paused','lightweight'))
          OR ($3 AND (e.source_id LIKE 'display:%' OR e.source_id LIKE 'display-node:%')
                  AND level IN ('paused','lightweight','camera')))
    )
    INSERT INTO analysis_recovery_windows(session_id,object_id,detector,start_ms,end_ms)
    SELECT $1,object_id,detector,ms,ms+least(hi-ms,10000) FROM windows
    CROSS JOIN LATERAL generate_series(lo,hi-1,10000) AS times(ms)
    ON CONFLICT (session_id,object_id,start_ms) DO NOTHING")
        .bind(session).bind(policy.face_presence).bind(policy.screen_ocr)
        .execute(&mut **tx).await.map_err(|_| unavailable())?;
    Ok(2)
}

async fn grant(
    state: &AppState,
    headers: &HeaderMap,
    session: Uuid,
) -> Result<WorkerTaskGrant, ApiError> {
    let token = headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|v| is_worker_task_credential(v))
        .ok_or_else(unauthorized)?;
    worker_task_grant(&state.db, &state.credential_key, token)
        .await?
        .filter(|g| g.session_id == session)
        .ok_or_else(forbidden)
}

pub async fn audio(
    State(state): State<AppState>,
    Path(session): Path<Uuid>,
    headers: HeaderMap,
    Query(query): Query<PlaybackQuery>,
) -> Result<Json<PlaybackPage>, ApiError> {
    let g = grant(&state, &headers, session).await?;
    media_page(
        &state,
        session,
        query,
        &g.subject,
        g.expires_at,
        g.retention_deadline,
        MediaScope::Audio,
    )
    .await
    .map(|(page, _)| Json(page))
}

pub async fn next(
    State(state): State<AppState>,
    Path(session): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<Option<RecoveryTask>>, ApiError> {
    let g = grant(&state, &headers, session).await?;
    let row = sqlx::query_as::<_, (i64, Uuid, String, i64, i64)>(
        "SELECT w.id,w.object_id,w.detector,w.start_ms,w.end_ms FROM analysis_recovery_windows w
        JOIN evidence_objects e USING(session_id,object_id)
        JOIN analysis_jobs j ON j.session_id=w.session_id JOIN sessions s ON s.id=w.session_id
        WHERE w.session_id=$1 AND j.id=$2 AND j.profile_version=2 AND w.result IS NULL
        AND j.worker_id=$3 AND j.attempt_count=$4 AND j.state='leased' AND j.lease_expires_at>now()
        AND s.status='completed' AND s.retention_deadline>now() AND s.recovery_policy->w.detector='true'::jsonb
        AND e.media_validation_status='valid' AND e.state='verified' ORDER BY w.id LIMIT 1",
    )
    .bind(session)
    .bind(g.job_id).bind(g.worker_id).bind(g.attempt)
    .fetch_optional(&state.db)
    .await
    .map_err(|_| unavailable())?;
    let Some((id, object, kind, start_ms, end_ms)) = row else {
        return Ok(Json(None));
    };
    let detector = detector(&kind)?;
    let query = PlaybackQuery {
        after_object_id: None,
        limit: Some(1),
    };
    let (mut page, _) = media_page(
        &state,
        session,
        query,
        &g.subject,
        g.expires_at,
        g.retention_deadline,
        MediaScope::Recovery(object),
    )
    .await?;
    let media = page.items.pop().ok_or_else(conflict)?;
    Ok(Json(Some(RecoveryTask {
        version: 1,
        id,
        detector,
        start_ms,
        end_ms,
        media,
    })))
}

fn detector(kind: &str) -> Result<Detector, ApiError> {
    match kind {
        "screen_ocr" => Ok(Detector::ScreenOcr),
        "face_presence" => Ok(Detector::FacePresence),
        _ => Err(invalid_request()),
    }
}

pub async fn write(
    State(state): State<AppState>,
    Path((session, id)): Path<(Uuid, i64)>,
    headers: HeaderMap,
    body: Result<Json<Observation>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<bool>, ApiError> {
    let g = grant(&state, &headers, session).await?;
    let Json(body) = body.map_err(|_| invalid_request())?;
    save(
        &state.db,
        session,
        g.job_id,
        (g.worker_id, g.attempt),
        id,
        &body,
    )
    .await?;
    Ok(Json(true))
}

async fn save(
    db: &PgPool,
    session: Uuid,
    job: Uuid,
    lease: (Uuid, i32),
    id: i64,
    body: &Observation,
) -> Result<(), ApiError> {
    let mut tx = db.begin().await.map_err(|_| unavailable())?;
    let (kind,start,end,prior)=sqlx::query_as::<_,(String,i64,i64,Option<serde_json::Value>)>(
        "SELECT w.detector,w.start_ms,w.end_ms,w.result FROM analysis_recovery_windows w
        JOIN evidence_objects e USING(session_id,object_id)
        JOIN sessions s ON s.id=w.session_id JOIN analysis_jobs j ON j.session_id=s.id
        WHERE w.session_id=$1 AND w.id=$2 AND j.id=$3 AND j.profile_version=2
        AND j.worker_id=$4 AND j.attempt_count=$5 AND j.state='leased' AND j.lease_expires_at>now() AND s.status='completed'
        AND s.retention_deadline>now() AND s.recovery_policy->w.detector='true'::jsonb
        AND e.media_validation_status='valid' AND e.state='verified' FOR UPDATE OF w FOR SHARE OF s,j")
        .bind(session).bind(id).bind(job).bind(lease.0).bind(lease.1).fetch_optional(&mut *tx).await.map_err(|_|unavailable())?.ok_or_else(forbidden)?;
    if !body.valid_for(detector(&kind)?, start, end) {
        return Err(invalid_request());
    }
    let value = serde_json::to_value(body).map_err(|_| invalid_request())?;
    if let Some(previous) = prior {
        if value != previous {
            return Err(conflict());
        }
    } else {
        sqlx::query("UPDATE analysis_recovery_windows SET result=$1 WHERE id=$2")
            .bind(value)
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(|_| unavailable())?;
    }
    tx.commit().await.map_err(|_| unavailable())
}

#[derive(Deserialize)]
pub struct Window {
    start_ms: i64,
    end_ms: i64,
    after_id: Option<i64>,
}

pub async fn timeline(
    State(state): State<AppState>,
    Path(session): Path<Uuid>,
    headers: HeaderMap,
    Query(window): Query<Window>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let (actor, _, _, _, _) =
        authorized_review_session(&state, session, &headers, "review:annotation:read").await?;
    if window.after_id.is_some_and(|id| id < 0)
        || window.start_ms < 0
        || window.end_ms <= window.start_ms
        || window.end_ms - window.start_ms > 3_600_000
    {
        return Err(invalid_request());
    }
    let mut items = sqlx::query_scalar::<_, serde_json::Value>(
        "SELECT jsonb_build_object('id',w.id,'origin','server','version',1,'source_id',e.source_id,
        'start_ms',w.start_ms,'end_ms',w.end_ms,'detector',w.detector,'result',w.result,
        'media_validation_status',e.media_validation_status)
        FROM analysis_recovery_windows w JOIN evidence_objects e USING(session_id,object_id)
        WHERE w.session_id=$1 AND w.start_ms>=$2-10000 AND w.start_ms<$3 AND w.end_ms>$2 AND w.id>$4
        ORDER BY w.id LIMIT 501",
    )
    .bind(session)
    .bind(window.start_ms)
    .bind(window.end_ms)
    .bind(window.after_id.unwrap_or(0))
    .fetch_all(&state.db)
    .await
    .map_err(|_| unavailable())?;
    let next = if items.len() > 500 {
        items.pop();
        items.last().and_then(|v| v["id"].as_i64())
    } else {
        None
    };
    record_audit(
        &state.db,
        session,
        &actor,
        "review.recovery_read",
        serde_json::json!({"start_ms":window.start_ms,"end_ms":window.end_ms}),
    )
    .await?;
    Ok(Json(serde_json::json!({"items":items,"next_id":next})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn scoped_windows_and_result_replay() {
        let Ok(url) = std::env::var("DATABASE_URL") else {
            return;
        };
        let db = PgPool::connect(&url).await.unwrap();
        sqlx::migrate!().run(&db).await.unwrap();
        let session = Uuid::new_v4();
        let collection = Uuid::new_v4();
        let job = Uuid::new_v4();
        let worker = Uuid::new_v4();
        let mut tx = db.begin().await.unwrap();
        sqlx::query("INSERT INTO sessions(id,subject,entitlement_id,collection_id,status,scopes,
        capture_policy_version,recording_deadline,upload_deadline,retention_deadline,credential_hash,storage_status,media_validation_status)
        VALUES($1,'recovery',$1::uuid::text,$2,'completed',ARRAY['record'],1,now()+interval '1 hour',
        now()+interval '2 hours',now()+interval '3 hours','fixture','complete','complete')")
            .bind(session).bind(collection).execute(&mut *tx).await.unwrap();
        for (seq, (ms, level)) in [(1000, "paused"), (3000, "camera"), (14500, "screen")]
            .into_iter()
            .enumerate()
        {
            sqlx::query("INSERT INTO session_events(session_id,sequence,event_id,event_type,occurred_at,payload)
            VALUES ($1,$2,$3,'analysis.capacity',to_timestamp($4),$5)")
            .bind(session).bind(seq as i64+1).bind(Uuid::new_v4()).bind(ms as f64/1000.)
            .bind(json!({"version":1,"permittedThrough":level})).execute(&mut *tx).await.unwrap();
        }
        for source in ["display:1", "camera:2", "other:3"] {
            let object = Uuid::new_v4();
            sqlx::query("INSERT INTO evidence_objects(session_id,object_id,source_id,segment_index,started_at_ms,
            ended_at_ms,size_bytes,content_type,sha256,content_md5,object_key,state,stored_size_bytes,verified_at,
            media_validation_status,media_profile) VALUES($1,$2,$3,0,1500,20000,100,'video/mp4',repeat('a',64),
            'fixture',$2::uuid::text,'verified',100,now(),'valid','fmp4-v1')")
            .bind(session).bind(object).bind(source).execute(&mut *tx).await.unwrap();
        }
        assert_eq!(stage(&mut tx, session).await.unwrap(), 1);
        let count = "SELECT count(*) FROM analysis_recovery_windows WHERE session_id=$1";
        assert_eq!(
            sqlx::query_scalar::<_, i64>(count)
                .bind(session)
                .fetch_one(&mut *tx)
                .await
                .unwrap(),
            0
        );
        sqlx::query("UPDATE sessions SET recovery_policy=$2 WHERE id=$1")
            .bind(session)
            .bind(json!({"face_presence":true}))
            .execute(&mut *tx)
            .await
            .unwrap();
        assert_eq!(stage(&mut tx, session).await.unwrap(), 2);
        assert_eq!(
            sqlx::query_scalar::<_, i64>(count)
                .bind(session)
                .fetch_one(&mut *tx)
                .await
                .unwrap(),
            1
        );
        sqlx::query("UPDATE sessions SET recovery_policy=$2 WHERE id=$1")
            .bind(session)
            .bind(json!({"face_presence":true,"screen_ocr":true}))
            .execute(&mut *tx)
            .await
            .unwrap();
        stage(&mut tx, session).await.unwrap();
        stage(&mut tx, session).await.unwrap();
        let rows=sqlx::query_as::<_,(String,i64,i64,i64)>("SELECT detector,start_ms,end_ms,id FROM analysis_recovery_windows WHERE session_id=$1 ORDER BY detector,start_ms")
        .bind(session).fetch_all(&mut *tx).await.unwrap();
        assert_eq!(
            rows.iter()
                .map(|r| (r.0.as_str(), r.1, r.2))
                .collect::<Vec<_>>(),
            vec![
                ("face_presence", 1500, 3000),
                ("screen_ocr", 1500, 3000),
                ("screen_ocr", 3000, 13000),
                ("screen_ocr", 13000, 14500)
            ]
        );
        sqlx::query("INSERT INTO analysis_jobs(id,session_id,collection_id,profile_version,state,worker_id,lease_expires_at)
        VALUES($1,$2,$3,2,'leased',$4,now()+interval '2 minutes')").bind(job).bind(session).bind(collection).bind(worker).execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        let id = rows[1].3;
        let observation = Observation::Ocr {
            at_ms: 1999,
            word_count: 1,
            rule_ids: vec![8],
            partial: false,
            model_sha256: "a".repeat(64),
        };
        assert!(
            save(&db, session, job, (worker, 0), rows[0].3, &observation)
                .await
                .is_err()
        );
        assert!(
            save(&db, session, job, (worker, 0), rows[2].3, &observation)
                .await
                .is_err()
        );
        assert!(
            save(&db, session, Uuid::new_v4(), (worker, 0), id, &observation)
                .await
                .is_err()
        );
        assert!(
            save(&db, Uuid::new_v4(), job, (worker, 0), id, &observation)
                .await
                .is_err()
        );
        assert!(
            save(&db, session, job, (worker, 1), id, &observation)
                .await
                .is_err()
        );
        assert!(
            save(&db, session, job, (Uuid::new_v4(), 0), id, &observation)
                .await
                .is_err()
        );
        save(&db, session, job, (worker, 0), id, &observation)
            .await
            .unwrap();
        save(&db, session, job, (worker, 0), id, &observation)
            .await
            .unwrap();
        let mut raw = serde_json::to_value(&observation).unwrap();
        raw["text"] = json!("never persist");
        assert!(serde_json::from_value::<Observation>(raw).is_err());
        let unavailable = Observation::Unavailable {
            reason: proctoring_contracts::recovery::UnavailableReason::Model,
        };
        assert!(
            save(&db, session, job, (worker, 0), id, &unavailable)
                .await
                .is_err()
        );
        for query in [
            "UPDATE evidence_objects SET media_validation_status='invalid' WHERE session_id=$1",
            "UPDATE analysis_jobs SET lease_expires_at=now()-interval '1 min' WHERE session_id=$1",
            "UPDATE sessions SET status='revoked' WHERE id=$1",
            "UPDATE sessions SET retention_deadline=now()-interval '1 min' WHERE id=$1",
        ] {
            sqlx::query(query).bind(session).execute(&db).await.unwrap();
            assert!(
                save(&db, session, job, (worker, 0), id, &observation)
                    .await
                    .is_err()
            );
            sqlx::query("UPDATE sessions SET status='completed',retention_deadline=now()+interval '3 hours' WHERE id=$1").bind(session).execute(&db).await.unwrap();
            sqlx::query("UPDATE analysis_jobs SET lease_expires_at=now()+interval '1 min' WHERE session_id=$1").bind(session).execute(&db).await.unwrap();
            sqlx::query(
                "UPDATE evidence_objects SET media_validation_status='valid' WHERE session_id=$1",
            )
            .bind(session)
            .execute(&db)
            .await
            .unwrap();
        }
        for query in [
            "DELETE FROM analysis_jobs WHERE session_id=$1",
            "DELETE FROM evidence_objects WHERE session_id=$1",
            "DELETE FROM session_events WHERE session_id=$1",
            "DELETE FROM sessions WHERE id=$1",
        ] {
            sqlx::query(query).bind(session).execute(&db).await.unwrap();
        }
    }
}
