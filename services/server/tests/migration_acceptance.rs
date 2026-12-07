use sqlx::{PgPool, postgres::PgPoolOptions};
use uuid::Uuid;

async fn has_index(pool: &PgPool, name: &str, expected: &str) -> bool {
    let definition: Option<String> = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes WHERE schemaname = current_schema() AND indexname = $1",
    )
    .bind(name)
    .fetch_optional(pool)
    .await
    .expect("query index definition");

    definition.is_some_and(|definition| definition.contains(expected))
}

#[tokio::test]
async fn migrations_apply_and_preserve_operational_invariants() {
    let Ok(database_url) = std::env::var("DATABASE_URL") else {
        eprintln!("DATABASE_URL is unset; skipping PostgreSQL migration acceptance test");
        return;
    };

    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&database_url)
        .await
        .expect("connect disposable PostgreSQL database");

    // This is the same embedded SQLx migrator macro and migration directory used by main.rs.
    let migrator = sqlx::migrate!("./migrations");
    migrator
        .run(&pool)
        .await
        .expect("apply all server migrations");
    // A normal deploy may retry startup after interruption; re-running must be a no-op.
    migrator
        .run(&pool)
        .await
        .expect("re-apply already recorded migrations");

    let (applied, failed): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE success), count(*) FILTER (WHERE NOT success) FROM _sqlx_migrations",
    )
    .fetch_one(&pool)
    .await
    .expect("read migration history");
    assert_eq!(
        applied,
        migrator.iter().count() as i64,
        "all embedded migrations applied"
    );
    assert_eq!(failed, 0, "no failed migration recorded");

    assert!(
        has_index(
            &pool,
            "sessions_subject_admission_key",
            "UNIQUE INDEX sessions_subject_admission_key ON public.sessions USING btree (subject, admission_idempotency_key)",
        )
        .await,
        "admission retries must be unique per authenticated subject and idempotency key"
    );
    assert!(
        has_index(&pool, "session_events_pkey", "(session_id, sequence)",).await,
        "session events must have a per-session sequence key"
    );
    assert!(
        has_index(
            &pool,
            "outbox_collection_cursor_unique",
            "UNIQUE INDEX outbox_collection_cursor_unique ON public.outbox USING btree (collection_id, cursor)",
        )
        .await,
        "host change cursors must be unique within each collection"
    );
    assert!(
        has_index(
            &pool,
            "audit_events_session_cursor_unique",
            "UNIQUE INDEX audit_events_session_cursor_unique ON public.audit_events USING btree (session_id, cursor)",
        )
        .await,
        "audit cursors must be unique within each session"
    );
    assert!(
        has_index(
            &pool,
            "live_view_leases_unremoved_expiry",
            "USING btree (expires_at, lease_id) INCLUDE (session_id, role, revoked_at, participant_identity) WHERE (removed_at IS NULL)",
        )
        .await,
        "live-view reconciliation and metric scans must exclude retained removed-lease history"
    );
    assert!(
        has_index(
            &pool,
            "live_view_leases_removal_retry",
            "(removal_retry_at NULLS FIRST, expires_at, lease_id)",
        )
        .await,
        "live-view removal retries must use the due-first partial queue index"
    );
    assert!(
        has_index(
            &pool,
            "evidence_upload_pending_age",
            "USING btree (created_at) WHERE (state = 'uploading'",
        )
        .await,
        "oldest pending upload metric must use the uploading-only queue index"
    );
    assert!(
        has_index(
            &pool,
            "analysis_jobs_session_id_profile_version_key",
            "UNIQUE INDEX analysis_jobs_session_id_profile_version_key ON public.analysis_jobs USING btree (session_id, profile_version)",
        )
        .await,
        "only one durable job per session and analysis profile may exist"
    );
    let removal_columns: Vec<String> = sqlx::query_scalar(
        "SELECT column_name FROM information_schema.columns WHERE table_schema=current_schema() AND table_name='live_view_leases' AND column_name IN ('removal_attempts','removal_retry_at','removal_claimed_until') ORDER BY column_name",
    )
    .fetch_all(&pool)
    .await
    .expect("read live-view removal retry columns");
    assert_eq!(
        removal_columns,
        vec![
            "removal_attempts".to_owned(),
            "removal_claimed_until".to_owned(),
            "removal_retry_at".to_owned(),
        ],
        "live-view retry state must be durable in PostgreSQL"
    );

    let live_media_policy_column: Option<String> = sqlx::query_scalar(
        "SELECT column_name FROM information_schema.columns WHERE table_schema=current_schema() AND table_name='sessions' AND column_name='live_media_policy'",
    )
    .fetch_optional(&pool)
    .await
    .expect("read admitted live-media policy column");
    assert_eq!(
        live_media_policy_column.as_deref(),
        Some("live_media_policy")
    );
    let consent_table: bool = sqlx::query_scalar(
        "SELECT to_regclass(format('%I.live_media_consents', current_schema())) IS NOT NULL",
    )
    .fetch_one(&pool)
    .await
    .expect("read live-media consent table");
    assert!(
        consent_table,
        "live-media consent must be persisted per session"
    );
    let annotation_interval_column: Option<String> = sqlx::query_scalar(
        "SELECT column_name FROM information_schema.columns WHERE table_schema=current_schema() AND table_name='review_annotations' AND column_name='ended_at_ms'",
    )
    .fetch_optional(&pool)
    .await
    .expect("read review annotation interval column");
    assert_eq!(annotation_interval_column.as_deref(), Some("ended_at_ms"));

    let multipart_key_not_null: bool = sqlx::query_scalar(
        "SELECT is_nullable='NO' FROM information_schema.columns WHERE table_schema=current_schema() AND table_name='evidence_multipart_uploads' AND column_name='object_key'",
    )
    .fetch_one(&pool)
    .await
    .expect("read multipart attempt object key column");
    assert!(multipart_key_not_null);
    let attempt_key_ledger: bool = sqlx::query_scalar(
        "SELECT to_regclass(format('%I.evidence_multipart_attempt_keys', current_schema())) IS NOT NULL",
    )
    .fetch_one(&pool)
    .await
    .expect("read multipart key ledger table");
    assert!(attempt_key_ledger);
    let multipart_state_constraint: String = sqlx::query_scalar(
        "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid='evidence_multipart_uploads'::regclass AND conname='evidence_multipart_uploads_state_check'",
    )
    .fetch_one(&pool)
    .await
    .expect("read multipart operation state constraint");
    assert!(multipart_state_constraint.contains("checking"));
    assert!(multipart_state_constraint.contains("completing"));

    let relay_rate_directions: Vec<String> =
        sqlx::query_scalar("SELECT direction FROM upload_relay_rate_limits ORDER BY direction")
            .fetch_all(&pool)
            .await
            .expect("read global relay rate limit rows");
    assert_eq!(relay_rate_directions, vec!["egress", "ingress"]);

    let lease_constraints: Vec<String> = sqlx::query_scalar(
        "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 'live_view_leases'::regclass ORDER BY conname",
    )
    .fetch_all(&pool)
    .await
    .expect("read live-view lease constraints");
    assert!(
        lease_constraints
            .iter()
            .any(|constraint| constraint.contains("PRIMARY KEY (lease_id)")),
        "live-view lease IDs must be unique"
    );
    assert!(
        lease_constraints.iter().any(|constraint| constraint
            .contains("role = ANY (ARRAY['viewer'::text, 'publisher'::text])")),
        "live-view leases must constrain roles to viewer or publisher"
    );
    assert!(
        lease_constraints
            .iter()
            .any(|constraint| constraint.contains("expires_at > issued_at")),
        "live-view leases must expire after issuance"
    );

    // Exercise real constraints and the outbox cursor trigger. All fixture rows are
    // transaction-local and rolled back so this can run in a shared CI database.
    let mut tx = pool
        .begin()
        .await
        .expect("begin isolated fixture transaction");
    let session_id = Uuid::new_v4();
    let collection_id = Uuid::new_v4();
    let admission_key = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO sessions(id,subject,entitlement_id,collection_id,status,scopes,capture_policy_version,recording_deadline,upload_deadline,retention_deadline,credential_hash,admission_idempotency_key) VALUES($1,'migration-test-subject','migration-test-entitlement',$2,'admitted',ARRAY['record'],1,now()+interval '1 hour',now()+interval '2 hours',now()+interval '3 hours','test-credential-hash',$3)",
    )
    .bind(session_id)
    .bind(collection_id)
    .bind(admission_key)
    .execute(&mut *tx)
    .await
    .expect("insert representative session");

    sqlx::query("UPDATE sessions SET status='completed',storage_status='complete',media_validation_status='failed' WHERE id=$1")
        .bind(session_id).execute(&mut *tx).await.expect("complete representative media validation");
    let analysis_job_id = Uuid::new_v4();
    for _ in 0..2 {
        sqlx::query("INSERT INTO analysis_jobs(id,session_id,collection_id,profile_version) VALUES($1,$2,$3,1) ON CONFLICT(session_id,profile_version) DO NOTHING")
            .bind(Uuid::new_v4()).bind(session_id).bind(collection_id).execute(&mut *tx).await.expect("enqueue analysis idempotently");
    }
    let analysis_jobs_for_session: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM analysis_jobs WHERE session_id=$1 AND profile_version=1",
    )
    .bind(session_id)
    .fetch_one(&mut *tx)
    .await
    .expect("count analysis jobs");
    assert_eq!(
        analysis_jobs_for_session, 1,
        "repeated completion must not create duplicate work"
    );
    sqlx::query("UPDATE analysis_jobs SET id=$2 WHERE session_id=$1")
        .bind(session_id)
        .bind(analysis_job_id)
        .execute(&mut *tx)
        .await
        .expect("retain deterministic fixture job ID");
    let terminal_validation_jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM analysis_jobs j JOIN sessions s ON s.id=j.session_id WHERE j.id=$1 AND s.status='completed' AND s.storage_status='complete' AND s.media_validation_status IN ('complete','failed') AND s.retention_deadline>now()")
        .bind(analysis_job_id).fetch_one(&mut *tx).await.expect("select jobs after terminal media validation");
    assert_eq!(
        terminal_validation_jobs, 1,
        "terminal failed media validation must not strand the analysis job"
    );

    let default_live_media_policy: serde_json::Value =
        sqlx::query_scalar("SELECT live_media_policy FROM sessions WHERE id=$1")
            .bind(session_id)
            .fetch_one(&mut *tx)
            .await
            .expect("read compatibility live-media policy");
    assert_eq!(
        default_live_media_policy,
        serde_json::to_value(proctoring_contracts::LiveMediaPolicy::default())
            .expect("serialize default live-media policy"),
        "session inserts without an explicit live-media policy must use the voluntary default"
    );

    let pending_upload_id = Uuid::new_v4();
    let pending_validation_id = Uuid::new_v4();
    sqlx::query("INSERT INTO evidence_objects(session_id,object_id,source_id,segment_index,started_at_ms,ended_at_ms,size_bytes,content_type,sha256,content_md5,object_key) VALUES($1,$2,'display:1',0,1,2,1,'video/mp4',repeat('0',64),'d41d8cd98f00b204e9800998ecf8427e','migration/object/pending-upload')")
        .bind(session_id)
        .bind(pending_upload_id)
        .execute(&mut *tx)
        .await
        .expect("insert pending evidence upload metric fixture");
    let multipart_id = format!("migration-upload-{}", Uuid::new_v4());
    sqlx::query("INSERT INTO evidence_multipart_uploads(session_id,object_id,upload_id,state,part_size_bytes,object_key) VALUES($1,$2,$3,'active',5242880,'migration/object/pending-upload')")
        .bind(session_id).bind(pending_upload_id).bind(&multipart_id)
        .execute(&mut *tx).await.expect("insert multipart key fixture");
    sqlx::query("INSERT INTO evidence_multipart_attempt_keys(session_id,object_id,object_key) VALUES($1,$2,'migration/object/pending-upload')")
        .bind(session_id).bind(pending_upload_id).execute(&mut *tx).await
        .expect("retain multipart attempt key for purge");
    let multipart_key_is_ledgered: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM evidence_multipart_attempt_keys WHERE session_id=$1 AND object_id=$2 AND object_key='migration/object/pending-upload')",
    )
    .bind(session_id)
    .bind(pending_upload_id)
    .fetch_one(&mut *tx)
    .await
    .expect("read multipart attempt key fixture");
    assert!(multipart_key_is_ledgered);
    sqlx::query("INSERT INTO evidence_objects(session_id,object_id,source_id,segment_index,started_at_ms,ended_at_ms,size_bytes,content_type,sha256,content_md5,object_key,state,storage_etag,stored_size_bytes,verified_at) VALUES($1,$2,'display:2',0,1,2,1,'video/mp4',repeat('0',64),'d41d8cd98f00b204e9800998ecf8427e','migration/object/pending-validation','verified','etag',1,now())")
        .bind(session_id)
        .bind(pending_validation_id)
        .execute(&mut *tx)
        .await
        .expect("insert pending media-validation metric fixture");
    // Older clients omit the field and remain on the legacy MP4 path.
    let legacy_profile: Option<String> = sqlx::query_scalar(
        "SELECT media_profile FROM evidence_objects WHERE session_id=$1 AND object_id=$2",
    )
    .bind(session_id)
    .bind(pending_upload_id)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert!(legacy_profile.is_none());
    sqlx::query(
        "UPDATE evidence_objects SET media_profile='fmp4-v1' WHERE session_id=$1 AND object_id=$2",
    )
    .bind(session_id)
    .bind(pending_validation_id)
    .execute(&mut *tx)
    .await
    .expect("store a known recording profile on existing MP4 content types");
    sqlx::query("SAVEPOINT invalid_evidence_profile")
        .execute(&mut *tx)
        .await
        .unwrap();
    let invalid_profile = sqlx::query("UPDATE evidence_objects SET media_profile='fmp4-v1',size_bytes=67108865 WHERE session_id=$1 AND object_id=$2")
        .bind(session_id).bind(pending_upload_id).execute(&mut *tx).await
        .expect_err("fMP4 must obey its independent size bound");
    assert_eq!(
        invalid_profile
            .as_database_error()
            .unwrap()
            .code()
            .as_deref(),
        Some("23514")
    );
    sqlx::query("ROLLBACK TO SAVEPOINT invalid_evidence_profile")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("SAVEPOINT invalid_fmp4_duration")
        .execute(&mut *tx)
        .await
        .unwrap();
    let invalid_duration = sqlx::query("UPDATE evidence_objects SET ended_at_ms=started_at_ms+30001,media_profile='fmp4-v1' WHERE session_id=$1 AND object_id=$2")
        .bind(session_id).bind(pending_upload_id).execute(&mut *tx).await
        .expect_err("fMP4 objects must not exceed the 30-second capture window");
    assert_eq!(
        invalid_duration
            .as_database_error()
            .unwrap()
            .code()
            .as_deref(),
        Some("23514")
    );
    sqlx::query("ROLLBACK TO SAVEPOINT invalid_fmp4_duration")
        .execute(&mut *tx)
        .await
        .unwrap();

    let (upload_age, validation_age): (Option<f64>, Option<f64>) = sqlx::query_as(
        "SELECT (SELECT EXTRACT(EPOCH FROM (now()-created_at))::float8 FROM evidence_objects WHERE state='uploading' ORDER BY created_at LIMIT 1), (SELECT EXTRACT(EPOCH FROM (now()-verified_at))::float8 FROM evidence_objects WHERE state='verified' AND media_validation_status='pending' ORDER BY verified_at LIMIT 1)",
    )
    .fetch_one(&mut *tx)
    .await
    .expect("sample evidence upload and media-validation queue ages");
    assert!(upload_age.is_some_and(|age| age >= 0.0));
    assert!(validation_age.is_some_and(|age| age >= 0.0));

    sqlx::query("INSERT INTO review_annotations(session_id,annotation_id,sequence,actor_subject,at_ms,ended_at_ms,text) VALUES($1,$2,1,'reviewer',1000,1500,'highlighted interval')")
        .bind(session_id)
        .bind(Uuid::new_v4())
        .execute(&mut *tx)
        .await
        .expect("persist ordered review interval");
    sqlx::query("SAVEPOINT invalid_review_interval")
        .execute(&mut *tx)
        .await
        .expect("create invalid interval savepoint");
    let invalid_review_interval = sqlx::query("INSERT INTO review_annotations(session_id,annotation_id,sequence,actor_subject,at_ms,ended_at_ms,text) VALUES($1,$2,2,'reviewer',1500,1499,'invalid interval')")
        .bind(session_id)
        .bind(Uuid::new_v4())
        .execute(&mut *tx)
        .await
        .expect_err("reversed review interval must be rejected");
    assert!(
        invalid_review_interval
            .as_database_error()
            .and_then(|error| error.code())
            .is_some_and(|code| code == "23514"),
        "invalid review interval must fail its check constraint"
    );
    sqlx::query("ROLLBACK TO SAVEPOINT invalid_review_interval")
        .execute(&mut *tx)
        .await
        .expect("recover transaction after invalid review interval");

    sqlx::query("INSERT INTO live_media_consents(session_id,source,policy_version,accepted_at) VALUES($1,'microphone',1,now())")
        .bind(session_id)
        .execute(&mut *tx)
        .await
        .expect("persist session-bound live-media consent");
    sqlx::query("SAVEPOINT invalid_live_media_source")
        .execute(&mut *tx)
        .await
        .expect("create invalid live-media source savepoint");
    let invalid_live_media_source = sqlx::query("INSERT INTO live_media_consents(session_id,source,policy_version,accepted_at) VALUES($1,'desktop',1,now())")
        .bind(session_id)
        .execute(&mut *tx)
        .await
        .expect_err("unknown live-media sources must be rejected");
    assert!(
        invalid_live_media_source
            .as_database_error()
            .and_then(|error| error.code())
            .is_some_and(|code| code == "23514"),
        "invalid live-media source must fail its check constraint"
    );
    sqlx::query("ROLLBACK TO SAVEPOINT invalid_live_media_source")
        .execute(&mut *tx)
        .await
        .expect("recover transaction after invalid live-media source");

    sqlx::query("SAVEPOINT duplicate_admission")
        .execute(&mut *tx)
        .await
        .expect("create duplicate-admission savepoint");
    let duplicate_admission = sqlx::query(
        "INSERT INTO sessions(id,subject,entitlement_id,collection_id,status,scopes,capture_policy_version,recording_deadline,upload_deadline,retention_deadline,credential_hash,admission_idempotency_key) VALUES($1,'migration-test-subject','migration-test-entitlement',$2,'admitted',ARRAY['record'],1,now()+interval '1 hour',now()+interval '2 hours',now()+interval '3 hours','test-credential-hash',$3)",
    )
    .bind(Uuid::new_v4())
    .bind(collection_id)
    .bind(admission_key)
    .execute(&mut *tx)
    .await
    .expect_err("duplicate subject and admission key must be rejected");
    assert!(
        duplicate_admission
            .as_database_error()
            .and_then(|error| error.code())
            .is_some_and(|code| code == "23505"),
        "duplicate admission must fail with a unique-constraint violation"
    );
    sqlx::query("ROLLBACK TO SAVEPOINT duplicate_admission")
        .execute(&mut *tx)
        .await
        .expect("recover transaction after expected uniqueness violation");

    for sequence in 1_i64..=2 {
        sqlx::query(
            "INSERT INTO session_events(session_id,sequence,event_id,event_type,occurred_at,payload) VALUES($1,$2,$3,'migration.test',now(),$4)",
        )
        .bind(session_id)
        .bind(sequence)
        .bind(Uuid::new_v4())
        .bind(serde_json::json!({ "sequence": sequence }))
        .execute(&mut *tx)
        .await
        .expect("append sequenced event");
        sqlx::query(
            "INSERT INTO outbox(aggregate_id,revision,event_type,payload) VALUES($1,$2,'migration.test',$3)",
        )
        .bind(session_id)
        .bind(sequence)
        .bind(serde_json::json!({ "revision": sequence }))
        .execute(&mut *tx)
        .await
        .expect("append outbox event and assign collection cursor");
    }
    let event_sequences: Vec<i64> = sqlx::query_scalar(
        "SELECT sequence FROM session_events WHERE session_id=$1 ORDER BY sequence",
    )
    .bind(session_id)
    .fetch_all(&mut *tx)
    .await
    .expect("read session event sequence");
    assert_eq!(event_sequences, [1, 2]);

    let outbox_rows: Vec<(i64, Uuid)> = sqlx::query_as(
        "SELECT cursor,collection_id FROM outbox WHERE aggregate_id=$1 ORDER BY cursor",
    )
    .bind(session_id)
    .fetch_all(&mut *tx)
    .await
    .expect("read assigned outbox cursors");
    assert_eq!(outbox_rows, [(1, collection_id), (2, collection_id)]);

    let audit_cursors: Vec<i64> =
        sqlx::query_scalar("SELECT cursor FROM audit_events WHERE session_id=$1 ORDER BY cursor")
            .bind(session_id)
            .fetch_all(&mut *tx)
            .await
            .expect("read transactionally assigned audit cursors");
    assert_eq!(audit_cursors, [1, 2]);

    sqlx::query("SAVEPOINT invalid_lease_role")
        .execute(&mut *tx)
        .await
        .expect("create invalid-role savepoint");
    let invalid_role = sqlx::query(
        "INSERT INTO live_view_leases(lease_id,session_id,role,participant_identity,issued_at,expires_at) VALUES($1,$2,'observer','migration-test',now(),now()+interval '1 minute')",
    )
    .bind(Uuid::new_v4())
    .bind(session_id)
    .execute(&mut *tx)
    .await
    .expect_err("unsupported live-view lease role must be rejected");
    assert!(
        invalid_role
            .as_database_error()
            .and_then(|error| error.code())
            .is_some_and(|code| code == "23514"),
        "invalid lease role must fail with a check-constraint violation"
    );
    sqlx::query("ROLLBACK TO SAVEPOINT invalid_lease_role")
        .execute(&mut *tx)
        .await
        .expect("recover transaction after expected role violation");

    sqlx::query("SAVEPOINT invalid_lease_expiry")
        .execute(&mut *tx)
        .await
        .expect("create invalid-expiry savepoint");
    let invalid_expiry = sqlx::query(
        "INSERT INTO live_view_leases(lease_id,session_id,role,participant_identity,issued_at,expires_at) VALUES($1,$2,'viewer','migration-test',now(),now())",
    )
    .bind(Uuid::new_v4())
    .bind(session_id)
    .execute(&mut *tx)
    .await
    .expect_err("nonpositive live-view lease duration must be rejected");
    assert!(
        invalid_expiry
            .as_database_error()
            .and_then(|error| error.code())
            .is_some_and(|code| code == "23514"),
        "invalid lease expiry must fail with a check-constraint violation"
    );
    tx.rollback().await.expect("roll back migration fixtures");

    pool.close().await;
}
