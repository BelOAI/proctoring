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
            "live_view_leases_unremoved_expiry",
            "USING btree (expires_at, lease_id) INCLUDE (session_id, role, revoked_at, participant_identity) WHERE (removed_at IS NULL)",
        )
        .await,
        "live-view reconciliation and metric scans must exclude retained removed-lease history"
    );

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
